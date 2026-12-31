//! What this machine still has to say: text that waits to be sealed, and
//! sealed entries that wait to be in the log.
//!
//! The log cannot show whether a client keeps the duties here, so a mistake
//! would be silent (`docs/threads-format.md`, "Writing entries").

use anyhow::{Context, bail};
use duet_protocol::thread::{
    Hash, MemberId, ProducerId,
    entry::{EntryId, Envelope, Header},
    limits::{BATCH_BYTES, BATCH_ENTRIES, MAX_CONTENT},
    public::Public,
    state::{Member, State},
    wire::{Blob, Outcome, ProblemCode, Receipt},
};
use duet_relay::thread::sqlite::{int, uint};
use rusqlite::{OptionalExtension, Transaction, params};

use super::{Halt, Replica, meta, my_keys, owner, set_halt, stored, thread_key};
use crate::thread::{crypto::sign, secret::random_id, secrets::CleanBody};

/// Where this machine's control entries come from. They have a producer of
/// their own, so that a refused one holds back no content.
pub(super) const CONTROL: &str = "duet:control";

/// What may wait here at once, sealed or not.
const MAX_WAITING: u64 = 5_000;
const MAX_WAITING_BYTES: u64 = 16 << 20;

/// Keep every seal of a waiting text. At this limit stop sealing it,
/// since even the oldest refusal can still be the entry in the log.
const MAX_REFUSED: usize = 8;

/// Something to record.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    /// The harness session or script it is from.
    pub(crate) source: String,
    /// Its number there, counting from 1, or the next one.
    pub(crate) n: Option<u64>,
    /// The turn its author held, or 0.
    pub(crate) turn: u64,
    pub(crate) body: CleanBody,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    New {
        n: u64,
    },
    /// It was recorded before, and nothing changed.
    Duplicate {
        n: u64,
    },
}

/// How far an event has come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    /// Not in the log yet, with what the server said if it refused it.
    Waiting(Option<String>),
    Logged(u64),
    Dropped,
}

/// A signed entry to send, with the invite record that goes with it.
#[derive(Clone, Debug)]
pub(crate) struct Outgoing {
    pub(crate) entry: Blob,
    pub(crate) record: Option<Blob>,
}

/// One entry to seal.
pub(super) struct Draft<'a> {
    pub(super) source: &'a str,
    /// The waiting text it holds, if it is content.
    pub(super) item: Option<i64>,
    pub(super) turn: u64,
    pub(super) public: Public,
    pub(super) body: Option<&'a [u8]>,
    pub(super) record: Option<Vec<u8>>,
}

