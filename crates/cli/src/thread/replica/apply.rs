//! Taking in the log: judging each entry, keeping keys, opening bodies and
//! erasing what was redacted.

use anyhow::Context;
use duet_protocol::thread::{
    Hash, MemberId,
    body::is_object,
    entry::{EntryId, Envelope},
    public::{KeyChange, Public},
    state::{Refusal, State},
    wire::{Delivered, InviteRecord},
};
use duet_relay::thread::sqlite::{int, uint};
use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    Halt, Replica, ThreadKey, keep_key, meta, my_keys, outbox::new_producer, owner, set_halt,
    set_trouble, set_unclean, stored, thread_key,
};
use crate::thread::crypto::Invite;

/// What became of an entry's body on this machine, as `entries.state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyState {
    /// It never had one.
    None,
    Open,
    /// Sealed under a key that this machine does not have yet.
    Locked,
    /// It does not open or parse, though its key is here.
    Unreadable,
    /// The server gave the entry without it, or with one that is not its
    /// author's, and no redaction says why.
    Withheld,
    Erased,
}

impl BodyState {
    pub(super) fn code(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Open => 1,
            Self::Locked => 2,
            Self::Unreadable => 3,
            Self::Withheld => 4,
            Self::Erased => 5,
        }
    }

    pub(super) fn from_code(code: i64) -> Self {
        match code {
            0 => Self::None,
            1 => Self::Open,
            2 => Self::Locked,
            4 => Self::Withheld,
            5 => Self::Erased,
            _ => Self::Unreadable,
        }
    }
}

/// What taking in a batch led to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    /// The newest entry now here.
    pub(crate) seq: u64,
    pub(crate) halted: Option<Halt>,
}

