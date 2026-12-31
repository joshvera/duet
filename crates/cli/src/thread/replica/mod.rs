//! This machine's copy of one thread, and everything it still has to send.
//!
//! One SQLite file for each thread, shared by every duet process of this
//! person. Each change is one transaction that first reads what the other
//! processes added, so what an entry says its author had seen is what was on
//! disk when it was sealed.

mod apply;
mod outbox;
mod owner;
mod start;
mod view;

use std::{
    collections::BTreeSet,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, bail};
use duet_protocol::thread::{
    Hash, MemberId, ThreadId, address::ServerName, entry::Envelope, limits::ends_at,
    public::Public, state::State,
};
use duet_relay::thread::sqlite::{configure, int, truncate_log, uint};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[cfg(test)]
pub(crate) use self::{apply::Applied, outbox::Outgoing};
pub(crate) use self::{
    apply::BodyState,
    outbox::{Event, Recorded, Report},
    owner::Unlogged,
    start::new_thread,
    view::Shown,
};
use super::{
    crypto::{Invite, MemberKeys, ThreadKey},
    secret::Secret,
};

const FILE: &str = "thread.db";

/// Goes up when the tables change: migrate forward only.
const SCHEMA: i64 = 1;

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS thread (
    one       INTEGER PRIMARY KEY CHECK (one = 1),
    server    TEXT NOT NULL,
    root      BLOB NOT NULL,
    signed_end BLOB NOT NULL,           -- a u64, which can be any
    stored_at INTEGER NOT NULL,         -- when `created` was first stored here
    me        INTEGER NOT NULL,
    signing   BLOB NOT NULL,
    ecdh      BLOB NOT NULL,
    invite    BLOB,                     -- the invite secret, while joining
    receipt   INTEGER NOT NULL DEFAULT 0, -- the newest seq a receipt named
    logged    INTEGER NOT NULL DEFAULT 0, -- the newest of our outbox ids in the log
    halted    TEXT,
    trouble   TEXT,
    away      INTEGER NOT NULL DEFAULT 0,
    unclean   INTEGER NOT NULL DEFAULT 0  -- erasure generation, positive while due
) STRICT;
CREATE TABLE IF NOT EXISTS keys (
    number INTEGER PRIMARY KEY,
    secret BLOB NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS entries (
    seq    INTEGER PRIMARY KEY,
    head   BLOB NOT NULL,
    sealed BLOB,                        -- only until its key is here
    body   TEXT,                        -- readable, once opened
    state  INTEGER NOT NULL,
    at     INTEGER NOT NULL,
    late   INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS producers (
    source   TEXT PRIMARY KEY,          -- a script's own id, or ours
    producer BLOB NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS events (     -- what each source has recorded
    source TEXT NOT NULL,
    n      INTEGER NOT NULL,
    item   INTEGER NOT NULL,            -- its text's id in `waiting`
    seq    INTEGER,
    PRIMARY KEY (source, n)
) STRICT;
CREATE INDEX IF NOT EXISTS events_item ON events (item);
CREATE TABLE IF NOT EXISTS waiting (    -- content that is not in the log yet
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    turn   INTEGER NOT NULL,
    body   TEXT NOT NULL,
    why    TEXT                         -- the server's last refusal
) STRICT;
CREATE TABLE IF NOT EXISTS outbox (     -- sealed and signed, not in the log yet
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    item     INTEGER,                   -- the text it holds, NULL for control
    source   TEXT NOT NULL,
    producer BLOB NOT NULL,
    n        INTEGER NOT NULL,
    hash     BLOB NOT NULL,
    envelope BLOB,                      -- on refusal only the content header and signature
    record   BLOB,                      -- goes with `member_added`
    bytes    INTEGER NOT NULL,
    seq      INTEGER,                   -- from its receipt
    refused  TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS invites (    -- the owner's, still open
    member INTEGER PRIMARY KEY,
    expiry INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS hold (       -- a removal or key change not in the log
    one  INTEGER PRIMARY KEY CHECK (one = 1),
    held TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS removals (   -- which the owner was not shown yet
    seq INTEGER PRIMARY KEY
) STRICT;
CREATE TABLE IF NOT EXISTS greeted (    -- whose fingerprint the owner was shown
    member INTEGER PRIMARY KEY
) STRICT;
CREATE TABLE IF NOT EXISTS late (       -- joined after a removal was queued
    member  INTEGER PRIMARY KEY,
    dropped INTEGER NOT NULL DEFAULT 0  -- 1 once they are out, until the owner is told
) STRICT;
";

/// Why this machine stopped following a thread for good.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub(crate) enum Halt {
    /// An entry that breaks the rules.
    Invalid { seq: u64, rule: String },
    /// The server's log is not the one this machine has.
    TwoHistories { seq: u64 },
    /// The server has fewer entries than this machine was given.
    ServerBehind { seq: u64, server: u64 },
    /// Someone else's keys stand under this machine's own id.
    OtherKeys { seq: u64, me: MemberId },
    /// An entry only a newer duet can judge. The one that can goes on.
    NeedsNewer { seq: u64, code: u8 },
}

impl std::fmt::Display for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const WAY_ON: &str = "Nothing more is sent or taken in. Start a new thread to go on";
        match self {
            Self::Invalid { seq, rule } => write!(
                f,
                "this server showed an invalid entry at {seq} ({rule}), so it is dishonest or \
                 damaged. {WAY_ON}"
            ),
            Self::TwoHistories { seq } => write!(
                f,
                "this server showed a second history: entry {seq} is not the one this machine \
                 has. {WAY_ON}"
            ),
            Self::ServerBehind { seq, server } => write!(
                f,
                "this server is behind: it has {server} entries and this machine has {seq}, so \
                 it lost some, perhaps in a restore. {WAY_ON}"
            ),
            Self::OtherKeys { seq, me } => write!(
                f,
                "someone else joined as {me} with this machine's invite: entry {seq} holds keys \
                 that were not made here, and a server that lets this machine in all the same is \
                 dishonest. Tell the thread's owner to remove {me}. {WAY_ON}"
            ),
            Self::NeedsNewer { seq, code } => write!(
                f,
                "entry {seq} is of type {code:#04x}, which needs a newer duet: update this one"
            ),
        }
    }
}

/// What to know about a thread to follow it.
#[derive(Clone, Debug)]
pub(crate) struct Meta {
    pub(crate) server: ServerName,
    pub(crate) root: Hash,
    /// The signed end, which can be any number.
    pub(crate) signed_end: u64,
    /// When this machine first stored `created`.
    pub(crate) stored_at: u64,
    pub(crate) me: MemberId,
    pub(crate) halted: Option<Halt>,
    /// Something its person has to know, such as a key that does not open.
    pub(crate) trouble: Option<String>,
    /// This machine was told to leave.
    pub(crate) away: bool,
}

impl Meta {
    /// When the thread ends for this machine, by its own clock.
    pub(crate) fn ends_at(&self) -> u64 {
        ends_at(self.signed_end, self.stored_at)
    }

    /// Why nothing may be sealed, sent or fetched, if so. Asked before every
    /// seal and every use of the network.
    pub(crate) fn blocked(&self, now: u64) -> Option<String> {
        if let Some(halt) = &self.halted {
            Some(halt.to_string())
        } else if self.away {
            Some("this machine left the thread (`duet thread leave --undo` returns)".into())
        } else if now >= self.ends_at() {
            Some(
                "the thread has ended. The local copy stays readable; start a new thread to go on"
                    .into(),
            )
        } else {
            None
        }
    }
}

pub(crate) struct Replica {
    thread: ThreadId,
    conn: Connection,
    /// The log as of the last transaction.
    state: State,
}

impl Replica {
    /// Start a copy in `dir`, which must not hold one.
    fn new(dir: &Path, thread: ThreadId) -> anyhow::Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let path = dir.join(FILE);
        // Made here, so that it is private before anything is in it. SQLite
        // gives its other files the same rights.
        let made = std::os::unix::fs::OpenOptionsExt::mode(
            std::fs::OpenOptions::new().write(true).create_new(true),
            0o600,
        )
        .open(&path);
        match made {
            Ok(_) => {},
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("this machine already has a copy of thread {thread}")
            },
            Err(error) => {
                return Err(error).with_context(|| format!("could not create {}", path.display()));
            },
        }
        Self::connect(dir, thread)
    }

    /// Open the copy in `dir`.
    pub(crate) fn open(dir: &Path, thread: ThreadId) -> anyhow::Result<Self> {
        if !dir.join(FILE).is_file() {
            bail!("this machine has not joined thread {thread} (see `duet thread status`)");
        }
        let mut replica = Self::connect(dir, thread)?;
        replica.refresh()?;
        replica.resume()?;
        replica.clean()?;
        Ok(replica)
    }

    /// A thread that stopped at a type this duet knows goes on.
    fn resume(&mut self) -> anyhow::Result<()> {
        let Some(Halt::NeedsNewer { code, .. }) = self.meta()?.halted else {
            return Ok(());
        };
        if Public::knows(code) {
            self.conn.execute("UPDATE thread SET halted = NULL", [])?;
        }
        Ok(())
    }

    fn connect(dir: &Path, thread: ThreadId) -> anyhow::Result<Self> {
        let mut conn = Connection::open(dir.join(FILE))?;
        configure(&conn)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            0 => {
                tx.execute_batch(TABLES)?;
                tx.pragma_update(None, "user_version", SCHEMA)?;
            },
            SCHEMA => {},
            _ => bail!("this copy of thread {thread} is from a newer duet: update this one"),
        }
        // An older process may already have the file open. Its boolean
        // writes must neither clear a newer erasure nor reuse generation 1.
        // Only a generation-aware checkpoint can mark the copy clean.
        tx.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS legacy_cleanup
             AFTER UPDATE OF unclean ON thread
             WHEN OLD.unclean <> 0 AND NEW.unclean IN (0, 1)
             BEGIN
                UPDATE thread SET unclean = CASE NEW.unclean
                    WHEN 0 THEN OLD.unclean ELSE abs(OLD.unclean) + 1 END;
             END;",
        )?;
        tx.commit()?;
        Ok(Self {
            thread,
            conn,
            state: State::new(thread),
        })
    }

    #[cfg(test)]
    pub(super) fn skip_busy_wait(&self) -> rusqlite::Result<()> {
        self.conn.busy_timeout(std::time::Duration::ZERO)
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> std::path::PathBuf {
        let file = Path::new(self.conn.path().unwrap_or_default());
        file.parent().unwrap_or(file).to_owned()
    }

    pub(crate) fn thread(&self) -> ThreadId {
        self.thread
    }

    /// The log as of the last call that read or changed anything.
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Everything that changes the copy goes through here: one transaction,
    /// after taking in what other processes added.
    fn write<T>(
        &mut self,
        change: impl FnOnce(&Transaction<'_>, &mut State) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let done = (|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            catch_up(&tx, &mut self.state)?;
            let done = change(&tx, &mut self.state)?;
            tx.commit()?;
            Ok(done)
        })();
        if done.is_err() {
            // What is in memory may be ahead of the disk. Read it all again,
            // for whoever shows the copy next. If that fails too, so will the
            // next call.
            self.state = State::new(self.thread);
            let _ = catch_up(&self.conn, &mut self.state);
        }
        done
    }

    /// Take in what other processes stored.
    pub(crate) fn refresh(&mut self) -> anyhow::Result<()> {
        self.write(|_, _| Ok(()))
    }

    pub(crate) fn meta(&self) -> anyhow::Result<Meta> {
        meta(&self.conn)
    }

    /// Something its person has to know and that stops nothing: a key that
    /// is here did not lead back to all of those before it. Each does when it
    /// arrives, or never.
    pub(crate) fn warning(&self) -> anyhow::Result<Option<String>> {
        let mut rows = self.conn.prepare_cached("SELECT number FROM keys")?;
        let rows = rows.query_map([], |row| row.get(0))?;
        let here = rows.collect::<rusqlite::Result<BTreeSet<u32>>>()?;
        let newest = here.last().copied().unwrap_or(1);
        let missing: Vec<String> = (1..newest)
            .filter(|number| !here.contains(number))
            .map(|number| number.to_string())
            .collect();
        Ok((!missing.is_empty()).then(|| {
            format!(
                "an earlier key that came with a later one does not open, or is not the one \
                 everyone else was given, so it is not used. What was written under key {} stays \
                 unreadable on this machine. Tell the thread's owner",
                missing.join(", ")
            )
        }))
    }

    /// This machine's keys in the thread.
    pub(crate) fn my_keys(&self) -> anyhow::Result<MemberKeys> {
        my_keys(&self.conn)
    }

    /// The invite secret, while this machine is joining.
    pub(crate) fn invite(&self) -> anyhow::Result<Option<Invite>> {
        let secret: Option<Vec<u8>> =
            self.conn
                .query_row("SELECT invite FROM thread", [], |row| row.get(0))?;
        Ok(secret
            .and_then(|bytes| Secret::from_slice(&bytes))
            .map(|secret| Invite::new(self.thread, secret)))
    }

    pub(crate) fn set_away(&mut self, away: bool) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("UPDATE thread SET away = ?1", [away])?;
            Ok(())
        })
    }

    /// After an erasure: empty the write-ahead log. If a reader is in the
    /// way, whoever opens the copy next tries again.
    fn clean(&self) -> anyhow::Result<()> {
        self.clean_with(truncate_log)
    }

    pub(super) fn clean_with(
        &self,
        checkpoint: impl FnOnce(&Connection) -> rusqlite::Result<bool>,
    ) -> anyhow::Result<()> {
        let generation: i64 =
            self.conn
                .query_row("SELECT coalesce(max(unclean), 0) FROM thread", [], |row| {
                    row.get(0)
                })?;
        if generation > 0 && checkpoint(&self.conn)? {
            // A writer can commit another erasure after truncation. Mark
            // only this generation clean and never reuse its number.
            self.conn.execute(
                "UPDATE thread SET unclean = -unclean WHERE unclean = ?1",
                [generation],
            )?;
        }
        Ok(())
    }
}