impl Replica {
    /// Keep `event` until it is in the log. It is not sealed yet.
    pub(crate) fn record(&mut self, event: &Event, now: u64) -> anyhow::Result<Recorded> {
        let body = event.body.as_str();
        if body.len() > MAX_CONTENT {
            bail!("that is too long for one entry ({MAX_CONTENT} bytes)");
        }
        self.write(|tx, state| {
            may_record(tx, state, now)?;
            let last: i64 = tx.query_row(
                "SELECT coalesce(max(n), 0) FROM events WHERE source = ?1",
                [&event.source],
                |row| row.get(0),
            )?;
            let next = uint(last) + 1;
            let n = event.n.unwrap_or(next);
            if n == 0 {
                bail!("numbers count from 1");
            }
            if n < next {
                return Ok(Recorded::Duplicate { n });
            }
            if owner::pending_close(tx)?.is_some() {
                bail!("the owner is closing the thread, so nothing more is recorded");
            }
            if n > next {
                bail!("{n} leaves a gap: the next number is {next}");
            }
            let (count, bytes): (i64, i64) = tx.query_row(
                "SELECT count(*), coalesce(sum(length(CAST(body AS BLOB))), 0) FROM waiting",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if uint(count) >= MAX_WAITING || uint(bytes) + body.len() as u64 > MAX_WAITING_BYTES {
                bail!("too much waits to be sent already, so nothing more is recorded");
            }
            tx.execute(
                "INSERT INTO waiting (source, turn, body) VALUES (?1, ?2, ?3)",
                params![event.source, int(event.turn), body],
            )?;
            tx.execute(
                "INSERT INTO events (source, n, item) VALUES (?1, ?2, ?3)",
                params![event.source, int(n), tx.last_insert_rowid()],
            )?;
            Ok(Recorded::New { n })
        })
    }

    /// How far an event has come.
    pub(crate) fn report(&self, source: &str, n: u64) -> anyhow::Result<Option<Report>> {
        let row = self
            .conn
            .query_row(
                &format!(
                    "{STOPPED}
                 SELECT events.seq, waiting.why, waiting.id IS NULL, stopped.item
                 FROM events LEFT JOIN waiting ON waiting.id = events.item
                 LEFT JOIN stopped ON stopped.source = events.source AND stopped.item <= events.item
                 WHERE events.source = ?2 AND events.n = ?3"
                ),
                params![int(MAX_REFUSED as u64), source, int(n)],
                |row| {
                    Ok(match row.get::<_, Option<i64>>(0)? {
                        Some(seq) => Report::Logged(uint(seq)),
                        None if row.get(2)? => Report::Dropped,
                        None if self.state.is_closed() => Report::Waiting(Some(
                            "the thread closed before this entry was logged".into(),
                        )),
                        None => Report::Waiting(match row.get::<_, Option<i64>>(3)? {
                            Some(item) => Some(self.stopped_reason(item)),
                            None => row.get(1)?,
                        }),
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    fn stopped_reason(&self, item: i64) -> String {
        format!(
            "Retries stopped after eight refused seals of local entry {item}. Later entries from \
             this source wait too. Sync to check the log or have a person run \
             `duet thread drop {} {item}` to discard it and its sealed followers.",
            self.thread()
        )
    }

    /// Only Full leaves a live seal with a refusal reason. A receipt
    /// means we are now waiting for the log instead.
    pub(crate) fn waiting_for_space(&self) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM outbox JOIN waiting ON waiting.id = outbox.item
             WHERE refused IS NULL AND seq IS NULL AND waiting.why IS NOT NULL)",
            [],
            |row| row.get(0),
        )
    }

    pub(crate) fn stopped_notices(&self) -> anyhow::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(&format!("{STOPPED} SELECT item FROM stopped ORDER BY item"))?;
        let notices = stmt.query_map([int(MAX_REFUSED as u64)], |row| {
            Ok(self.stopped_reason(row.get(0)?))
        })?;
        Ok(notices.collect::<rusqlite::Result<_>>()?)
    }

    /// The local ids to name in a person's confirmation. A signed follower
    /// cannot move up a slot: its old seal might still appear after it.
    pub(crate) fn entries_to_drop(&mut self, item: i64) -> anyhow::Result<Vec<i64>> {
        self.write(|tx, _| entries_to_drop(tx, item))
    }

    pub(crate) fn drop_stopped(&mut self, confirmed: &[i64]) -> anyhow::Result<()> {
        let first = *confirmed.first().context("no stopped entry selected")?;
        self.write(|tx, _| {
            if entries_to_drop(tx, first)? != confirmed {
                bail!("the waiting entries changed. Check status again");
            }
            for &item in confirmed {
                // No text ever sealed for these slots will be retried. Keep
                // the event numbers so replaying the input is a duplicate.
                tx.execute("DELETE FROM outbox WHERE item = ?1", [item])?;
                tx.execute("DELETE FROM waiting WHERE id = ?1", [item])?;
            }
            super::set_unclean(tx)?;
            Ok(())
        })?;
        self.clean()
    }

    /// Entries that are not in the log yet: how many wait to be sealed or
    /// sent.
    pub(crate) fn unsent(&self) -> anyhow::Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT (SELECT count(*) FROM waiting)
                  + (SELECT count(*) FROM outbox WHERE item IS NULL AND refused IS NULL)",
            [],
            |row| row.get(0),
        )?;
        Ok(uint(count))
    }

