//! What only the owner's machine does: invite, change the key, remove, close.
//!
//! From the moment a removal or a key change is wanted until the log shows
//! it, this machine seals no body: until then only the old key may be used,
//! and whoever is being removed has that one. The hold is on disk, and a
//! refusal never ends it.

use std::collections::BTreeSet;

use anyhow::{Context, bail};
use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    body::MemberAddedBody,
    entry::{EntryId, Envelope},
    limits::INVITE_LIFE_SECS,
    public::Public,
    state::{Member, State},
};
use duet_relay::thread::sqlite::{int, uint};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Replica, meta,
    outbox::{CONTROL, Draft, is_behind_a_receipt, refused, seal_one},
    stored, thread_key,
};
use crate::thread::{crypto::Invite, link::Link, secret::Secret};

/// A removal or key change that is not in the log yet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Held {
    /// Everyone who has to be `removed` before it ends.
    pub(crate) remove: BTreeSet<MemberId>,
    /// Open invites to cancel. Whoever still joins with one is removed too.
    pub(crate) cancel: BTreeSet<MemberId>,
    /// Who was in the thread, by this machine's log, when the first removal
    /// of a member was queued. Whoever joins after that is removed too.
    there: Option<BTreeSet<MemberId>>,
    /// The number of the key that has to be followed by a later one.
    pub(crate) after_key: u32,
}

/// What the owner's machine still wants in the log, as a person thinks of it.
/// All of it is given up together: the entries follow one another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Unlogged {
    /// Members to remove, also those who only joined too late.
    pub(crate) remove: Vec<MemberId>,
    /// Invites to cancel.
    pub(crate) cancel: Vec<MemberId>,
    /// Only a new key, since someone joined.
    pub(crate) key: bool,
    /// New invites, with the name each is for.
    pub(crate) invite: Vec<(MemberId, String)>,
    /// The end of the thread.
    pub(crate) close: bool,
}

/// What [`Replica::give_up`] would drop now, if anything is held.
fn unlogged(tx: &Transaction<'_>, state: &State) -> anyhow::Result<Option<Unlogged>> {
    let Some(held) = held(tx)? else {
        return Ok(None);
    };
    let is_there = |id: &MemberId| {
        matches!(
            state.member(*id),
            Some(Member::Keyed { .. } | Member::Invited { .. })
        )
    };
    let mut waiting = Unlogged {
        remove: held.remove.iter().copied().filter(is_there).collect(),
        cancel: held.cancel.iter().copied().filter(is_there).collect(),
        ..Unlogged::default()
    };
    waiting.key = waiting.remove.is_empty() && waiting.cancel.is_empty();
    let mut rows = tx.prepare_cached(
        "SELECT envelope FROM outbox
         WHERE source = ?1 AND refused IS NULL AND seq IS NULL AND envelope IS NOT NULL
         ORDER BY id",
    )?;
    let mut rows = rows.query([CONTROL])?;
    while let Some(row) = rows.next()? {
        let entry = Envelope::parse(&row.get::<_, Vec<u8>>(0)?)?;
        match entry.header.public {
            Public::Closed => waiting.close = true,
            Public::MemberAdded { member, .. } => {
                let body = thread_key(tx, entry.header.key)?.and_then(|key| key.open_body(&entry));
                let name = body
                    .and_then(|body| serde_json::from_slice::<MemberAddedBody>(&body).ok())
                    .map_or_else(String::new, |body| body.name);
                waiting.invite.push((member, name));
            },
            // The hold names whom these are about.
            _ => {},
        }
    }
    Ok(Some(waiting))
}

pub(super) fn held(tx: &Transaction<'_>) -> anyhow::Result<Option<Held>> {
    let text: Option<String> = tx
        .query_row("SELECT held FROM hold", [], |row| row.get(0))
        .optional()?;
    Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
}

fn hold(tx: &Transaction<'_>, held: &Held) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO hold (one, held) VALUES (1, ?1)
         ON CONFLICT (one) DO UPDATE SET held = excluded.held",
        [serde_json::to_string(held)?],
    )?;
    Ok(())
}