/// Why an entry could not be taken in.
enum Stop {
    Halt(Halt),
    Error(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Stop {
    fn from(error: E) -> Self {
        Self::Error(error.into())
    }
}

impl Replica {
    /// Take in what the server sent. It stops for good at an entry that is
    /// not valid, or that is not the one this machine already has.
    pub(crate) fn apply(&mut self, entries: &[Delivered]) -> anyhow::Result<Applied> {
        let applied = self.write(|tx, state| {
            let mut halted = meta(tx)?.halted;
            for entry in entries {
                if halted.is_some() {
                    break;
                }
                match take_in(tx, state, entry) {
                    Ok(()) => {},
                    Err(Stop::Halt(halt)) => {
                        set_halt(tx, &halt)?;
                        halted = Some(halt);
                    },
                    Err(Stop::Error(error)) => return Err(error),
                }
            }
            super::outbox::retire_stale_retries(tx, state)?;
            owner::settle_hold(tx, state)?;
            Ok(Applied {
                seq: state.seq(),
                halted,
            })
        })?;
        self.clean()?;
        Ok(applied)
    }

    /// Compare this copy with where the server says it is. `server_log` is
    /// the server's log hash at the lower of the two ends, when this copy
    /// was at `asked`: another process may have taken in more since.
    pub(crate) fn compare(
        &mut self,
        server_seq: u64,
        server_log: Hash,
        asked: u64,
    ) -> anyhow::Result<Option<Halt>> {
        self.write(|tx, state| {
            let lower = server_seq.min(asked);
            let halt = if state.log_hash(lower) != Some(server_log) {
                Halt::TwoHistories { seq: lower }
            } else if server_seq < asked {
                Halt::ServerBehind {
                    seq: asked,
                    server: server_seq,
                }
            } else {
                return Ok(None);
            };
            set_halt(tx, &halt)?;
            Ok(Some(halt))
        })
    }

    /// Take the thread key out of the invite's record: check it against the
    /// log, keep it, and forget the invite. After this the link is no use.
    pub(crate) fn open_record(&mut self, record: &InviteRecord) -> anyhow::Result<()> {
        let thread = self.thread;
        self.write(|tx, state| {
            let secret: Option<Vec<u8>> =
                tx.query_row("SELECT invite FROM thread", [], |row| row.get(0))?;
            let Some(secret) = secret.and_then(|s| crate::thread::secret::Secret::from_slice(&s))
            else {
                // Opened before, and the server had not heard.
                return Ok(());
            };
            let key = Invite::new(thread, secret).open_record(record)?;
            check(state, &key)?;
            keep_key(tx, &key)?;
            walk_back(tx, state, key)?;
            open_locked(tx, state)?;
            tx.execute("UPDATE thread SET invite = NULL", [])?;
            set_unclean(tx)?;
            Ok(())
        })?;
        self.clean()
    }

    /// Forget the invite, once a key came another way: with the first key
    /// change after the join, which ends the record.
    pub(crate) fn forget_invite(&mut self) -> anyhow::Result<()> {
        self.write(|tx, _| {
            let forgotten = tx.execute(
                "UPDATE thread SET invite = NULL WHERE invite IS NOT NULL",
                [],
            )?;
            if forgotten > 0 {
                set_unclean(tx)?;
            }
            Ok(())
        })?;
        self.clean()
    }
}

fn take_in(tx: &Transaction<'_>, state: &mut State, delivered: &Delivered) -> Result<(), Stop> {
    let seq = delivered.seq;
    let invalid = |refusal: Refusal| match refusal {
        Refusal::Invalid(rule) => Stop::Halt(Halt::Invalid {
            seq,
            rule: rule.to_string(),
        }),
        Refusal::NeedsNewer(code) => Stop::Halt(Halt::NeedsNewer { seq, code }),
    };
    let entry = Envelope::received(&delivered.entry.0).map_err(|rule| invalid(rule.into()))?;
    let hash = entry.hash();
    if seq <= state.seq() {
        // Another process of ours was faster, or the server repeats itself.
        let known = stored(tx, seq)?.map(|known| known.hash());
        return if known == Some(hash) {
            Ok(())
        } else {
            Err(Stop::Halt(Halt::TwoHistories { seq }))
        };
    }
    if seq != state.seq() + 1 {
        return Err(Stop::Error(anyhow::anyhow!(
            "the server left out entries: {} follows {}",
            seq,
            state.seq()
        )));
    }
    // A receipt that put another entry here was about another history.
    let otherwise: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = ?1 AND hash <> ?2)",
        params![int(seq), hash.0],
        |row| row.get(0),
    )?;
    if otherwise {
        return Err(Stop::Halt(Halt::TwoHistories { seq }));
    }
    if seq == 1 && hash != meta(tx)?.root {
        return Err(Stop::Halt(Halt::TwoHistories { seq }));
    }
    if !is_mine_or_anothers(tx, state, &entry)? {
        return Err(Stop::Halt(Halt::OtherKeys {
            seq,
            me: entry.header.id.member,
        }));
    }
    state.apply(&entry).map_err(invalid)?;
    let body = body_of(tx, state, &entry)?;
    tx.execute(
        "INSERT INTO entries (seq, head, sealed, body, state, at, late)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            int(seq),
            entry.bytes_without_body(),
            (body.0 == BodyState::Locked).then(|| entry.sealed()),
            body.1,
            body.0.code(),
            int(delivered.at),
            delivered.late
        ],
    )?;
    mine_is_logged(tx, &entry, seq)?;
    follow(tx, state, &entry)?;
    Ok(())
}

/// Whether an entry that gives this machine's own id its keys gives the ones
/// that were made here. Whoever has the link, with a server that helps, can
/// log keys of their own under that id. Everyone would then compare those.
fn is_mine_or_anothers(
    tx: &Transaction<'_>,
    state: &State,
    entry: &Envelope,
) -> anyhow::Result<bool> {
    let Public::MemberKey { signing, ecdh } = &entry.header.public else {
        return Ok(true);
    };
    let me = meta(tx)?.me;
    // Once the keys are there, the rules refuse any other.
    if entry.header.id.member != me || state.signing_key(me).is_some() {
        return Ok(true);
    }
    let mine = my_keys(tx)?;
    Ok(*signing == mine.signing_point()? && *ecdh == mine.ecdh_point()?)
}

/// Open a body if its key is here.
fn body_of(
    tx: &Transaction<'_>,
    state: &State,
    entry: &Envelope,
) -> anyhow::Result<(BodyState, Option<String>)> {
    if !entry.has_body() {
        return Ok((BodyState::None, None));
    }
    if entry.lacks_body() {
        return Ok((BodyState::Withheld, None));
    }
    let Some(key) = thread_key(tx, entry.header.key)? else {
        return Ok((BodyState::Locked, None));
    };
    check(state, &key)?;
    let text = key
        .open_body(entry)
        .and_then(|plain| String::from_utf8(plain.to_vec()).ok())
        .filter(|text| is_object(text));
    Ok(match text {
        Some(text) => (BodyState::Open, Some(text)),
        None => (BodyState::Unreadable, None),
    })
}