    /// Seal what waits, as far as the duties of a writer allow. Returns how
    /// many entries that was.
    pub(crate) fn seal(&mut self, clock: &dyn Fn() -> u64) -> anyhow::Result<usize> {
        self.write(|tx, state| {
            let mut sealed = 0;
            while seal_next(tx, state, clock())? {
                sealed += 1;
            }
            Ok(sealed)
        })
    }

    /// What to send next, in order: one batch at most, or nothing once the
    /// thread is over for this machine.
    pub(crate) fn outgoing(&mut self, now: u64) -> anyhow::Result<Vec<Outgoing>> {
        self.outgoing_for(now, 0, true)
    }

    /// A missing page may include a join. Select the batch and check the
    /// applied prefix together so close and its successors wait for it.
    pub(crate) fn outgoing_for(
        &mut self,
        now: u64,
        target: u64,
        content: bool,
    ) -> anyhow::Result<Vec<Outgoing>> {
        self.write(|tx, state| {
            if meta(tx)?.blocked(now).is_some() {
                return Ok(Vec::new());
            }
            let defer_close = state.seq() < target
                || state.key_is_older_than_a_join()
                || is_behind_a_receipt(tx, state)?;
            // Full can leave a live seal under the key being retired.
            // Only controls may go out until the hold ends.
            let content = content
                && !state.is_closed()
                && owner::held(tx)?.is_none()
                && owner::pending_close(tx)?.is_none();
            batch(tx, defer_close, content)
        })
    }

    /// Note what the server said about entries. It is only its word: an
    /// entry is done when the log shows it.
    pub(crate) fn receipts(&mut self, receipts: &[Receipt]) -> anyhow::Result<()> {
        self.write(|tx, state| {
            for receipt in receipts {
                match &receipt.outcome {
                    Outcome::Stored { seq } | Outcome::Duplicate { seq } => {
                        promised(tx, state, &receipt.entry, *seq)?;
                    },
                    Outcome::Refused { problem } => match problem.code {
                        // The same bytes can be sent again later.
                        ProblemCode::TooFast | ProblemCode::Server => {},
                        // This machine's first entry holds the keys that it
                        // made, and without it the copy is nothing. It stays,
                        // to be sent again as it is.
                        _ if is_not_in_yet(state, meta(tx)?.me) => {},
                        ProblemCode::Full
                            if keep_for_space(tx, &receipt.entry, &problem.message)? => {},
                        // The relay can reject a shorter follower as invalid
                        // because its predecessor did not fit.
                        ProblemCode::Invalid if follows_full(tx, &receipt.entry)? => {},
                        _ => refused(tx, &receipt.entry, &problem.message)?,
                    },
                }
            }
            retire_stale_retries(tx, state)
        })
    }

    /// Whether a receipt named an entry that the log does not show yet.
    pub(crate) fn is_behind(&mut self) -> anyhow::Result<bool> {
        self.write(|tx, state| is_behind_a_receipt(tx, state))
    }

    /// Whether what waits here cannot be sealed for now, for a reason that
    /// this connection alone does not end: a full batch, exhausted retries
    /// or a missing thread key.
    pub(crate) fn is_stuck(&mut self) -> anyhow::Result<bool> {
        self.write(|tx, state| {
            let on_its_way: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM outbox WHERE refused IS NULL
                    AND (item IS NULL OR NOT ?1))",
                [state.is_closed()],
                |row| row.get(0),
            )?;
            let has_key = match state.current_key() {
                Some(key) => thread_key(tx, key.number)?.is_some(),
                None => false,
            };
            let (count, bytes) = beyond(tx, None)?;
            let is_full = count >= BATCH_ENTRIES as u64
                || bytes + duet_protocol::thread::limits::MAX_ENVELOPE as u64 > BATCH_BYTES as u64;
            Ok(!on_its_way
                && (state.is_closed() || !has_key || is_full || next_text(tx)?.is_none()))
        })
    }

    /// Whether this entry is sealed here and not in the log yet.
    pub(crate) fn is_waiting(&self, entry: &Hash) -> anyhow::Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM outbox WHERE hash = ?1 AND refused IS NULL)",
            [entry.0],
            |row| row.get(0),
        )?)
    }

    /// Whether this entry was refused, and why, or is no longer here.
    pub(crate) fn refusal(&self, entry: &Hash) -> anyhow::Result<Option<String>> {
        let row: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT refused FROM outbox WHERE hash = ?1",
                [entry.0],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.flatten())
    }
}