/// End the hold if the log now shows what it waits for: everyone removed,
/// by whichever entry, and a later key. A closed thread takes no key change
/// alone, and no content that one could protect.
pub(super) fn settle_hold(tx: &Transaction<'_>, state: &State) -> anyhow::Result<()> {
    // A join can arrive after close was queued. Retire the close and
    // its dependent controls in the same transaction that learns the join,
    // before another handle can send them. A removal keeps its durable hold.
    // Wait for promised entries first, since close may already be logged.
    if !state.is_closed()
        && state.key_is_older_than_a_join()
        && !is_behind_a_receipt(tx, state)?
        && let Some(close) = pending_close(tx)?
    {
        refused(
            tx,
            &close,
            "a join displaced the queued close. A close already sent may still be logged. \
             Sync and check status before closing again",
        )?;
    }
    let Some(mut held) = held(tx)? else {
        return Ok(());
    };
    // Whoever joined since goes as well: with a leaked link, it can be the one
    // who is being removed. Whoever was there before stays.
    for (id, _) in state.keyed() {
        let was_there = |there: &BTreeSet<MemberId>| there.contains(&id);
        let is_late = held.cancel.remove(&id) || !held.there.as_ref().is_none_or(was_there);
        if is_late && held.remove.insert(id) {
            tx.execute("INSERT OR IGNORE INTO late (member) VALUES (?1)", [id.0])?;
        }
    }
    let gone = |id: &MemberId| matches!(state.member(*id), Some(Member::Removed));
    let newer = state
        .current_key()
        .is_some_and(|key| key.number > held.after_key);
    if (newer || state.is_closed()) && held.remove.iter().all(gone) && held.cancel.iter().all(gone)
    {
        tx.execute("DELETE FROM hold", [])?;
    } else {
        hold(tx, &held)?;
    }
    Ok(())
}

/// The first live control entry matching this kind, in producer order.
fn pending_control(
    tx: &Transaction<'_>,
    matches: impl Fn(&Public) -> bool,
) -> anyhow::Result<Option<Hash>> {
    let mut rows = tx.prepare_cached(
        "SELECT envelope FROM outbox
         WHERE source = ?1 AND refused IS NULL AND envelope IS NOT NULL ORDER BY id",
    )?;
    let mut rows = rows.query([CONTROL])?;
    while let Some(row) = rows.next()? {
        let entry = Envelope::parse(&row.get::<_, Vec<u8>>(0)?)?;
        if matches(&entry.header.public) {
            return Ok(Some(entry.hash()));
        }
    }
    Ok(None)
}

fn is_on_its_way(tx: &Transaction<'_>) -> anyhow::Result<bool> {
    Ok(pending_control(tx, |public| {
        matches!(public, Public::KeyChanged(_) | Public::MemberRemoved { .. })
    })?
    .is_some())
}

pub(super) fn pending_close(tx: &Transaction<'_>) -> anyhow::Result<Option<Hash>> {
    pending_control(tx, |public| matches!(public, Public::Closed))
}

fn pending_text(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("SELECT id FROM waiting ORDER BY id")?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn control(public: Public) -> Draft<'static> {
    Draft {
        source: CONTROL,
        item: None,
        turn: 0,
        public,
        body: None,
        record: None,
    }
}

/// Seal the entry that the hold waits for, against the log as it is now and
/// with a new key each time.
fn seal_change(tx: &Transaction<'_>, state: &State, held: &mut Held) -> anyhow::Result<()> {
    let invited: Vec<MemberId> = state.invited().collect();
    let is_keyed = |id: &MemberId| matches!(state.member(*id), Some(Member::Keyed { .. }));
    let removed: Vec<MemberId> = held.remove.iter().copied().filter(is_keyed).collect();
    let cancelled: Vec<MemberId> = if removed.is_empty() {
        let wanted = |id: &MemberId| held.cancel.contains(id) || held.remove.contains(id);
        invited.into_iter().filter(wanted).collect()
    } else {
        // Each open invite could open the old key.
        held.cancel.extend(&invited);
        hold(tx, held)?;
        invited
    };
    let number = state.current_key().context("the thread has no key")?.number;
    let key = thread_key(tx, number)?
        .context("this machine does not have the thread's current key, so it cannot change it")?;
    let staying = state.keyed().filter(|(id, _)| !removed.contains(id));
    let change = key.change(state.thread(), staying)?;
    let public = if removed.is_empty() && cancelled.is_empty() {
        Public::KeyChanged(change)
    } else {
        Public::MemberRemoved {
            cancelled,
            removed,
            change,
        }
    };
    seal_one(tx, state, control(public))?;
    Ok(())
}

