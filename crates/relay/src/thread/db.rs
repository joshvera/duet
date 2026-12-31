//! The server's SQLite file.

use std::{
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

use rusqlite::Connection;

use super::{ServeError, sqlite::configure};

const FILE: &str = "threads.db";

/// Goes up when the tables change. A file from a newer duet is left alone.
const SCHEMA: i64 = 1;

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS creators (
    name  TEXT PRIMARY KEY,
    token BLOB NOT NULL                 -- its hash
) STRICT;
CREATE TABLE IF NOT EXISTS threads (
    id        BLOB PRIMARY KEY,
    creator   TEXT NOT NULL,
    ends_at   INTEGER NOT NULL,         -- by this server's clock
    active_at INTEGER NOT NULL,         -- when its last entry came
    turns     TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS entries (
    thread BLOB NOT NULL,
    seq    INTEGER NOT NULL,
    member INTEGER NOT NULL,
    head   BLOB NOT NULL,               -- the envelope without its body
    body   BLOB,                        -- NULL: none, or erased
    at     INTEGER NOT NULL,
    late   INTEGER NOT NULL,
    pool   INTEGER NOT NULL,
    PRIMARY KEY (thread, seq)
) STRICT;
CREATE TABLE IF NOT EXISTS invites (
    thread   BLOB NOT NULL,
    member   INTEGER NOT NULL,
    token    BLOB,                      -- the hash, NULL once it was used
    expiry   INTEGER NOT NULL,
    snapshot INTEGER,                   -- the last seq the token is shown
    record   BLOB NOT NULL,
    PRIMARY KEY (thread, member)
) STRICT;
";

/// Open the database in `dir`, made private to this user if it is new.
pub(crate) fn open(dir: &Path) -> Result<Connection, ServeError> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let path = dir.join(FILE);
    let conn = Connection::open(&path)?;
    // SQLite gives its log and index files the rights of the main one.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    configure(&conn)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match version {
        0 => conn.execute_batch(&format!(
            "BEGIN IMMEDIATE; {TABLES} PRAGMA user_version = {SCHEMA}; COMMIT;"
        ))?,
        SCHEMA => {},
        _ => return Err(ServeError::NewerData),
    }
    Ok(conn)
}