fn entries_to_drop(tx: &Transaction<'_>, item: i64) -> anyhow::Result<Vec<i64>> {
    let source: String = tx
        .query_row(
            "SELECT source FROM outbox JOIN producers USING (source, producer)
             WHERE item = ?1 AND refused IS NOT NULL
             GROUP BY source HAVING count(*) >= ?2",
            params![item, int(MAX_REFUSED as u64)],
            |row| row.get(0),
        )
        .optional()?
        .context("that local entry is not stopped. Check status again")?;
    let mut rows = tx.prepare(
        "SELECT item, max(seq IS NOT NULL OR refused IS NULL) FROM outbox
         WHERE source = ?1 AND item >= ?2 GROUP BY item ORDER BY item",
    )?;
    let mut items = Vec::new();
    let mut rows = rows.query(params![source, item])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, bool>(1)? {
            bail!("an entry is on its way. Sync before dropping it");
        }
        items.push(row.get(0)?);
    }
    Ok(items)
}

fn batch(tx: &Transaction<'_>, defer_close: bool, content: bool) -> anyhow::Result<Vec<Outgoing>> {
    let mut rows = tx.prepare_cached(
        "SELECT envelope, record FROM outbox
             WHERE refused IS NULL AND seq IS NULL AND envelope IS NOT NULL
               AND (?2 OR item IS NULL)
             ORDER BY id LIMIT ?1",
    )?;
    let rows = rows.query_map(params![int(BATCH_ENTRIES as u64), content], |row| {
        Ok(Outgoing {
            entry: Blob(row.get(0)?),
            record: row.get::<_, Option<Vec<u8>>>(1)?.map(Blob),
        })
    })?;
    let mut batch = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let entry = row?;
        if defer_close
            && matches!(
                Envelope::parse(&entry.entry.0)?.header.public,
                Public::Closed
            )
        {
            break;
        }
        bytes += entry.entry.0.len();
        // An invite goes alone, with its record.
        let alone = entry.record.is_some();
        if !batch.is_empty() && (alone || bytes > BATCH_BYTES) {
            break;
        }
        batch.push(entry);
        if alone {
            break;
        }
    }
    Ok(batch)
}

/// Whether the log here does not show this machine's keys yet.
fn is_not_in_yet(state: &State, me: MemberId) -> bool {
    matches!(state.member(me), None | Some(Member::Invited { .. }))
}

/// Whether anything new can be recorded, or why not.
fn may_record(tx: &Transaction<'_>, state: &State, now: u64) -> anyhow::Result<()> {
    let meta = meta(tx)?;
    if let Some(why) = meta.blocked(now) {
        bail!(why);
    }
    if state.is_closed() {
        bail!("the owner closed the thread, so nothing more is recorded");
    }
    if let Some(trouble) = meta.trouble {
        bail!(trouble);
    }
    Ok(())
}

/// Duty 3, first half: once a receipt named a `seq`, nothing more is sealed
/// until the log is here up to it.
pub(super) fn is_behind_a_receipt(tx: &Transaction<'_>, state: &State) -> anyhow::Result<bool> {
    let newest: i64 = tx.query_row("SELECT receipt FROM thread", [], |row| row.get(0))?;
    Ok(uint(newest) > state.seq())
}

