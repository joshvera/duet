//! Taking entries into a thread.

use duet_protocol::thread::{
    MemberId, ThreadId,
    entry::Envelope,
    limits::{INVITE_LIFE_SECS, MAX_END_AHEAD_SECS, ends_at},
    public::Public,
    state::{Refusal, State},
    wire::{InviteRecord, Outcome, Problem, ProblemCode, Receipt},
};
use rusqlite::{Transaction, params};
use std::time::Instant;
use tracing::debug;

use super::{
    creators,
    quota::{Pool, server_fits},
    sqlite::{int, uint},
    store::{Loaded, Rate, Store, ended, failed, problem, unauthorized},
    turns::Turns,
};
use crate::limits::Bucket;

/// What storing one batch leads to, once it is committed.
#[derive(Default)]
struct Effects {
    erased: bool,
    removed: Vec<MemberId>,
}

/// Why an entry could not be stored: its own fault, or the database's.
enum Failure {
    Refused(Problem),
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<Problem> for Failure {
    fn from(problem: Problem) -> Self {
        Self::Refused(problem)
    }
}

fn refusal(refusal: Refusal) -> Problem {
    let code = match refusal {
        Refusal::Invalid(_) => ProblemCode::Invalid,
        Refusal::NeedsNewer(_) => ProblemCode::UnknownType,
    };
    problem(code, refusal.to_string())
}

fn parse(bytes: &[u8]) -> Result<Envelope, Problem> {
    Envelope::parse(bytes).map_err(|invalid| refusal(Refusal::Invalid(invalid)))
}

fn full(message: &str) -> Problem {
    problem(ProblemCode::Full, message)
}

/// What the server asks of any entry before it looks at the thread.
fn acceptable(entry: &Envelope) -> Result<(), Problem> {
    if let Public::Minor { code, .. } | Public::Unknown { code, .. } = entry.header.public {
        return Err(problem(
            ProblemCode::UnknownType,
            format!("this server does not know entries of type {code:#04x}: update it first"),
        ));
    }
    if entry.lacks_body() {
        return Err(problem(
            ProblemCode::BodyMissing,
            "the entry came without its body",
        ));
    }
    // Clients would go on without it, and nobody could read it.
    entry
        .check_body()
        .map_err(|invalid| refusal(Refusal::Invalid(invalid)))
}

impl Store {
    /// Start a thread with its `created` entry.
    pub(crate) fn create(&mut self, token: &str, bytes: &[u8]) -> Result<Receipt, Problem> {
        let creator = creators::whose(&self.db, token)
            .map_err(|error| failed(&error))?
            .ok_or_else(unauthorized)?;
        let entry = parse(bytes)?;
        let thread = entry.header.thread;
        let hash = entry.hash();
        if self.sizes.contains_key(&thread) {
            self.load(thread)?;
            let first = self.hash_at(thread, 1).map_err(|error| failed(&error))?;
            let outcome = if first == Some(hash) {
                Outcome::Duplicate { seq: 1 }
            } else {
                Outcome::Refused {
                    problem: problem(ProblemCode::Conflict, "another thread has this id"),
                }
            };
            return Ok(Receipt {
                entry: hash,
                outcome,
            });
        }
        acceptable(&entry)?;
        let mut state = State::new(thread);
        state.apply(&entry).map_err(refusal)?;
        let now = self.clock.now();
        // As it was signed, before it is made into anything smaller.
        let end = state.signed_end();
        if end <= now {
            return Err(ended());
        }
        if end > now.saturating_add(MAX_END_AHEAD_SECS) {
            return Err(problem(
                ProblemCode::Invalid,
                "the end of the thread is more than 30 days away, or your clock is wrong",
            ));
        }
        self.room_for_thread(&creator, bytes.len() as u64)?;
        let create = || -> rusqlite::Result<()> {
            let tx = self.db.unchecked_transaction()?;
            let turns = serde_json::to_string(&Turns::default()).unwrap_or_default();
            tx.execute(
                "INSERT INTO threads (id, creator, ends_at, active_at, turns)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![thread.0, creator, int(ends_at(end, now)), int(now), turns],
            )?;
            insert(&tx, &entry, 1, now, false, Pool::General)?;
            tx.commit()
        };
        create().map_err(|error| failed(&error))?;
        self.sizes.insert(thread, (creator, bytes.len() as u64));
        debug!(%thread, "thread created");
        Ok(Receipt {
            entry: hash,
            outcome: Outcome::Stored { seq: 1 },
        })
    }