fn meta(conn: &Connection) -> anyhow::Result<Meta> {
    let row = conn
        .query_row(
            "SELECT server, root, signed_end, stored_at, me, halted, trouble, away FROM thread",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Hash(row.get(1)?),
                    u64::from_be_bytes(row.get(2)?),
                    uint(row.get(3)?),
                    MemberId(row.get(4)?),
                    row.get::<_, Option<String>>(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?
        .context("this copy of the thread was never finished: delete it")?;
    let (server, root, signed_end, stored_at, me, halted, trouble, away) = row;
    Ok(Meta {
        server: server.parse()?,
        root,
        signed_end,
        stored_at,
        me,
        halted: halted.map(|text| serde_json::from_str(&text)).transpose()?,
        trouble,
        away,
    })
}

fn my_keys(conn: &Connection) -> anyhow::Result<MemberKeys> {
    let (signing, ecdh): (Vec<u8>, Vec<u8>) =
        conn.query_row("SELECT signing, ecdh FROM thread", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    Secret::from_slice(&signing)
        .zip(Secret::from_slice(&ecdh))
        .map(|(signing, ecdh)| MemberKeys { signing, ecdh })
        .context("this copy of the thread is damaged")
}

fn set_halt(conn: &Connection, halt: &Halt) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE thread SET halted = coalesce(halted, ?1)",
        [serde_json::to_string(halt)?],
    )?;
    Ok(())
}

fn set_trouble(conn: &Connection, trouble: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE thread SET trouble = ?1", [trouble])?;
    Ok(())
}

fn set_unclean(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("UPDATE thread SET unclean = abs(unclean) + 1", [])?;
    Ok(())
}

/// The thread key with this number, if this machine has it.
fn thread_key(conn: &Connection, number: u32) -> rusqlite::Result<Option<ThreadKey>> {
    let secret: Option<Vec<u8>> = conn
        .query_row("SELECT secret FROM keys WHERE number = ?1", [number], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(secret
        .and_then(|bytes| Secret::from_slice(&bytes))
        .map(|secret| ThreadKey { number, secret }))
}

fn keep_key(conn: &Connection, key: &ThreadKey) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO keys (number, secret) VALUES (?1, ?2)",
        params![key.number, key.secret.expose()],
    )?;
    Ok(())
}

/// Read the entries that this or another process stored since.
fn catch_up(conn: &Connection, state: &mut State) -> anyhow::Result<()> {
    let mut entries =
        conn.prepare_cached("SELECT head FROM entries WHERE seq > ?1 ORDER BY seq")?;
    let mut rows = entries.query([int(state.seq())])?;
    while let Some(row) = rows.next()? {
        let head: Vec<u8> = row.get(0)?;
        let entry = Envelope::parse(&head).context("this copy of the thread is damaged")?;
        state
            .restore(&entry)
            .context("this copy of the thread is damaged")?;
    }
    Ok(())
}

/// The entry stored at `seq`, without its body.
fn stored(conn: &Connection, seq: u64) -> anyhow::Result<Option<Envelope>> {
    let head: Option<Vec<u8>> = conn
        .query_row("SELECT head FROM entries WHERE seq = ?1", [int(seq)], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(head.map(|head| Envelope::parse(&head)).transpose()?)
}