/// Seal the next waiting text, if there is one and it may be sealed now.
fn seal_next(tx: &Transaction<'_>, state: &State, now: u64) -> anyhow::Result<bool> {
    let me = meta(tx)?.me;
    if may_record(tx, state, now).is_err()
        || is_behind_a_receipt(tx, state)?
        || owner::held(tx)?.is_some()
        || owner::pending_close(tx)?.is_some()
        // Another process may have given up the removal since owner duties
        // ran. That does not settle a join in the applied log.
        || (me == MemberId::OWNER && state.key_is_older_than_a_join())
        || state.signing_key(me).is_none()
    {
        return Ok(false);
    }
    let Some(key) = state.current_key() else {
        return Ok(false);
    };
    if thread_key(tx, key.number)?.is_none() {
        // The invite had an older key: wait for the owner's machine.
        return Ok(false);
    }
    let Some(item) = next_text(tx)? else {
        return Ok(false);
    };
    let (source, turn, body): (String, i64, String) = tx.query_row(
        "SELECT source, turn, body FROM waiting WHERE id = ?1",
        [item],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if !fits_the_batch(tx, item, body.len())? {
        return Ok(false);
    }
    let draft = Draft {
        source: &source,
        item: Some(item),
        turn: uint(turn),
        public: Public::Content,
        body: Some(body.as_bytes()),
        record: None,
    };
    // A reason on a live seal belongs only to that seal.
    tx.execute("UPDATE waiting SET why = NULL WHERE id = ?1", [item])?;
    seal_one(tx, state, draft)?;
    Ok(true)
}

/// First stopped text per source. A producer is abandoned only once
/// the log rules out the competing seals and their entire suffix.
const STOPPED: &str = "
    WITH stopped AS (
        SELECT source, min(item) AS item FROM (
            SELECT source, item FROM outbox JOIN producers USING (source, producer)
            WHERE item IS NOT NULL AND refused IS NOT NULL
            GROUP BY source, item HAVING count(*) >= ?1
        ) GROUP BY source
    )";

/// A stopped text also blocks its successors, which cannot take its
/// producer number. Earlier texts and other sources can still make progress.
fn next_text(tx: &Transaction<'_>) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        &format!(
            "{STOPPED}
         SELECT id FROM waiting
         WHERE id NOT IN (SELECT item FROM outbox WHERE item IS NOT NULL AND refused IS NULL)
           AND NOT EXISTS (SELECT 1 FROM stopped
                           WHERE source = waiting.source AND item <= waiting.id)
         ORDER BY id LIMIT 1"
        ),
        [int(MAX_REFUSED as u64)],
        |row| row.get(0),
    )
    .optional()
}

/// Duty 3, second half: charge each text once, including stopped texts.
/// Refusing a batch must not buy a server another one under the same key.
fn fits_the_batch(tx: &Transaction<'_>, item: i64, body: usize) -> anyhow::Result<bool> {
    let (count, bytes) = beyond(tx, Some(item))?;
    let size = body + duet_protocol::thread::limits::MAX_ENVELOPE - MAX_CONTENT;
    Ok(count < BATCH_ENTRIES as u64 && bytes + size as u64 <= BATCH_BYTES as u64)
}

/// How many texts, and bytes, were sealed beyond this machine's newest entry
/// in the log, besides `item`.
fn beyond(tx: &Transaction<'_>, item: Option<i64>) -> anyhow::Result<(u64, u64)> {
    let (count, bytes): (i64, i64) = tx.query_row(
        "SELECT count(*), coalesce(sum(size), 0) FROM (
             SELECT max(bytes) AS size FROM outbox
             WHERE item IS NOT NULL AND item IS NOT ?1
               AND id > (SELECT logged FROM thread)
             GROUP BY item)",
        [item],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((uint(count), uint(bytes)))
}