    fn room_for_thread(&self, creator: &str, bytes: u64) -> Result<(), Problem> {
        let mine = self.sizes.values().filter(|(owner, _)| owner == creator);
        if mine.clone().count() >= self.limits.token_threads {
            return Err(full("your creation token has as many threads as it may"));
        }
        if mine.map(|(_, size)| size).sum::<u64>() + bytes > self.limits.token_bytes {
            return Err(full("your creation token has used up its space"));
        }
        let used: u64 = self.sizes.values().map(|(_, size)| size).sum();
        if self.sizes.len() >= self.limits.threads
            || !server_fits(used, &Public::Content, bytes, &self.limits)
        {
            return Err(full("the server is full"));
        }
        Ok(())
    }

    /// Take a member's entries, in order. All that are accepted are on disk
    /// before this returns, and nobody hears of one before that.
    pub(crate) fn append(
        &mut self,
        thread: ThreadId,
        member: MemberId,
        entries: &[Vec<u8>],
        record: Option<&InviteRecord>,
    ) -> Result<Vec<Receipt>, Problem> {
        self.member(thread, member)?;
        self.store(
            thread,
            entries,
            |entry| {
                if entry.header.id.member != member {
                    return Err(problem(ProblemCode::Unauthorized, "not your own entry"));
                }
                match (&entry.header.public, record) {
                    (Public::MemberAdded { .. }, None) => Err(problem(
                        ProblemCode::BadRequest,
                        "an invite needs its record",
                    )),
                    (Public::MemberAdded { member, .. }, Some(record))
                        if record.member == *member =>
                    {
                        Ok(())
                    },
                    (_, Some(_)) => Err(problem(
                        ProblemCode::BadRequest,
                        "the invite record is not this entry's",
                    )),
                    (_, None) => Ok(()),
                }
            },
            record,
        )
    }

    /// Store what is acceptable of `entries`, in one transaction.
    pub(crate) fn store(
        &mut self,
        thread: ThreadId,
        entries: &[Vec<u8>],
        allowed: impl Fn(&Envelope) -> Result<(), Problem>,
        record: Option<&InviteRecord>,
    ) -> Result<Vec<Receipt>, Problem> {
        self.load(thread)?;
        // Out of the map while it changes: if anything below fails, what is
        // in memory is gone and the next use reads the database again.
        let mut loaded = self
            .loaded
            .remove(&thread)
            .ok_or_else(super::store::no_thread)?;
        let mut effects = Effects::default();
        let stored = self.store_in(&mut loaded, entries, allowed, record, &mut effects);
        let receipts = match stored {
            Ok(receipts) => receipts,
            Err(error) => {
                // Whoever is connected goes on once it is loaded again.
                self.reload(thread, loaded);
                return Err(failed(&error));
            },
        };
        self.sizes
            .insert(thread, (loaded.creator.clone(), loaded.usage.bytes()));
        let (seq, turn) = (loaded.state.seq(), loaded.turns.turn(self.clock.now()));
        self.unclean |= effects.erased;
        loaded.news.send_if_modified(|news| {
            let changed = news.seq != seq || news.turn != turn;
            (news.seq, news.turn) = (seq, turn);
            changed
        });
        self.loaded.insert(thread, loaded);
        self.clean();
        Ok(receipts)
    }

    /// After a failed write: the state is read back, and the connections of
    /// `old` keep their channel.
    fn reload(&mut self, thread: ThreadId, old: Loaded) {
        if let Ok(fresh) = self.load(thread) {
            fresh.news = old.news;
        }
    }