/// Whether the log says that this is the key with that number. One that is
/// not is never used, though the entry that brought it is valid.
fn check(state: &State, key: &ThreadKey) -> anyhow::Result<()> {
    let known = state.key(key.number).map(|known| known.commitment);
    if known != Some(key.commitment(state.thread())?) {
        anyhow::bail!(
            "thread key {} is not the one everyone else was given, so it is not used",
            key.number
        );
    }
    Ok(())
}

/// What an entry of a known type means for this machine.
fn follow(tx: &Transaction<'_>, state: &State, entry: &Envelope) -> anyhow::Result<()> {
    let me = meta(tx)?.me;
    match &entry.header.public {
        Public::KeyChanged(change) => take_key(tx, state, entry, me, change)?,
        Public::MemberRemoved {
            cancelled,
            removed,
            change,
        } => {
            for id in cancelled.iter().chain(removed) {
                tx.execute("DELETE FROM invites WHERE member = ?1", [id.0])?;
                tx.execute("UPDATE late SET dropped = 1 WHERE member = ?1", [id.0])?;
            }
            if removed.contains(&me) || cancelled.contains(&me) {
                set_trouble(tx, "the owner removed this machine from the thread")?;
                return Ok(());
            }
            if me == MemberId::OWNER && !removed.is_empty() {
                tx.execute(
                    "INSERT OR IGNORE INTO removals (seq) VALUES (?1)",
                    [int(state.seq())],
                )?;
            }
            take_key(tx, state, entry, me, change)?;
        },
        Public::Redacted { target, .. } => erase(tx, state, target)?,
        Public::MemberKey { .. } => {
            tx.execute(
                "DELETE FROM invites WHERE member = ?1",
                [entry.header.id.member.0],
            )?;
        },
        Public::Created { .. }
        | Public::MemberAdded { .. }
        | Public::Content
        | Public::Closed
        | Public::Minor { .. }
        | Public::Unknown { .. } => {},
    }
    Ok(())
}

/// Open this machine's copy of a new key. If that fails, its person is told
/// and nothing more is recorded: only the current key may be used.
fn take_key(
    tx: &Transaction<'_>,
    state: &State,
    entry: &Envelope,
    me: MemberId,
    change: &KeyChange,
) -> anyhow::Result<()> {
    if state.signing_key(me).is_none() {
        // Not joined yet at this point of the log.
        return Ok(());
    }
    let keys = my_keys(tx)?;
    let number = entry.header.key.saturating_add(1);
    let opened = keys
        .unwrap_key(state.thread(), me, number, change)
        .and_then(|key| check(state, &key).map(|()| key));
    match opened {
        Ok(key) => {
            tx.execute("UPDATE thread SET trouble = NULL", [])?;
            keep_key(tx, &key)?;
            walk_back(tx, state, key)?;
            open_locked(tx, state)?;
        },
        Err(error) => set_trouble(tx, &format!("{error}. This machine stopped recording"))?,
    }
    Ok(())
}

/// Follow "previous key" back to key 1, or to one this machine has. A key
/// that does not fit is not used, and [`Replica::warning`] tells of it.
fn walk_back(tx: &Transaction<'_>, state: &State, from: ThreadKey) -> anyhow::Result<()> {
    let mut key = from;
    while key.number > 1 && thread_key(tx, key.number - 1)?.is_none() {
        let since = state.key(key.number).map_or(0, |known| known.since);
        let entry = stored(tx, since)?;
        let change = match entry.as_ref().map(|entry| &entry.header.public) {
            Some(Public::KeyChanged(change) | Public::MemberRemoved { change, .. }) => {
                Some(change.clone())
            },
            _ => None,
        };
        let Some(change) = change else {
            anyhow::bail!("the change to key {} is not here", key.number);
        };
        let previous = key
            .previous(state.thread(), &change)
            .and_then(|previous| check(state, &previous).map(|()| previous));
        let Ok(previous) = previous else {
            return Ok(());
        };
        keep_key(tx, &previous)?;
        key = previous;
    }
    Ok(())
}

