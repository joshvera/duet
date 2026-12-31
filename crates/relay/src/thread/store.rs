//! Every thread this server keeps, behind one lock.
//!
//! The database is the truth. What is held in memory for a thread is rebuilt
//! from it, and thrown away whenever a write to it fails.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    entry::Envelope,
    limits::{BATCH_BYTES, BATCH_ENTRIES},
    state::State,
    turn::Turn,
    wire::{Blob, ClientMessage, Delivered, Problem, ProblemCode, ServerMessage},
};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::watch;
use tracing::{debug, trace, warn};

use super::{
    Clock, Limits,
    quota::{Pool, Usage},
    sqlite::{int, truncate_log, uint},
    turns::Turns,
};
use crate::limits::Bucket;

/// Each step of a thread's turn, told while the store is locked, so in the
/// order they happened. The tests check them against the model in
/// `docs/specs/thread_turn_traces.spock`.
const TURN_STEPS: &str = "duet::thread::turn";

/// Threads kept in memory with nobody connected.
const IDLE_LOADED: usize = 16;

/// What the connections of a thread are told, always the newest of it.
#[derive(Clone, Debug, Default)]
pub(crate) struct News {
    pub(crate) seq: u64,
    pub(crate) turn: Turn,
    /// The thread is no longer here, and why.
    pub(crate) gone: Option<Problem>,
}

/// One thread in memory.
pub(crate) struct Loaded {
    pub(crate) state: State,
    pub(crate) turns: Turns,
    pub(crate) usage: Usage,
    pub(crate) creator: String,
    pub(crate) ends_at: u64,
    pub(crate) news: watch::Sender<News>,
    /// How fast each member sends what.
    pub(crate) rates: HashMap<(MemberId, Rate), Bucket>,
    used_at: u64,
}

/// What is counted apart, so that a busy owner can still remove someone, and
/// anyone can still stop a teammate's agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Rate {
    Content,
    Control,
    /// Messages that are no entries: claims, renewals, stops and the like.
    Turn,
}

pub(crate) struct Store {
    pub(crate) db: Connection,
    pub(crate) loaded: HashMap<ThreadId, Loaded>,
    pub(crate) limits: Limits,
    pub(crate) clock: Clock,
    /// Bytes of every thread, and whose creation token made it.
    pub(crate) sizes: HashMap<ThreadId, (String, u64)>,
    /// Something was erased, and the write-ahead log still has it.
    pub(crate) unclean: bool,
}

pub(crate) fn problem(code: ProblemCode, message: impl Into<String>) -> Problem {
    Problem {
        code,
        message: message.into(),
        retry_after: None,
    }
}

/// A failure of the database, told to clients without its details.
pub(crate) fn failed(error: &rusqlite::Error) -> Problem {
    warn!(%error, "the thread database failed");
    problem(ProblemCode::Server, "the server could not use its database")
}

pub(crate) fn no_thread() -> Problem {
    problem(
        ProblemCode::NoThread,
        "this server has no such thread, or no longer: it may have ended",
    )
}

pub(crate) fn ended() -> Problem {
    problem(ProblemCode::Ended, "the thread has ended")
}

pub(crate) fn unauthorized() -> Problem {
    problem(
        ProblemCode::Unauthorized,
        "the server does not accept this token or signature, or no longer",
    )
}

impl Store {
    pub(crate) fn new(db: Connection, limits: Limits, clock: Clock) -> rusqlite::Result<Self> {
        let mut sizes = HashMap::new();
        {
            let mut all = db.prepare(
                "SELECT id, creator,
                    (SELECT coalesce(sum(length(head) + coalesce(length(body), 0)), 0)
                     FROM entries WHERE thread = id)
                 FROM threads",
            )?;
            let rows = all.query_map([], |row| {
                Ok((ThreadId(row.get(0)?), (row.get(1)?, uint(row.get(2)?))))
            })?;
            for row in rows {
                let (thread, size) = row?;
                sizes.insert(thread, size);
            }
        }
        Ok(Self {
            db,
            loaded: HashMap::new(),
            limits,
            clock,
            sizes,
            // A crash can have come between an erasure and the checkpoint.
            unclean: true,
        })
    }

    /// The thread, in memory. An ended one is deleted instead.
    pub(crate) fn load(&mut self, thread: ThreadId) -> Result<&mut Loaded, Problem> {
        let now = self.clock.now();
        if !self.loaded.contains_key(&thread) {
            let loaded = self.read(thread, now).map_err(|error| failed(&error))?;
            self.make_room();
            self.loaded.insert(thread, loaded.ok_or_else(no_thread)?);
        }
        let ends_at = self.loaded.get(&thread).map_or(0, |known| known.ends_at);
        if now >= ends_at {
            self.delete(thread, ended())?;
            return Err(ended());
        }
        let loaded = self.loaded.get_mut(&thread).ok_or_else(no_thread)?;
        loaded.used_at = now;
        Ok(loaded)
    }

