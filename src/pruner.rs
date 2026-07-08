use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::Connection;
use walkdir::WalkDir;

use crate::model::{SqliteTable, Target, TargetKind};
use crate::scanner::Cutoff;
use crate::util::{file_mtime_secs, ts_predicate};

/// Result of pruning a single target.
#[derive(Clone, Debug, Default)]
pub struct PruneResult {
    pub bytes_reclaimed: u64,
    pub items_deleted: u64,
    pub errors: u64,
}

impl PruneResult {
    pub fn add(&mut self, other: &PruneResult) {
        self.bytes_reclaimed += other.bytes_reclaimed;
        self.items_deleted += other.items_deleted;
        self.errors += other.errors;
    }
}

// ---------------------------------------------------------------------------
// File pruning — delete files older than the cutoff
// ---------------------------------------------------------------------------

/// Delete a single file if its mtime is older than the cutoff.
/// Returns (bytes_reclaimed, deleted, errors).
fn prune_single_file(path: &Path, cutoff: &Cutoff) -> (u64, u64, u64) {
    let mtime = file_mtime_secs(path).unwrap_or(u64::MAX);
    if mtime >= cutoff.secs {
        return (0, 0, 0); // Keep recent files.
    }
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    match fs::remove_file(path) {
        Ok(()) => (size, 1, 0),
        Err(_) => (0, 0, 1),
    }
}

/// Walk a directory, collect files older than the cutoff, then delete them
/// in parallel using rayon. Returns (bytes_reclaimed, deleted, errors).
fn prune_directory(path: &Path, cutoff: &Cutoff) -> (u64, u64, u64) {
    // Collect candidates first (single-threaded walk — listing is fast).
    let to_delete: Vec<(PathBuf, u64)> = WalkDir::new(path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let mtime = file_mtime_secs(e.path()).unwrap_or(u64::MAX);
            if mtime >= cutoff.secs {
                return None; // Keep recent files.
            }
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            Some((e.path().to_path_buf(), size))
        })
        .collect();

    if to_delete.is_empty() {
        return (0, 0, 0);
    }

    // Delete in parallel — I/O-bound, so rayon's thread pool helps a lot.
    let results: Vec<Option<u64>> = to_delete
        .par_iter()
        .map(|(path, size)| fs::remove_file(path).ok().map(|()| *size))
        .collect();

    let deleted = results.iter().filter(|r| r.is_some()).count() as u64;
    let bytes = results.iter().filter_map(|r| *r).sum();
    let errors = to_delete.len() as u64 - deleted;

    (bytes, deleted, errors)
}

/// Remove empty directories left after file deletion. Walks bottom-up
/// so that child directories are checked before their parents.
/// `fs::remove_dir` only succeeds on empty directories, so directories
/// containing kept files are never removed.
fn cleanup_empty_dirs(root: &Path) {
    for entry in WalkDir::new(root)
        .contents_first(true)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() && entry.path() != root {
            let _ = fs::remove_dir(entry.path());
        }
    }
    let _ = fs::remove_dir(root);
}

fn prune_files_target(target: &Target, base: &Path, cutoff: &Cutoff) -> PruneResult {
    let abs = target.abs(base);
    if !abs.exists() {
        return PruneResult::default();
    }

    let (bytes, deleted, errors) = if abs.is_file() {
        prune_single_file(&abs, cutoff)
    } else {
        prune_directory(&abs, cutoff)
    };

    // Remove empty directories left behind after file deletion.
    if abs.is_dir() {
        cleanup_empty_dirs(&abs);
    }

    PruneResult {
        bytes_reclaimed: bytes,
        items_deleted: deleted,
        errors,
    }
}

// ---------------------------------------------------------------------------
// SQLite pruning — DELETE old rows, run cleanup, VACUUM
// ---------------------------------------------------------------------------

