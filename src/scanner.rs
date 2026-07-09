use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use walkdir::WalkDir;

use crate::model::{Agent, Category, SqliteTable, Target, TargetKind, TsUnit};
use crate::util::{file_mtime_secs, ts_predicate};

/// Aggregated scan results for a single target.
#[derive(Clone, Debug, Default)]
pub struct TargetScan {
    /// Bytes that would be reclaimed (old files / proportional SQLite estimate).
    pub prunable_bytes: u64,
    /// Bytes that will be kept (recent files / proportional SQLite estimate).
    pub kept_bytes: u64,
    /// Number of items to prune (files or SQLite rows).
    pub prunable_count: u64,
    /// Number of items to keep.
    pub kept_count: u64,
    /// Whether this target is a SQLite database.
    pub is_sqlite: bool,
    /// For SQLite: total size of db + wal + shm files on disk.
    pub db_file_size: u64,
}

impl TargetScan {
    pub fn add(&mut self, other: &TargetScan) {
        self.prunable_bytes += other.prunable_bytes;
        self.kept_bytes += other.kept_bytes;
        self.prunable_count += other.prunable_count;
        self.kept_count += other.kept_count;
        self.db_file_size += other.db_file_size;
    }

    pub fn is_empty(&self) -> bool {
        self.prunable_bytes == 0
            && self.kept_bytes == 0
            && self.prunable_count == 0
            && self.kept_count == 0
            && self.db_file_size == 0
    }
}

/// Per-category aggregation for an agent.
#[derive(Clone, Debug, Default)]
pub struct CategoryScan {
    pub total: TargetScan,
    /// File count to prune (mtime-based targets).
    pub prunable_files: u64,
    /// SQLite row count to prune.
    pub prunable_rows: u64,
    /// File count to keep.
    pub kept_files: u64,
    /// SQLite row count to keep.
    pub kept_rows: u64,
}

/// The cutoff timestamp derived from `keep_days`.
pub struct Cutoff {
    pub secs: u64,
    pub millis: u64,
}

impl Cutoff {
    pub fn from_days(keep_days: u64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let secs = now.saturating_sub(keep_days.saturating_mul(86400));
        Cutoff {
            secs,
            millis: secs * 1000,
        }
    }

    /// Returns the cutoff value for the given unit.
    pub fn value(&self, unit: TsUnit) -> u64 {
        match unit {
            TsUnit::Seconds | TsUnit::Iso8601 => self.secs,
            TsUnit::Millis => self.millis,
        }
    }
}

// ---------------------------------------------------------------------------
// File scanning
// ---------------------------------------------------------------------------

/// Scan a single file: classify as prunable or kept based on mtime.
fn scan_single_file(path: &Path, cutoff: &Cutoff) -> TargetScan {
    let mut scan = TargetScan::default();
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mtime = match file_mtime_secs(path) {
        Some(t) => t,
        None => return scan, // Cannot determine age; don't classify.
    };

    if mtime < cutoff.secs {
        scan.prunable_bytes = size;
        scan.prunable_count = 1;
    } else {
        scan.kept_bytes = size;
        scan.kept_count = 1;
    }
    scan
}

/// Scan a directory: walk recursively, classify each file by mtime.
fn scan_directory(path: &Path, cutoff: &Cutoff) -> TargetScan {
    let mut scan = TargetScan::default();

    for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let mtime = match file_mtime_secs(entry.path()) {
            Some(t) => t,
            None => continue,
        };

        if mtime < cutoff.secs {
            scan.prunable_bytes += size;
            scan.prunable_count += 1;
        } else {
            scan.kept_bytes += size;
            scan.kept_count += 1;
        }
    }
    scan
}

/// Scan a Files target (file or directory).
fn scan_files_target(target: &Target, base: &Path, cutoff: &Cutoff) -> TargetScan {
    let abs = target.abs(base);
    if !abs.exists() {
        return TargetScan::default();
    }
    if abs.is_file() {
        scan_single_file(&abs, cutoff)
    } else {
        scan_directory(&abs, cutoff)
    }
}

// ---------------------------------------------------------------------------
// SQLite scanning
// ---------------------------------------------------------------------------

/// Total size of a SQLite database and its WAL/SHM sidecar files.
fn sqlite_total_size(db_path: &Path) -> u64 {
    let mut total = 0u64;
    // Main database file.
    if let Ok(meta) = fs::metadata(db_path) {
        total += meta.len();
    }
    // WAL and SHM sidecar files (built via OsStr to support non-UTF-8 paths).
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_owned();
        sidecar.push(suffix);
        if let Ok(meta) = fs::metadata(&sidecar) {
            total += meta.len();
        }
    }
    total
}