    fn read(&self, thread: ThreadId, now: u64) -> rusqlite::Result<Option<Loaded>> {
        let row = self
            .db
            .query_row(
                "SELECT creator, ends_at, turns FROM threads WHERE id = ?1",
                [thread.0],
                |row| {
                    let turns: String = row.get(2)?;
                    Ok((row.get(0)?, uint(row.get(1)?), turns))
                },
            )
            .optional()?;
        let Some((creator, ends_at, turns)) = row else {
            return Ok(None);
        };
        let mut state = State::new(thread);
        let mut usage = Usage::default();
        let mut entries = self.db.prepare_cached(
            "SELECT head, coalesce(length(body), 0), pool FROM entries
             WHERE thread = ?1 ORDER BY seq",
        )?;
        let mut rows = entries.query([thread.0])?;
        while let Some(row) = rows.next()? {
            let head: Vec<u8> = row.get(0)?;
            let entry = Envelope::parse(&head).map_err(|error| corrupt(&error))?;
            state.restore(&entry).map_err(|error| corrupt(&error))?;
            let size = head.len() as u64 + uint(row.get(1)?);
            usage.add(
                Pool::from_code(row.get(2)?),
                entry.header.id.member,
                1,
                size,
            );
        }
        let turns = serde_json::from_str::<Turns>(&turns)
            .map_err(|error| corrupt(&error))?
            .restarted(now);
        trace!(
            target: TURN_STEPS, %thread, step = "read",
            turns = json(&turns), turn = json(&turns.turn(now)),
        );
        let news = News {
            seq: state.seq(),
            turn: turns.turn(now),
            gone: None,
        };
        Ok(Some(Loaded {
            state,
            turns,
            usage,
            creator,
            ends_at,
            news: watch::Sender::new(news),
            rates: HashMap::new(),
            used_at: now,
        }))
    }

    /// Forget the threads nobody is connected to, but for the last few.
    fn make_room(&mut self) {
        let mut idle: Vec<(u64, ThreadId)> = self
            .loaded
            .iter()
            // A lease that runs out has to be seen, and kept.
            .filter(|(_, loaded)| loaded.news.receiver_count() == 0 && !loaded.turns.is_held())
            .map(|(id, loaded)| (loaded.used_at, *id))
            .collect();
        idle.sort_unstable();
        let extra = idle.len().saturating_sub(IDLE_LOADED - 1);
        for (_, id) in idle.into_iter().take(extra) {
            self.loaded.remove(&id);
        }
    }

