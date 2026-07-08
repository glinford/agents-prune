use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::model::{SqliteTable, TsUnit};

/// Get the modification time of a file as a Unix timestamp (seconds).
pub fn file_mtime_secs(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    let mtime = metadata.modified().ok()?;
    mtime.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// Build the timestamp comparison predicate for a SQLite table.
/// For `Iso8601` columns, converts the Unix-seconds cutoff to an ISO-8601
/// string inside SQLite so the comparison works lexicographically.
pub fn ts_predicate(table: &SqliteTable) -> String {
    match table.unit {
        TsUnit::Iso8601 => format!(
            "{} < strftime('%Y-%m-%dT%H:%M:%fZ', ?1, 'unixepoch')",
            table.ts_column
        ),
        _ => format!("{} < ?1", table.ts_column),
    }
}