/// Try to get the actual on-disk size of a table (including its indexes)
/// using the `dbstat` virtual table. Returns `None` if `dbstat` is not
/// available in this SQLite build.
fn table_size_on_disk(conn: &Connection, table_name: &str) -> Option<u64> {
    // Sum pages for the table itself plus all its indexes.
    let sql = "SELECT COALESCE(SUM(pgsize), 0) \
               FROM dbstat \
               WHERE name = ?1 \
                  OR name IN (SELECT name FROM sqlite_master WHERE tbl_name = ?1)";
    let size: i64 = conn
        .query_row(sql, rusqlite::params![table_name], |row| row.get(0))
        .ok()?;
    Some(size as u64)
}

/// Count rows in a table that are older than the cutoff vs. total rows.
fn count_table_rows(conn: &Connection, table: &SqliteTable, cutoff: &Cutoff) -> (u64, u64) {
    let cut = cutoff.value(table.unit) as i64;
    let predicate = ts_predicate(table);

    // Count rows to prune.
    let prune_sql = if table.extra_where.is_empty() {
        format!("SELECT COUNT(*) FROM {} WHERE {}", table.name, predicate)
    } else {
        format!(
            "SELECT COUNT(*) FROM {} WHERE {} {}",
            table.name, predicate, table.extra_where
        )
    };
    let prunable: u64 = conn
        .query_row(&prune_sql, rusqlite::params![cut], |row| {
            let v: i64 = row.get(0)?;
            Ok(v as u64)
        })
        .unwrap_or(0);

    // Count total rows (no extra_where — we want the full table count).
    let total_sql = format!("SELECT COUNT(*) FROM {}", table.name);
    let total: u64 = conn
        .query_row(&total_sql, [], |row| {
            let v: i64 = row.get(0)?;
            Ok(v as u64)
        })
        .unwrap_or(0);

    (prunable, total.saturating_sub(prunable))
}

/// Scan a single SQLite database file: open it and count prunable vs kept rows.
fn scan_single_sqlite(abs: &Path, tables: &[SqliteTable], cutoff: &Cutoff) -> TargetScan {
    let db_size = sqlite_total_size(abs);

    let conn = match Connection::open(abs) {
        Ok(c) => c,
        Err(_) => {
            return TargetScan {
                is_sqlite: true,
                db_file_size: db_size,
                kept_bytes: db_size,
                ..Default::default()
            };
        }
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));

    let mut total_prunable_rows = 0u64;
    let mut total_kept_rows = 0u64;

    // Try to get actual on-disk table sizes via dbstat for accurate estimates.
    // Falls back to whole-DB size if dbstat is unavailable.
    let mut total_table_size: u64 = 0;
    let mut dbstat_available = false;

    for table in tables {
        let (prunable, kept) = count_table_rows(&conn, table, cutoff);
        total_prunable_rows += prunable;
        total_kept_rows += kept;

        if let Some(size) = table_size_on_disk(&conn, table.name) {
            total_table_size += size;
            dbstat_available = true;
        }
    }

    let total_rows = total_prunable_rows + total_kept_rows;

    // Use actual table size (from dbstat) when available; this avoids
    // overestimating when the DB contains other tables or a large WAL.
    let estimate_base = if dbstat_available && total_table_size > 0 {
        total_table_size
    } else {
        db_size
    };

    let prunable_bytes = total_prunable_rows
        .checked_mul(estimate_base)
        .and_then(|n| n.checked_div(total_rows))
        .unwrap_or(0);
    let kept_bytes = estimate_base.saturating_sub(prunable_bytes);

    TargetScan {
        prunable_bytes,
        kept_bytes,
        prunable_count: total_prunable_rows,
        kept_count: total_kept_rows,
        is_sqlite: true,
        db_file_size: db_size,
    }
}

/// Scan a SQLite target: resolve all matching database files (glob-aware)
/// and aggregate row counts and size estimates.
fn scan_sqlite_target(target: &Target, base: &Path, cutoff: &Cutoff) -> TargetScan {
    let tables = match &target.kind {
        TargetKind::Sqlite(tables) => tables,
        _ => return TargetScan::default(),
    };

    let mut total = TargetScan::default();
    for path in target.resolve_paths(base) {
        let result = scan_single_sqlite(&path, tables, cutoff);
        total.add(&result);
        total.is_sqlite = true;
    }
    total
}

// ---------------------------------------------------------------------------
// Public scan API
// ---------------------------------------------------------------------------

/// Scan a single target.
pub fn scan_target(target: &Target, base: &Path, cutoff: &Cutoff) -> TargetScan {
    match target.kind {
        TargetKind::Files => scan_files_target(target, base, cutoff),
        TargetKind::Sqlite(_) => scan_sqlite_target(target, base, cutoff),
    }
}