/// Open the bodies that waited for a key.
fn open_locked(tx: &Transaction<'_>, state: &State) -> anyhow::Result<()> {
    let locked: Vec<(u64, Vec<u8>, Vec<u8>)> = {
        let mut rows = tx.prepare_cached(
            "SELECT seq, head, sealed FROM entries WHERE state = ?1 AND sealed IS NOT NULL",
        )?;
        let rows = rows.query_map([BodyState::Locked.code()], |row| {
            Ok((uint(row.get(0)?), row.get(1)?, row.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (seq, mut envelope, sealed) in locked {
        duet_protocol::thread::entry::put_body(&mut envelope, &sealed);
        let entry = Envelope::parse(&envelope).context("this copy of the thread is damaged")?;
        let (body, text) = body_of(tx, state, &entry)?;
        if body != BodyState::Locked {
            tx.execute(
                "UPDATE entries SET sealed = NULL, body = ?2, state = ?3 WHERE seq = ?1",
                params![int(seq), text, body.code()],
            )?;
        }
    }
    Ok(())
}

/// Erase a body everywhere on this machine: nonce, ciphertext and text, in
/// the log and in what was still to be sent.
fn erase(tx: &Transaction<'_>, state: &State, target: &EntryId) -> anyhow::Result<()> {
    let Some((seq, ..)) = state.entry(target) else {
        return Ok(());
    };
    tx.execute(
        "UPDATE entries SET sealed = NULL, body = NULL, state = ?2 WHERE seq = ?1",
        params![int(seq), BodyState::Erased.code()],
    )?;
    // Its text no longer waits here: that ended when the entry was logged,
    // even if it had been sealed a second time.
    set_unclean(tx)?;
    Ok(())
}

/// One of this machine's entries is in the log, so nothing of it waits, and
/// what else was sealed for its place, or after that, can never be valid.
fn mine_is_logged(tx: &Transaction<'_>, entry: &Envelope, seq: u64) -> anyhow::Result<()> {
    let (
        EntryId {
            member,
            producer,
            n,
        },
        hash,
    ) = (entry.header.id, entry.hash());
    if member != meta(tx)?.me {
        return Ok(());
    }
    let ours = tx
        .query_row(
            "SELECT id, item FROM outbox WHERE hash = ?1",
            [hash.0],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .optional()?;
    // The source of others for this place, and whether one of them waits.
    let others: Option<(String, bool)> = tx
        .query_row(
            "SELECT source, max(refused IS NULL) FROM outbox JOIN producers USING (source, producer)
             WHERE producer = ?1 AND n = ?2 AND hash <> ?3 GROUP BY source",
            params![producer.0, int(n), hash.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((source, is_waiting)) = others {
        if is_waiting {
            tx.execute(
                "UPDATE outbox SET refused = 'another entry has its place in the log',
                     envelope = NULL, record = NULL
                 WHERE producer = ?1 AND n >= ?2 AND hash <> ?3 AND refused IS NULL",
                params![producer.0, int(n), hash.0],
            )?;
        }
        if ours.is_none() {
            // Another copy of this machine writes as this producer.
            new_producer(tx, &source)?;
        }
    }
    let Some((id, item)) = ours else {
        return Ok(());
    };
    if let Some(item) = item {
        tx.execute(
            "UPDATE events SET seq = ?2 WHERE item = ?1",
            params![item, int(seq)],
        )?;
        tx.execute("DELETE FROM waiting WHERE id = ?1", [item])?;
    }
    // A refused follower naming another predecessor cannot occur in this
    // log. Keep every other hash, including legacy rows without headers.
    let mut followers = tx.prepare_cached(
        "SELECT id, envelope FROM outbox WHERE producer = ?1 AND n = ?2 + 1
         AND item IS NOT NULL AND refused IS NOT NULL AND envelope IS NOT NULL AND seq IS NULL",
    )?;
    let mut dead = Vec::new();
    for row in followers.query_map(params![producer.0, int(n)], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (id, head) = row?;
        if Envelope::parse(&head)?.header.prev != hash {
            dead.push(id);
        }
    }
    for id in dead {
        tx.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
    }
    // With every other copy of the same text, sealed again after a refusal.
    tx.execute(
        "DELETE FROM outbox WHERE id = ?1 OR item = ?2",
        params![id, item],
    )?;
    tx.execute("UPDATE thread SET logged = max(logged, ?1)", [id])?;
    Ok(())
}