    fn store_in(
        &self,
        loaded: &mut Loaded,
        entries: &[Vec<u8>],
        allowed: impl Fn(&Envelope) -> Result<(), Problem>,
        record: Option<&InviteRecord>,
        effects: &mut Effects,
    ) -> rusqlite::Result<Vec<Receipt>> {
        let tx = self.db.unchecked_transaction()?;
        let mut receipts = Vec::with_capacity(entries.len());
        let mut too_fast = None;
        for bytes in entries {
            let entry = match parse(bytes) {
                Ok(entry) => entry,
                Err(problem) => {
                    // Its hash cannot be taken, so name it by its bytes: no
                    // honest client waits for this one.
                    receipts.push(Receipt {
                        entry: duet_protocol::thread::entry::body_hash(bytes),
                        outcome: Outcome::Refused { problem },
                    });
                    continue;
                },
            };
            let outcome = match &too_fast {
                // The rest would leave a hole where this one belongs.
                Some(problem) => Err(Failure::Refused(Problem::clone(problem))),
                None => allowed(&entry)
                    .map_err(Failure::Refused)
                    .and_then(|()| self.store_one(&tx, loaded, &entry, record, effects)),
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(Failure::Database(error)) => return Err(error),
                Err(Failure::Refused(problem)) => {
                    if problem.code == ProblemCode::TooFast {
                        too_fast = Some(problem.clone());
                    }
                    Outcome::Refused { problem }
                },
            };
            receipts.push(Receipt {
                entry: entry.hash(),
                outcome,
            });
        }
        if !effects.removed.is_empty() {
            for member in &effects.removed {
                loaded.turns.drop_member(*member);
            }
            // Otherwise a restart would give a removed member the turn back.
            let turns = serde_json::to_string(&loaded.turns)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
            tx.execute(
                "UPDATE threads SET turns = ?2 WHERE id = ?1",
                params![loaded.state.thread().0, turns],
            )?;
        }
        tx.commit()?;
        Ok(receipts)
    }

    fn store_one(
        &self,
        tx: &Transaction<'_>,
        loaded: &mut Loaded,
        entry: &Envelope,
        record: Option<&InviteRecord>,
        effects: &mut Effects,
    ) -> Result<Outcome, Failure> {
        let thread = entry.header.thread;
        let member = entry.header.id.member;
        if let Some((seq, ..)) = loaded.state.entry(&entry.header.id) {
            // Nothing changes. Above all, the body is not stored again.
            return if self.hash_at(thread, seq)? == Some(entry.hash()) {
                Ok(Outcome::Duplicate { seq })
            } else {
                Err(problem(
                    ProblemCode::Conflict,
                    "the thread has another entry with this producer and number",
                )
                .into())
            };
        }
        acceptable(entry)?;
        let public = &entry.header.public;
        self.not_too_fast(loaded, member, public)?;
        let bytes = entry.bytes().len() as u64;
        let pool = self.pool(loaded, member, public, bytes)?;
        let now = self.clock.now();
        if let (Public::MemberAdded { .. }, Some(record)) = (public, record) {
            self.check_invite(loaded, record, now)?;
        }
        let seq = loaded.state.apply(entry).map_err(refusal)?;
        let turn = entry.header.turn;
        let late = turn != 0 && turn != loaded.turns.number();
        insert(tx, entry, seq, now, late, pool)?;
        loaded.usage.add(pool, member, 1, bytes);
        tx.execute(
            "UPDATE threads SET active_at = ?2 WHERE id = ?1",
            params![thread.0, int(now)],
        )?;
        match public {
            Public::MemberAdded { member, .. } => {
                if let Some(record) = record {
                    tx.execute(
                        "INSERT INTO invites (thread, member, token, expiry, record)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            thread.0,
                            member.0,
                            record.token_hash.0,
                            int(record
                                .expiry
                                .min(now.saturating_add(INVITE_LIFE_SECS))
                                .min(loaded.ends_at)),
                            record.encode()
                        ],
                    )?;
                }
            },
            Public::Redacted { target, .. } => {
                if let Some((seq, ..)) = loaded.state.entry(target) {
                    let (size, pool) = tx.query_row(
                        "SELECT coalesce(length(body), 0), pool FROM entries
                         WHERE thread = ?1 AND seq = ?2",
                        params![thread.0, int(seq)],
                        |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
                    )?;
                    tx.execute(
                        "UPDATE entries SET body = NULL WHERE thread = ?1 AND seq = ?2",
                        params![thread.0, int(seq)],
                    )?;
                    loaded
                        .usage
                        .erased(Pool::from_code(pool), target.member, uint(size));
                    effects.erased = true;
                }
            },
            Public::MemberRemoved {
                cancelled, removed, ..
            } => {
                for id in cancelled.iter().chain(removed) {
                    tx.execute(
                        "DELETE FROM invites WHERE thread = ?1 AND member = ?2",
                        params![thread.0, id.0],
                    )?;
                }
                effects.removed.extend(removed);
                forget_used_records(tx, entry)?;
                effects.erased = true;
            },
            Public::MemberKey { .. } => {
                // Ends the admission token, in the same transaction.
                tx.execute(
                    "UPDATE invites SET token = NULL WHERE thread = ?1 AND member = ?2",
                    params![thread.0, member.0],
                )?;
            },
            Public::KeyChanged(_) => {
                forget_used_records(tx, entry)?;
                effects.erased = true;
            },
            _ => {},
        }
        Ok(Outcome::Stored { seq })
    }

