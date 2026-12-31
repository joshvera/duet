//! Who may create threads here: a token for each person, of which only the
//! hash is kept.

use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    str::FromStr,
};

use duet_protocol::thread::Hash;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use super::{ServeError, db};
use crate::token::random_hex;

/// The token `serve` makes on its first run.
pub(crate) const FIRST: &str = "owner";

/// Whom a creation token is for: a plain word, since it names a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenName(String);

#[derive(Debug, thiserror::Error)]
#[error("a token's name is 1 to 32 letters, digits, `-` or `_`")]
pub struct BadTokenName;

impl FromStr for TokenName {
    type Err = BadTokenName;

    fn from_str(name: &str) -> Result<Self, BadTokenName> {
        let plain = (1..=32).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        plain.then(|| Self(name.into())).ok_or(BadTokenName)
    }
}

impl TokenName {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) fn hash(token: &str) -> Hash {
    Hash(Sha256::digest(token.as_bytes()).into())
}

/// Make the token `name` in the server data directory `dir`, in place of one
/// it had, and write it to a file only its owner can read: returns that file.
/// A running server takes it from then on.
pub fn new_creation_token(dir: &Path, name: &TokenName) -> Result<PathBuf, ServeError> {
    let conn = db::open(dir)?;
    make(&conn, dir, name.as_str())
}

pub(crate) fn make(conn: &Connection, dir: &Path, name: &str) -> Result<PathBuf, ServeError> {
    let token = random_hex(32).map_err(|_| ServeError::NoRandomness)?;
    let path = dir.join(format!("creation-token-{name}"));
    // A new file each time: an old one could be open, or have other rights.
    let part = dir.join(format!(".creation-token-{name}.{}", std::process::id()));
    let _ = std::fs::remove_file(&part);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)?;
    writeln!(file, "{token}")?;
    file.sync_all()?;
    std::fs::rename(&part, &path)?;
    conn.execute(
        "INSERT INTO creators (name, token) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET token = excluded.token",
        params![name, hash(&token).0],
    )?;
    Ok(path)
}

/// Whose token this is.
pub(crate) fn whose(conn: &Connection, token: &str) -> rusqlite::Result<Option<String>> {
    let given = hash(token);
    let mut statement = conn.prepare_cached("SELECT name, token FROM creators")?;
    let known = statement.query_map([], |row| Ok((row.get(0)?, Hash(row.get(1)?))))?;
    let mut found = None;
    // All of them, each in constant time.
    for creator in known {
        let (name, hash): (String, Hash) = creator?;
        if hash.matches(&given) {
            found = Some(name);
        }
    }
    Ok(found)
}