/// Seal, sign and queue one entry. What its header says the author had seen
/// is read in the transaction that queues it.
pub(super) fn seal_one(
    tx: &Transaction<'_>,
    state: &State,
    draft: Draft<'_>,
) -> anyhow::Result<Hash> {
    let me = meta(tx)?.me;
    let number = state.current_key().context("the thread has no key")?.number;
    let (producer, n, prev) = next_place(tx, state, draft.source)?;
    let header = Header {
        thread: state.thread(),
        id: EntryId {
            member: me,
            producer,
            n,
        },
        prev,
        seen_seq: state.seq(),
        seen_log: state.head(),
        key: number,
        turn: draft.turn,
        public: draft.public,
    };
    let sealed = match draft.body {
        Some(body) => thread_key(tx, number)?
            .context("this machine does not have the thread's current key yet")?
            .seal_body(&header, body)?,
        None => Vec::new(),
    };
    let unsigned = header.with_body(sealed);
    let signature = sign(&my_keys(tx)?.signing, &unsigned.signed_bytes())?;
    let envelope = unsigned.sign(signature);
    let hash = Envelope::parse(&envelope)?.hash();
    if let Some(item) = draft.item {
        // Keep the old producer's impossible seals charged to the batch
        // until this text takes their place. Preserve receipt evidence.
        tx.execute(
            "DELETE FROM outbox WHERE item = ?1 AND producer <> ?2 AND seq IS NULL",
            params![item, producer.0],
        )?;
    }
    tx.execute(
        "INSERT INTO outbox (item, source, producer, n, hash, envelope, record, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            draft.item,
            draft.source,
            producer.0,
            int(n),
            hash.0,
            envelope,
            draft.record,
            int(envelope.len() as u64)
        ],
    )?;
    Ok(hash)
}

/// The producer of `source` and the place of its next entry: after the last
/// one that still waits, or else after the last one in the log.
fn next_place(
    tx: &Transaction<'_>,
    state: &State,
    source: &str,
) -> anyhow::Result<(ProducerId, u64, Hash)> {
    let me = meta(tx)?.me;
    let producer = producer_of(tx, source)?;
    let (logged, last) = state.last_of(me, producer);
    let waiting: Option<(i64, [u8; 32])> = tx
        .query_row(
            "SELECT n, hash FROM outbox WHERE source = ?1 AND refused IS NULL
             ORDER BY id DESC LIMIT 1",
            [source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (n, prev) = match waiting {
        Some((n, hash)) if uint(n) > logged => (uint(n), Hash(hash)),
        _ => (logged, last),
    };
    Ok((producer, n + 1, prev))
}

pub(super) fn producer_of(tx: &Transaction<'_>, source: &str) -> anyhow::Result<ProducerId> {
    let known: Option<[u8; 16]> = tx
        .query_row(
            "SELECT producer FROM producers WHERE source = ?1",
            [source],
            |row| row.get(0),
        )
        .optional()?;
    match known {
        Some(id) => Ok(ProducerId(id)),
        None => new_producer(tx, source),
    }
}

/// Leave a producer. Only once the log has another entry in the place of one
/// of ours: until then what was sealed for that place can still be logged,
/// and only an entry in the same place shuts it out.
pub(super) fn new_producer(tx: &Transaction<'_>, source: &str) -> anyhow::Result<ProducerId> {
    let id = random_id()?;
    tx.execute(
        "INSERT INTO producers (source, producer) VALUES (?1, ?2)
         ON CONFLICT (source) DO UPDATE SET producer = excluded.producer",
        params![source, id],
    )?;
    Ok(ProducerId(id))
}

/// A receipt named a place for one of our entries.
fn promised(tx: &Transaction<'_>, state: &State, entry: &Hash, seq: u64) -> anyhow::Result<()> {
    if seq <= state.seq() {
        // The log is here already, so it can be checked at once.
        let there = stored(tx, seq)?.map(|there| there.hash());
        if there != Some(*entry) {
            set_halt(tx, &Halt::TwoHistories { seq })?;
        }
        return Ok(());
    }
    let ours = tx.execute(
        "UPDATE outbox SET seq = ?2 WHERE hash = ?1",
        params![entry.0, int(seq)],
    )?;
    if ours > 0 {
        tx.execute("UPDATE thread SET receipt = max(receipt, ?1)", [int(seq)])?;
    }
    Ok(())
}

/// Only content waits for space. Controls still need their normal refusal
/// handling, including making a fresh key on each retry.
fn keep_for_space(tx: &Transaction<'_>, entry: &Hash, why: &str) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        "UPDATE waiting SET why = ?2 WHERE id = (
            SELECT item FROM outbox WHERE hash = ?1 AND refused IS NULL)",
        params![entry.0, why],
    )? > 0)
}