/// Execute a DELETE on a single table, returning rows deleted or an error.
fn delete_old_rows(
    conn: &Connection,
    table: &SqliteTable,
    cutoff: &Cutoff,
) -> rusqlite::Result<u64> {
    let cut = cutoff.value(table.unit) as i64;
    let predicate = ts_predicate(table);

    let sql = if table.extra_where.is_empty() {
        format!("DELETE FROM {} WHERE {}", table.name, predicate)
    } else {
        format!(
            "DELETE FROM {} WHERE {} {}",
            table.name, predicate, table.extra_where
        )
    };

    let n = conn.execute(&sql, rusqlite::params![cut])?;
    Ok(n as u64)
}

/// Prune a SQLite database: delete old rows from each table, run cleanup
/// SQL, checkpoint the WAL, and VACUUM to reclaim disk space.
fn prune_sqlite_target(target: &Target, base: &Path, cutoff: &Cutoff) -> PruneResult {
    let abs = target.abs(base);
    if !abs.exists() {
        return PruneResult::default();
    }

    let tables = match &target.kind {
        TargetKind::Sqlite(tables) => tables,
        _ => return PruneResult::default(),
    };

    let mut conn = match Connection::open(&abs) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("  \x1b[31merror\x1b[0m: cannot open {}: {e}", abs.display());
            return PruneResult {
                errors: 1,
                ..Default::default()
            };
        }
    };

    if let Err(e) = conn.busy_timeout(std::time::Duration::from_secs(5)) {
        eprintln!(
            "  \x1b[33mwarn\x1b[0m: cannot set busy timeout for {}: {e}",
            abs.display()
        );
    }

    // Checkpoint the WAL to consolidate all pending writes into the main DB
    // file before measuring. This ensures db_size_before reflects all data.
    let _ = conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");

    // Measure the main DB file size (not WAL) so that post-VACUUM WAL growth
    // from a running agent doesn't mask the actual space reclaimed.
    let db_size_before = sqlite_main_size(&abs);

    let mut rows_deleted = 0u64;
    let mut errors = 0u64;

    // Wrap all DELETEs and cleanup in a single transaction so the database
    // is left in a consistent state if any statement fails.
    match conn.transaction() {
        Ok(tx) => {
            let mut pending_rows = 0u64;
            let mut delete_errors = 0u64;
            for table in *tables {
                match delete_old_rows(&tx, table, cutoff) {
                    Ok(n) => pending_rows += n,
                    Err(e) => {
                        eprintln!(
                            "  \x1b[31merror\x1b[0m: DELETE failed for {}.{}: {e}",
                            abs.display(),
                            table.name
                        );
                        delete_errors += 1;
                    }
                }

                // Run cleanup SQL (orphan removal, etc.).
                for cleanup_sql in table.cleanup {
                    if let Err(e) = tx.execute(cleanup_sql, []) {
                        eprintln!(
                            "  \x1b[33mwarn\x1b[0m: cleanup failed in {}: {e}",
                            abs.display()
                        );
                    }
                }
            }
            // Only count rows as deleted if the commit succeeds.
            // On failure the transaction rolls back and no rows are actually deleted.
            match tx.commit() {
                Ok(()) => {
                    rows_deleted = pending_rows;
                    errors += delete_errors;
                }
                Err(e) => {
                    eprintln!(
                        "  \x1b[31merror\x1b[0m: transaction commit failed for {}: {e}",
                        abs.display()
                    );
                    errors += 1;
                }
            }
        }
        Err(e) => {
            eprintln!(
                "  \x1b[31merror\x1b[0m: cannot begin transaction for {}: {e}",
                abs.display()
            );
            errors += 1;
        }
    }

    // Checkpoint the WAL to consolidate DELETE writes into the main DB file.
    let _ = conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");

    // Only VACUUM if rows were actually deleted — otherwise it rewrites the
    // entire database for no benefit and is slow on large databases.
    if rows_deleted > 0 {
        match conn.execute_batch("VACUUM") {
            Ok(()) => {}
            Err(e) => {
                eprintln!(
                    "  \x1b[33mwarn\x1b[0m: VACUUM failed for {}: {e}",
                    abs.display()
                );
                errors += 1;
            }
        }
    }

    // Measure the main DB file size after VACUUM (WAL is reset by VACUUM).
    let db_size_after = sqlite_main_size(&abs);
    let bytes_reclaimed = db_size_before.saturating_sub(db_size_after);

    PruneResult {
        bytes_reclaimed,
        items_deleted: rows_deleted,
        errors,
    }
}

