//! What the server and every member's machine need of SQLite.

use std::time::Duration;

use rusqlite::Connection;

/// A commit survives a power cut,
/// and deleted content is overwritten.
pub fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA fullfsync = ON;
         PRAGMA checkpoint_fullfsync = ON;
         PRAGMA secure_delete = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = ON;",
    )
}

/// Empty the write-ahead log, where erased content still is after a commit.
/// False if a reader is in the way: try again later.
pub fn truncate_log(conn: &Connection) -> rusqlite::Result<bool> {
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    Ok(busy == 0)
}

/// A number for an SQLite column. Those stored for a thread are far below
/// the limit, except the signed end, which is not stored this way.
#[must_use]
pub fn int(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

/// The same number, read back.
#[must_use]
pub fn uint(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}