fn follows_full(tx: &Transaction<'_>, entry: &Hash) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM outbox current JOIN outbox earlier
              ON earlier.producer = current.producer AND earlier.n < current.n
            JOIN waiting ON waiting.id = earlier.item
            WHERE current.hash = ?1 AND earlier.refused IS NULL AND earlier.seq IS NULL
              AND waiting.why IS NOT NULL)",
        [entry.0],
        |row| row.get(0),
    )
}

/// The key change and the Full receipt can come in either order. Only Full
/// leaves a live envelope with a refusal reason. Keep its hash on rotation.
pub(super) fn retire_stale_retries(tx: &Transaction<'_>, state: &State) -> anyhow::Result<()> {
    let Some(key) = state.current_key() else {
        return Ok(());
    };
    let mut stmt = tx.prepare_cached(
        "SELECT envelope FROM outbox JOIN waiting ON waiting.id = outbox.item
         WHERE refused IS NULL AND seq IS NULL AND waiting.why IS NOT NULL ORDER BY outbox.id",
    )?;
    let mut stale = Vec::new();
    for row in stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))? {
        let bytes = row?;
        let envelope = Envelope::parse(&bytes)?;
        if envelope.header.key != key.number {
            stale.push(envelope.hash());
        }
    }
    for hash in stale {
        refused(tx, &hash, "the key changed while waiting for space")?;
    }
    Ok(())
}

/// The server refused an entry or this machine withdrew it. It may still
/// appear in the log later, so its hash is kept. What is sealed next from this source takes
/// its place, with the same producer and `n`, so that only one of them can
/// ever be valid. Otherwise a server could log the refused one after the
/// other was redacted. What followed it is sealed again for the same reason:
/// it names the refused one as the entry before it.
pub(super) fn refused(tx: &Transaction<'_>, entry: &Hash, why: &str) -> anyhow::Result<()> {
    let row: Option<(i64, String, Option<i64>)> = tx
        .query_row(
            "SELECT id, source, item FROM outbox WHERE hash = ?1 AND refused IS NULL",
            [entry.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, source, item)) = row else {
        return Ok(());
    };
    // Keep the predecessor in each signed content header, never the body.
    // A later log entry can then rule out all but its actual followers.
    let mut entries = tx.prepare_cached(
        "SELECT id, envelope FROM outbox
         WHERE source = ?1 AND id >= ?2 AND refused IS NULL",
    )?;
    let mut retired = Vec::new();
    for row in entries.query_map(params![source, id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (at, bytes) = row?;
        let head = if item.is_some() {
            Some(Envelope::parse(&bytes)?.bytes_without_body())
        } else {
            None
        };
        retired.push((at, head));
    }
    let mut retire = tx.prepare_cached(
        "UPDATE outbox SET refused = ?2, envelope = ?3, record = NULL WHERE id = ?1",
    )?;
    for (at, head) in retired {
        let reason = if at == id {
            why
        } else {
            "it follows a refused entry"
        };
        retire.execute(params![at, reason, head])?;
    }
    tx.execute(
        "DELETE FROM outbox WHERE id IN (
             SELECT id FROM (
                 SELECT id, row_number() OVER (PARTITION BY producer, n ORDER BY id DESC) AS age
                 FROM outbox WHERE source = ?1 AND item IS NULL AND refused IS NOT NULL)
             WHERE age > ?2)",
        params![source, int(MAX_REFUSED as u64)],
    )?;
    let Some(item) = item else {
        return Ok(());
    };
    // Kept, whatever the server says: a refusal is about the thread or this
    // member, never about one text, and the person may still sort it out.
    tx.execute(
        "UPDATE waiting SET why = ?2 WHERE id = ?1",
        params![item, why],
    )?;
    Ok(())
}