    fn not_too_fast(
        &self,
        loaded: &mut Loaded,
        member: MemberId,
        public: &Public,
    ) -> Result<(), Problem> {
        let rate = f64::from(self.limits.appends_per_minute) / 60.0;
        let burst = f64::from(self.limits.append_burst);
        let now = Instant::now();
        let kind = match public {
            Public::Content => Rate::Content,
            _ => Rate::Control,
        };
        let bucket = loaded
            .rates
            .entry((member, kind))
            .or_insert_with(|| Bucket::full(burst, now));
        bucket.take(now, rate, burst).map_err(|wait| Problem {
            code: ProblemCode::TooFast,
            message: "too many entries at once".into(),
            retry_after: Some(wait.as_secs().saturating_add(1)),
        })
    }

    fn pool(
        &self,
        loaded: &Loaded,
        member: MemberId,
        public: &Public,
        bytes: u64,
    ) -> Result<Pool, Problem> {
        let limits = &self.limits;
        let content = matches!(public, Public::Content);
        if content && !loaded.usage.member_fits(member, bytes, limits) {
            return Err(full("you have used up your share of this thread"));
        }
        let of_token = self.sizes.iter().filter(|(id, (creator, _))| {
            *creator == loaded.creator && **id != loaded.state.thread()
        });
        let of_token = of_token.map(|(_, (_, size))| size).sum::<u64>() + loaded.usage.bytes();
        if Pool::kept_for(public) == Pool::General
            && of_token.saturating_add(bytes) > limits.token_bytes
        {
            return Err(full("this thread's creation token has used up its space"));
        }
        let others = self
            .sizes
            .iter()
            .filter(|(id, _)| **id != loaded.state.thread());
        let used = others.map(|(_, (_, size))| size).sum::<u64>() + loaded.usage.bytes();
        if !server_fits(used, public, bytes, limits) {
            return Err(full("the server is full"));
        }
        loaded
            .usage
            .pool_for(public, bytes, limits)
            .ok_or_else(|| full("the thread is full: start a new one"))
    }

    fn check_invite(
        &self,
        loaded: &Loaded,
        record: &InviteRecord,
        now: u64,
    ) -> Result<(), Problem> {
        if loaded.state.keyed().count() + loaded.state.invited().count() >= self.limits.members {
            return Err(full("the thread has as many members as this server allows"));
        }
        let key = loaded.state.current_key().map(|key| key.number);
        if record.expiry <= now || key != Some(record.key) {
            return Err(problem(
                ProblemCode::BadRequest,
                "the invite has expired already, or does not hold the current key",
            ));
        }
        Ok(())
    }
}

/// The first key change after a join wraps the key for whoever joined, so the
/// invite's copy is not needed any more, opened or not.
fn forget_used_records(tx: &Transaction<'_>, entry: &Envelope) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM invites WHERE thread = ?1 AND token IS NULL",
        [entry.header.thread.0],
    )?;
    Ok(())
}

fn insert(
    tx: &Transaction<'_>,
    entry: &Envelope,
    seq: u64,
    now: u64,
    late: bool,
    pool: Pool,
) -> rusqlite::Result<()> {
    let body = Some(entry.sealed()).filter(|body| !body.is_empty());
    tx.execute(
        "INSERT INTO entries (thread, seq, member, head, body, at, late, pool)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            entry.header.thread.0,
            int(seq),
            entry.header.id.member.0,
            entry.bytes_without_body(),
            body,
            int(now),
            late,
            pool.code()
        ],
    )?;
    Ok(())
}