/// Scan all targets for an agent, grouped by category.
pub fn scan_agent(agent: &Agent, cutoff: &Cutoff) -> [(&'static Category, CategoryScan); 4] {
    let mut stats: [CategoryScan; 4] = Default::default();

    for target in agent.targets {
        let result = scan_target(target, &agent.home, cutoff);
        if result.is_empty() {
            continue;
        }

        let idx = match target.category {
            Category::History => 0,
            Category::Memories => 1,
            Category::Logs => 2,
            Category::Goals => 3,
        };

        stats[idx].total.add(&result);
        if result.is_sqlite {
            stats[idx].prunable_rows += result.prunable_count;
            stats[idx].kept_rows += result.kept_count;
        } else {
            stats[idx].prunable_files += result.prunable_count;
            stats[idx].kept_files += result.kept_count;
        }
    }

    [
        (&Category::History, std::mem::take(&mut stats[0])),
        (&Category::Memories, std::mem::take(&mut stats[1])),
        (&Category::Logs, std::mem::take(&mut stats[2])),
        (&Category::Goals, std::mem::take(&mut stats[3])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    /// Helper: create a file at `path` with the given age (seconds ago).
    fn make_file(path: &Path, age_secs: u64) {
        fs::write(path, b"x").unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        let times = FileTimes::new().set_modified(mtime);
        fs::File::open(path).unwrap().set_times(times).unwrap();
    }

    #[test]
    fn cutoff_keep_zero_is_approx_now() {
        let c = Cutoff::from_days(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Should be within a few seconds of now.
        assert!(c.secs <= now && c.secs >= now - 5);
        assert_eq!(c.millis, c.secs * 1000);
    }

    #[test]
    fn cutoff_keep_seven_days() {
        let c = Cutoff::from_days(7);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let expected = now - 7 * 86400;
        // Allow a few seconds of slack.
        assert!(c.secs <= expected + 5 && c.secs >= expected - 5);
        assert_eq!(c.millis, c.secs * 1000);
    }

    #[test]
    fn cutoff_value_by_unit() {
        let c = Cutoff::from_days(7);
        assert_eq!(c.value(TsUnit::Seconds), c.secs);
        assert_eq!(c.value(TsUnit::Millis), c.millis);
    }

    #[test]
    fn cutoff_huge_keep_days_no_overflow() {
        // Should saturate, not panic.
        let c = Cutoff::from_days(u64::MAX);
        assert_eq!(c.secs, 0);
        assert_eq!(c.millis, 0);
    }

    #[test]
    fn scan_directory_classifies_old_and_new() {
        let dir = TempDir::new().unwrap();
        let cutoff = Cutoff::from_days(7);

        // Old file (10 days ago) → prunable.
        make_file(&dir.path().join("old.txt"), 86400 * 10);
        // Recent file (1 day ago) → kept.
        make_file(&dir.path().join("new.txt"), 86400);

        let scan = scan_directory(dir.path(), &cutoff);
        assert_eq!(scan.prunable_count, 1);
        assert_eq!(scan.kept_count, 1);
        assert!(scan.prunable_bytes > 0);
        assert!(scan.kept_bytes > 0);
    }

    #[test]
    fn scan_single_file_old() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.jsonl");
        make_file(&path, 86400 * 30);
        let cutoff = Cutoff::from_days(7);
        let scan = scan_single_file(&path, &cutoff);
        assert_eq!(scan.prunable_count, 1);
        assert_eq!(scan.kept_count, 0);
    }

    #[test]
    fn scan_single_file_recent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new.jsonl");
        make_file(&path, 3600);
        let cutoff = Cutoff::from_days(7);
        let scan = scan_single_file(&path, &cutoff);
        assert_eq!(scan.prunable_count, 0);
        assert_eq!(scan.kept_count, 1);
    }

    #[test]
    fn scan_directory_empty() {
        let dir = TempDir::new().unwrap();
        let cutoff = Cutoff::from_days(7);
        let scan = scan_directory(dir.path(), &cutoff);
        assert!(scan.is_empty());
    }

    #[test]
    fn dbstat_available_and_accurate() {
        // Verify dbstat works with the bundled SQLite and reports correct sizes.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE test (id INTEGER, data TEXT)", [])
            .unwrap();
        conn.execute("INSERT INTO test VALUES (1, x'00DEADBEEF00')", [])
            .unwrap();

        let size = table_size_on_disk(&conn, "test");
        assert!(
            size.is_some(),
            "dbstat should be available with bundled SQLite"
        );
        assert!(size.unwrap() > 0, "table should have non-zero on-disk size");
    }
}