/// For what the owner can still do when nobody else can do anything: a
/// removal is valid in a closed thread.
fn must_be_owner(tx: &Transaction<'_>, now: u64) -> anyhow::Result<()> {
    let meta = meta(tx)?;
    if let Some(why) = meta.blocked(now) {
        bail!(why);
    }
    if meta.me != MemberId::OWNER {
        bail!("only the thread's owner can do that");
    }
    Ok(())
}

fn must_be_open(tx: &Transaction<'_>, state: &State, now: u64) -> anyhow::Result<()> {
    must_be_owner(tx, now)?;
    if state.is_closed() {
        bail!("the thread is closed");
    }
    Ok(())
}

impl Replica {
    /// Do what the owner's machine does by itself at each sync: seal a wanted
    /// removal or key change again after a refusal, cancel invites that ran
    /// out, and change the key after someone joined.
    ///
    /// Returns whether it sealed anything.
    pub(crate) fn owner_duties(&mut self, now: u64) -> anyhow::Result<bool> {
        self.write(|tx, state| {
            if must_be_owner(tx, now).is_err() || is_behind_a_receipt(tx, state)? {
                return Ok(false);
            }
            settle_hold(tx, state)?;
            let mut wanted = match held(tx)? {
                Some(held) => held,
                None if state.is_closed() => return Ok(false),
                None => {
                    let expired = expired_invites(tx, state, now)?;
                    if expired.is_empty() && !state.key_is_older_than_a_join() {
                        return Ok(false);
                    }
                    let wanted = Held {
                        cancel: expired,
                        after_key: state.current_key().map_or(0, |key| key.number),
                        ..Held::default()
                    };
                    hold(tx, &wanted)?;
                    wanted
                },
            };
            if is_on_its_way(tx)? {
                return Ok(false);
            }
            seal_change(tx, state, &mut wanted)?;
            Ok(true)
        })
    }

    /// What the owner's machine is holding back content for.
    pub(crate) fn held(&mut self) -> anyhow::Result<Option<Held>> {
        self.write(|tx, _| held(tx))
    }

    /// Whoever joined after a removal was queued and is out with it, as far as
    /// the owner was not told yet.
    pub(crate) fn dropped(&mut self) -> anyhow::Result<Vec<MemberId>> {
        self.write(|tx, _| {
            let mut rows =
                tx.prepare_cached("SELECT member FROM late WHERE dropped = 1 ORDER BY member")?;
            let rows = rows.query_map([], |row| row.get(0).map(MemberId))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Members whose fingerprint the owner was not shown yet.
    pub(crate) fn new_members(&mut self) -> anyhow::Result<Vec<MemberId>> {
        self.write(|tx, state| {
            let mut rows = tx.prepare_cached("SELECT member FROM greeted")?;
            let rows = rows.query_map([], |row| row.get(0).map(MemberId))?;
            let greeted = rows.collect::<rusqlite::Result<BTreeSet<_>>>()?;
            let joined = state.keyed().map(|(id, _)| id);
            Ok(joined
                .filter(|id| *id != MemberId::OWNER && !greeted.contains(id))
                .collect())
        })
    }

    /// The owner was shown who `member` is.
    pub(crate) fn greeted(&mut self, member: MemberId) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute(
                "INSERT OR IGNORE INTO greeted (member) VALUES (?1)",
                [member.0],
            )?;
            Ok(())
        })
    }

    /// Removals in the log that the owner was not shown yet, by their `seq`.
    pub(crate) fn new_removals(&mut self) -> anyhow::Result<Vec<u64>> {
        self.write(|tx, _| {
            let mut rows = tx.prepare_cached("SELECT seq FROM removals ORDER BY seq")?;
            let rows = rows.query_map([], |row| row.get(0).map(uint))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The owner was shown the removal at `seq`, with its log hash.
    pub(crate) fn removal_shown(&mut self, seq: u64) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("DELETE FROM removals WHERE seq = ?1", [int(seq)])?;
            Ok(())
        })
    }