/// Size of just the main SQLite database file (excludes WAL/SHM sidecars).
/// Used for before/after comparison so transient WAL growth doesn't mask
/// the actual space reclaimed by VACUUM.
fn sqlite_main_size(db_path: &Path) -> u64 {
    fs::metadata(db_path).map(|m| m.len()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Public prune API
// ---------------------------------------------------------------------------

/// Prune a single target. For files, deletes those older than the cutoff.
/// For SQLite, deletes old rows and VACUUMs.
pub fn prune_target(target: &Target, base: &Path, cutoff: &Cutoff) -> PruneResult {
    match target.kind {
        TargetKind::Files => prune_files_target(target, base, cutoff),
        TargetKind::Sqlite(_) => prune_sqlite_target(target, base, cutoff),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Category, SqliteTable, Target, TargetKind, TsUnit};
    use crate::scanner::Cutoff;
    use rusqlite::Connection;
    use std::fs::{self, FileTimes};
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    static GOAL_TABLES: &[SqliteTable] = &[SqliteTable {
        name: "thread_goals",
        ts_column: "updated_at_ms",
        unit: TsUnit::Millis,
        extra_where: "AND status = 'complete'",
        cleanup: &[],
    }];

    static CONDUCTOR_MESSAGE_TABLES: &[SqliteTable] = &[SqliteTable {
        name: "session_messages",
        ts_column: "created_at",
        unit: TsUnit::Iso8601,
        extra_where: "AND session_id IN (SELECT session_id FROM session_messages GROUP BY session_id HAVING MAX(created_at) < strftime('%Y-%m-%dT%H:%M:%fZ', ?1, 'unixepoch'))",
        cleanup: &[],
    }];

    fn make_file(path: &Path, age_secs: u64, content: &[u8]) {
        fs::write(path, content).unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        let times = FileTimes::new().set_modified(mtime);
        fs::File::open(path).unwrap().set_times(times).unwrap();
    }

    #[test]
    fn prune_single_file_old() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("old.log");
        make_file(&path, 86400 * 30, b"old data");
        let cutoff = Cutoff::from_days(7);
        let (bytes, deleted, errors) = prune_single_file(&path, &cutoff);
        assert_eq!(deleted, 1);
        assert_eq!(errors, 0);
        assert_eq!(bytes, 8); // "old data" = 8 bytes
        assert!(!path.exists());
    }

    #[test]
    fn prune_single_file_recent_kept() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new.log");
        make_file(&path, 3600, b"new");
        let cutoff = Cutoff::from_days(7);
        let (bytes, deleted, errors) = prune_single_file(&path, &cutoff);
        assert_eq!(deleted, 0);
        assert_eq!(errors, 0);
        assert_eq!(bytes, 0);
        assert!(path.exists());
    }

    #[test]
    fn prune_directory_deletes_old_keeps_new() {
        let dir = TempDir::new().unwrap();
        let old_file = dir.path().join("old.txt");
        let new_file = dir.path().join("new.txt");
        make_file(&old_file, 86400 * 10, b"old");
        make_file(&new_file, 3600, b"new");

        let cutoff = Cutoff::from_days(7);
        let (bytes, deleted, errors) = prune_directory(dir.path(), &cutoff);
        assert_eq!(deleted, 1);
        assert_eq!(errors, 0);
        assert_eq!(bytes, 3); // "old" = 3 bytes
        assert!(!old_file.exists());
        assert!(new_file.exists());
    }

    #[test]
    fn cleanup_empty_dirs_removes_empties_keeps_nonempty() {
        let dir = TempDir::new().unwrap();
        // Create nested structure: root/sub/old.txt, root/sub2/new.txt
        let sub = dir.path().join("sub");
        let sub2 = dir.path().join("sub2");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        make_file(&sub.join("old.txt"), 86400 * 10, b"x");
        make_file(&sub2.join("new.txt"), 3600, b"y");

        // Delete old file first.
        let cutoff = Cutoff::from_days(7);
        let _ = prune_directory(dir.path(), &cutoff);

        // Now clean up empty dirs.
        cleanup_empty_dirs(dir.path());

        // "sub" should be gone (was empty after deletion), "sub2" should remain (has new.txt).
        assert!(!sub.exists());
        assert!(sub2.exists());
        assert!(sub2.join("new.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_directory_all_errors_tracked() {
        // Create a file, make it read-only, then try to delete it.
        // On Unix, root can delete read-only files, but regular users cannot.
        // This test at least verifies the error path doesn't panic.
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("protected.txt");
        make_file(&path, 86400 * 10, b"data");
        // Make parent dir read-only so deletion fails.
        let _ = fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o555));

        let cutoff = Cutoff::from_days(7);
        let (_, _, errors) = prune_directory(dir.path(), &cutoff);
        // On some systems this may still succeed; just ensure no panic.
        let _ = errors;

        // Restore permissions so TempDir cleanup works.
        let _ = fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755));
    }

    #[test]
    fn prune_goals_keeps_unfinished_old_goals() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("goals.sqlite");
        let cutoff = Cutoff::from_days(7);

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE thread_goals (
                    thread_id TEXT PRIMARY KEY,
                    status TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO thread_goals VALUES ('done-old', 'complete', ?1)",
                [(cutoff.millis - 1) as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO thread_goals VALUES ('paused-old', 'paused', ?1)",
                [(cutoff.millis - 1) as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO thread_goals VALUES ('done-new', 'complete', ?1)",
                [(cutoff.millis + 1) as i64],
            )
            .unwrap();
        }

        let target = Target {
            category: Category::Goals,
            rel: "goals.sqlite",
            desc: "goals database",
            kind: TargetKind::Sqlite(GOAL_TABLES),
        };
        let result = prune_sqlite_target(&target, dir.path(), &cutoff);
        assert_eq!(result.items_deleted, 1);
        assert_eq!(result.errors, 0);

        let conn = Connection::open(&db_path).unwrap();
        let remaining: Vec<String> = conn
            .prepare("SELECT thread_id FROM thread_goals ORDER BY thread_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(remaining, vec!["done-new", "paused-old"]);
    }

    #[test]
    fn prune_conductor_messages_keeps_mixed_age_sessions_intact() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("conductor.db");
        let cutoff = Cutoff {
            secs: 1_800_000_000,
            millis: 1_800_000_000_000,
        };

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE session_messages (
                    id TEXT PRIMARY KEY,
                    session_id TEXT,
                    created_at TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_messages VALUES
                    ('old-1', 'old-session', '2026-01-01T00:00:00.000Z'),
                    ('old-2', 'old-session', '2026-01-02T00:00:00.000Z'),
                    ('mixed-old', 'mixed-session', '2026-01-01T00:00:00.000Z'),
                    ('mixed-new', 'mixed-session', '2028-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
        }

        let target = Target {
            category: Category::History,
            rel: "conductor.db",
            desc: "conversation messages",
            kind: TargetKind::Sqlite(CONDUCTOR_MESSAGE_TABLES),
        };
        let result = prune_sqlite_target(&target, dir.path(), &cutoff);
        assert_eq!(result.items_deleted, 2);
        assert_eq!(result.errors, 0);

        let conn = Connection::open(&db_path).unwrap();
        let old_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_messages WHERE session_id = 'old-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mixed_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_messages WHERE session_id = 'mixed-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_count, 0);
        assert_eq!(mixed_count, 2);
    }
}