    /// Delete a thread and everything about it, and tell whoever is
    /// connected why.
    pub(crate) fn delete(&mut self, thread: ThreadId, why: Problem) -> Result<(), Problem> {
        let delete = || -> rusqlite::Result<()> {
            let tx = self.db.unchecked_transaction()?;
            for table in ["entries", "invites"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE thread = ?1"),
                    [thread.0],
                )?;
            }
            tx.execute("DELETE FROM threads WHERE id = ?1", [thread.0])?;
            tx.commit()
        };
        delete().map_err(|error| failed(&error))?;
        self.sizes.remove(&thread);
        if let Some(loaded) = self.loaded.remove(&thread) {
            loaded.news.send_modify(|news| news.gone = Some(why));
        }
        self.unclean = true;
        self.clean();
        debug!(%thread, "thread deleted");
        Ok(())
    }

    /// Empty the write-ahead log after something was erased. If a reader is
    /// in the way, the next [`Store::tick`] tries again.
    pub(crate) fn clean(&mut self) {
        if !self.unclean {
            return;
        }
        match truncate_log(&self.db) {
            Ok(done) => self.unclean = !done,
            Err(error) => warn!(%error, "could not empty the write-ahead log"),
        }
    }

    /// Entries after `after` for a member, a batch at most.
    pub(crate) fn entries_after(
        &mut self,
        thread: ThreadId,
        member: MemberId,
        after: u64,
    ) -> Result<Vec<Delivered>, Problem> {
        self.member(thread, member)?;
        self.page(thread, after).map_err(|error| failed(&error))
    }

    fn page(&self, thread: ThreadId, after: u64) -> rusqlite::Result<Vec<Delivered>> {
        let mut entries = self.db.prepare_cached(
            "SELECT seq, head, body, at, late FROM entries
             WHERE thread = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let mut rows = entries.query(params![thread.0, int(after), BATCH_ENTRIES as i64])?;
        let mut page = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let mut entry: Vec<u8> = row.get(1)?;
            let body: Option<Vec<u8>> = row.get(2)?;
            if let Some(body) = body {
                duet_protocol::thread::entry::put_body(&mut entry, &body);
            }
            bytes += entry.len();
            if bytes > BATCH_BYTES && !page.is_empty() {
                break;
            }
            page.push(Delivered {
                seq: uint(row.get(0)?),
                entry: Blob(entry),
                at: uint(row.get(3)?),
                late: row.get(4)?,
            });
        }
        Ok(page)
    }

    /// The thread, if `member` may still use it.
    pub(crate) fn member(
        &mut self,
        thread: ThreadId,
        member: MemberId,
    ) -> Result<&mut Loaded, Problem> {
        let loaded = self.load(thread)?;
        if loaded.state.signing_key(member).is_none() {
            return Err(unauthorized());
        }
        Ok(loaded)
    }

    /// The entry hash at `seq`.
    pub(crate) fn hash_at(&self, thread: ThreadId, seq: u64) -> rusqlite::Result<Option<Hash>> {
        let head: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT head FROM entries WHERE thread = ?1 AND seq = ?2",
                params![thread.0, int(seq)],
                |row| row.get(0),
            )
            .optional()?;
        head.map(|head| Envelope::parse(&head).map(|entry| entry.hash()))
            .transpose()
            .map_err(|error| corrupt(&error))
    }

    /// How long `member` has to wait before the server looks at one more
    /// message that is no entry, or none if it is taken now.
    pub(crate) fn turn_wait(
        &mut self,
        thread: ThreadId,
        member: MemberId,
    ) -> Result<Option<Duration>, Problem> {
        let rate = f64::from(self.limits.turns_per_minute.max(1)) / 60.0;
        let burst = f64::from(self.limits.turn_burst.max(1));
        let now = Instant::now();
        let loaded = self.member(thread, member)?;
        let bucket = loaded
            .rates
            .entry((member, Rate::Turn))
            .or_insert_with(|| Bucket::full(burst, now));
        Ok(bucket.take(now, rate, burst).err())
    }

    /// Take a message about the turn: change it, keep it, and tell everyone.
    pub(crate) fn turn(
        &mut self,
        thread: ThreadId,
        member: MemberId,
        message: &ClientMessage,
    ) -> Result<Option<ServerMessage>, Problem> {
        let now = self.clock.now();
        let loaded = self.member(thread, member)?;
        let before = loaded.turns.turn(now);
        let answer = loaded.turns.take(member, message, now);
        let turns = serde_json::to_string(&loaded.turns)
            .map_err(|_| problem(ProblemCode::Server, "the server could not keep the turn"))?;
        let turn = loaded.turns.turn(now);
        if let Err(error) = keep_turns(&self.db, thread, &turns) {
            self.loaded.remove(&thread);
            return Err(failed(&error));
        }
        trace!(
            target: TURN_STEPS, %thread, step = "message", member = member.0,
            message = json(message), before = json(&before), turns, turn = json(&turn),
        );
        if let Some(loaded) = self.loaded.get(&thread) {
            tell_turn(loaded, turn);
        }
        Ok(answer)
    }

    /// Now and then: leases that ran out, and what has to be deleted.
    pub(crate) fn tick(&mut self) {
        let now = self.clock.now();
        for (thread, loaded) in &mut self.loaded {
            if !loaded.turns.lapse(now) {
                continue;
            }
            // Should this fail, a restart gives the holder one more lease.
            let kept = keep_turns(&self.db, *thread, &json(&loaded.turns));
            if let Err(error) = kept {
                failed(&error);
            }
            let turn = loaded.turns.turn(now);
            trace!(target: TURN_STEPS, %thread, step = "lapsed", turn = json(&turn));
            tell_turn(loaded, turn);
        }
        let idle_since = now.saturating_sub(self.limits.idle_secs);
        let over = self
            .db
            .prepare_cached(
                "SELECT id, ends_at <= ?1 FROM threads WHERE ends_at <= ?1 OR active_at < ?2",
            )
            .and_then(|mut threads| {
                let rows = threads.query_map([int(now), int(idle_since)], |row| {
                    Ok((ThreadId(row.get(0)?), row.get::<_, bool>(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            });
        match over {
            Ok(over) => {
                for (thread, at_its_end) in over {
                    let why = if at_its_end { ended() } else { no_thread() };
                    // It is logged, and tried again at the next tick.
                    let _ = self.delete(thread, why);
                }
            },
            Err(error) => {
                failed(&error);
            },
        }
        match self.db.execute(
            "DELETE FROM invites WHERE token IS NOT NULL AND expiry <= ?1",
            [int(now)],
        ) {
            Ok(0) => {},
            Ok(_) => self.unclean = true,
            Err(error) => {
                failed(&error);
            },
        }
        self.clean();
    }
}

fn keep_turns(db: &Connection, thread: ThreadId, turns: &str) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE threads SET turns = ?2 WHERE id = ?1",
        params![thread.0, turns],
    )
}

fn tell_turn(loaded: &Loaded, turn: Turn) {
    loaded.news.send_if_modified(|news| {
        let changed = news.turn != turn;
        news.turn = turn;
        changed
    });
}

/// For the trace, which is off unless somebody asks for it.
fn json(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Stored bytes that do not read back.
fn corrupt(error: &impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(format!("stored data is damaged: {error}").into())
}