    /// The owner was told that this member is out too.
    pub(crate) fn dropped_told(&mut self, member: MemberId) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("DELETE FROM late WHERE member = ?1", [member.0])?;
            Ok(())
        })
    }

    /// Remove `member`, or cancel their invite if they have not joined. From
    /// here on this machine seals no body until the log shows it.
    pub(crate) fn remove(&mut self, member: MemberId, now: u64) -> anyhow::Result<()> {
        self.write(|tx, state| {
            must_be_owner(tx, now)?;
            if member == MemberId::OWNER {
                bail!("the owner cannot be removed. Close the thread to end it");
            }
            let after_key = state.current_key().map_or(0, |key| key.number);
            let mut wanted = held(tx)?.unwrap_or(Held {
                after_key,
                ..Held::default()
            });
            match state.member(member) {
                Some(Member::Keyed { .. }) => {
                    let there = || state.keyed().map(|(id, _)| id).collect();
                    wanted.there.get_or_insert_with(there);
                    // Who is named here is no surprise to anyone.
                    tx.execute("DELETE FROM late WHERE member = ?1", [member.0])?;
                    wanted.remove.insert(member)
                },
                Some(Member::Invited { .. }) => wanted.cancel.insert(member),
                Some(Member::Removed) => bail!("{member} was removed already"),
                None => bail!("there is no {member} in this thread"),
            };
            // A change that is on its way may not cover this one, so one more
            // follows it, or replaces it if it is refused.
            wanted.after_key = wanted.after_key.max(after_key);
            hold(tx, &wanted)?;
            if !is_behind_a_receipt(tx, state)? && !is_on_its_way(tx)? {
                seal_change(tx, state, &mut wanted)?;
            }
            Ok(())
        })
    }

    /// What waits together with a held removal or key change, for the person
    /// who may give it up.
    pub(crate) fn unlogged(&mut self) -> anyhow::Result<Option<Unlogged>> {
        self.write(|tx, state| unlogged(tx, state))
    }

    /// Give up what is held, and with it every other control entry that is
    /// not in the log, if that still is what the person was `asked` about.
    ///
    /// An entry that was sent can still take effect, even one that the server
    /// says it refused, until the next control entry of this machine is in
    /// the log and has its place.
    pub(crate) fn give_up(&mut self, asked: &Unlogged) -> anyhow::Result<()> {
        self.write(|tx, state| {
            if unlogged(tx, state)?.as_ref() != Some(asked) {
                bail!("what waits has changed in the meantime, so nothing was given up: try again");
            }
            tx.execute("DELETE FROM hold", [])?;
            tx.execute(
                "UPDATE outbox SET refused = 'given up', envelope = NULL, record = NULL
                 WHERE source = ?1 AND refused IS NULL AND seq IS NULL",
                [CONTROL],
            )?;
            Ok(())
        })
    }

    /// Queue an invite for `name`. The link in it is not kept: once it is
    /// shown, this machine cannot show it again.
    pub(crate) fn invite_member(
        &mut self,
        name: &str,
        now: u64,
    ) -> anyhow::Result<(MemberId, Link, Hash)> {
        let thread: ThreadId = self.thread();
        self.write(|tx, state| {
            must_be_open(tx, state, now)?;
            if held(tx)?.is_some() || state.key_is_older_than_a_join() {
                bail!(
                    "a removal or a new key is not in the log yet, so nobody can be invited: \
                     try again in a moment"
                );
            }
            if is_behind_a_receipt(tx, state)? {
                bail!("this machine is still catching up with the thread: try again in a moment");
            }
            let meta = meta(tx)?;
            let member = state
                .next_member()
                .context("this thread has had as many members as it can")?;
            let number = state.current_key().context("the thread has no key")?.number;
            let key = thread_key(tx, number)?.context("this machine lacks the current key")?;
            let invite = Invite::new(thread, Secret::random()?);
            let expiry = now.saturating_add(INVITE_LIFE_SECS).min(meta.ends_at());
            let body = serde_json::to_vec(&MemberAddedBody { name: name.into() })?;
            let entry = seal_one(
                tx,
                state,
                Draft {
                    body: Some(&body),
                    record: Some(invite.record(member, expiry, &key)?.encode()),
                    ..control(Public::MemberAdded {
                        member,
                        invite: invite.public_key()?,
                    })
                },
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO invites (member, expiry) VALUES (?1, ?2)",
                params![member.0, int(expiry)],
            )?;
            let link = Link {
                server: meta.server,
                thread,
                root: meta.root,
                secret: invite.secret().clone(),
            };
            Ok((member, link, entry))
        })
    }

    /// Keep the ids in order. Another writer can replace a logged note
    /// with a new one while the person is deciding.
    pub(crate) fn pending_text(&self) -> anyhow::Result<Vec<i64>> {
        Ok(pending_text(&self.conn)?)
    }

    #[cfg(test)]
    pub(crate) fn close(&mut self, now: u64) -> anyhow::Result<Hash> {
        self.close_confirmed(now, &[])
    }

    pub(crate) fn queued_close(&mut self) -> anyhow::Result<Option<Hash>> {
        self.write(|tx, _| pending_close(tx))
    }

    /// Queue `closed`. The key is changed first if someone joined since the
    /// last change, because afterwards it can never be.
    pub(crate) fn close_confirmed(&mut self, now: u64, confirmed: &[i64]) -> anyhow::Result<Hash> {
        self.write(|tx, state| {
            must_be_open(tx, state, now)?;
            if held(tx)?.is_some() || state.key_is_older_than_a_join() {
                bail!("a removal or a new key has to be in the log before the thread is closed");
            }
            if is_behind_a_receipt(tx, state)? {
                bail!("this machine is still catching up with the thread");
            }
            // A confirmed note may have reached the log during catch-up.
            // Every remaining id must be in the original ordered snapshot.
            if pending_text(tx)?
                .iter()
                .any(|id| confirmed.binary_search(id).is_err())
            {
                bail!("the local entries changed. Check status and confirm close again");
            }
            if let Some(queued) = pending_close(tx)? {
                return Ok(queued);
            }
            seal_one(tx, state, control(Public::Closed))
        })
    }

    /// Queue the redaction of the entry that this machine has at `seq`. It is
    /// named by what its author signed, never by the server's number.
    pub(crate) fn redact(&mut self, seq: u64, now: u64) -> anyhow::Result<Hash> {
        self.write(|tx, state| {
            let meta = meta(tx)?;
            if let Some(why) = meta.blocked(now) {
                bail!(why);
            }
            let entry = stored(tx, seq)?.with_context(|| format!("there is no entry {seq}"))?;
            let target: EntryId = entry.header.id;
            if target.member != meta.me && meta.me != MemberId::OWNER {
                bail!(
                    "that entry is {}'s: only they or the owner can redact it",
                    target.member
                );
            }
            if !entry.has_body() {
                bail!("entry {seq} has no text to erase");
            }
            if state
                .entry(&target)
                .is_some_and(|(_, redacted, _)| redacted)
            {
                bail!("entry {seq} was redacted already");
            }
            if is_behind_a_receipt(tx, state)? {
                bail!("this machine is still catching up with the thread: try again in a moment");
            }
            seal_one(
                tx,
                state,
                Draft {
                    // A producer for each, so that no refusal of another
                    // entry can take this one with it.
                    source: &format!("duet:redact:{seq}"),
                    ..control(Public::Redacted {
                        target,
                        body_hash: entry.body_hash,
                    })
                },
            )
        })
    }
}

/// Open invites that ran out by this machine's clock.
fn expired_invites(
    tx: &Transaction<'_>,
    state: &State,
    now: u64,
) -> anyhow::Result<BTreeSet<MemberId>> {
    let mut expired = BTreeSet::new();
    for id in state.invited() {
        let expiry: Option<i64> = tx
            .query_row(
                "SELECT expiry FROM invites WHERE member = ?1",
                [id.0],
                |r| r.get(0),
            )
            .optional()?;
        if expiry.is_some_and(|expiry| uint(expiry) <= now) {
            expired.insert(id);
        }
    }
    Ok(expired)
}
