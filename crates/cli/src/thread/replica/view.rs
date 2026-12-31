//! Reading the copy: entries with what the log says about them, and names.

use std::collections::BTreeMap;

use duet_protocol::thread::{
    MemberId,
    body::{Content, CreatedBody, MemberAddedBody},
    entry::Envelope,
    public::Public,
    state::Timing,
};
use duet_relay::thread::sqlite::{int, uint};
use rusqlite::OptionalExtension;

use super::{BodyState, Replica};

/// One entry for a reader. Everything in `text` is its author's claim.
#[derive(Clone, Debug)]
pub(crate) struct Shown {
    pub(crate) seq: u64,
    pub(crate) entry: Envelope,
    /// When it arrived, by the server's clock.
    pub(crate) at: u64,
    pub(crate) late: bool,
    pub(crate) body: BodyState,
    pub(crate) text: Option<String>,
    pub(crate) timing: Timing,
}

impl Shown {
    /// What a content entry says.
    pub(crate) fn content(&self) -> Option<Content> {
        serde_json::from_str(self.text.as_deref()?).ok()
    }
}

impl Replica {
    /// Local item ids are never reused. If a note has left the queue
    /// before the confirmation is shown, do not ask to discard it.
    pub(crate) fn waiting_entry(&self, item: i64) -> anyhow::Result<(String, Content)> {
        let (source, body): (String, String) = self
            .conn
            .prepare_cached("SELECT source, body FROM waiting WHERE id = ?1")?
            .query_row([item], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("the waiting entries changed. Check status again"))?;
        Ok((source, serde_json::from_str(&body)?))
    }

    /// Up to `limit` entries after `after`.
    pub(crate) fn entries(&self, after: u64, limit: usize) -> anyhow::Result<Vec<Shown>> {
        let mut rows = self.conn.prepare_cached(
            "SELECT seq, head, at, late, state, body FROM entries
             WHERE seq > ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3",
        )?;
        let mut rows = rows.query(rusqlite::params![
            int(after),
            int(self.state.seq()),
            int(limit as u64)
        ])?;
        let mut shown = Vec::new();
        while let Some(row) = rows.next()? {
            let seq = uint(row.get(0)?);
            let entry = Envelope::parse(&row.get::<_, Vec<u8>>(1)?)?;
            shown.push(Shown {
                seq,
                at: uint(row.get(2)?),
                late: row.get(3)?,
                body: BodyState::from_code(row.get(4)?),
                text: row.get(5)?,
                timing: self
                    .state
                    .timing(seq, entry.header.seen_seq, entry.header.id.member),
                entry,
            });
        }
        Ok(shown)
    }

    /// The `seq` of the owner's newest entry here, and when it arrived. A
    /// server that hides a removal can show nothing newer.
    pub(crate) fn newest_of_owner(&self) -> anyhow::Result<Option<(u64, u64)>> {
        let newest = self.conn.query_row(
            "SELECT seq, at FROM entries
             WHERE substr(head, 19, 2) = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT 1",
            rusqlite::params![
                MemberId::OWNER.0.to_be_bytes().as_slice(),
                int(self.state.seq())
            ],
            |row| Ok((uint(row.get(0)?), uint(row.get(1)?))),
        );
        Ok(newest.optional()?)
    }

    /// The text of an entry that is not in the log, with this copy's keys.
    #[cfg(test)]
    pub(crate) fn read_sealed(&self, entry: &Envelope) -> Option<String> {
        let key = super::thread_key(&self.conn, entry.header.key).ok()??;
        String::from_utf8(key.open_body(entry)?.to_vec()).ok()
    }

    /// The thread key with this number, if it is here.
    #[cfg(test)]
    pub(crate) fn key(&self, number: u32) -> Option<crate::thread::crypto::ThreadKey> {
        super::thread_key(&self.conn, number).ok()?
    }

    /// What the owner called each member. Names are the owner's words, and
    /// not cleaned for display.
    pub(crate) fn names(&self) -> anyhow::Result<BTreeMap<MemberId, String>> {
        let mut rows = self.conn.prepare_cached(
            "SELECT head, body FROM entries
             WHERE body IS NOT NULL AND substr(head, 2, 1) IN (x'10', x'11')",
        )?;
        let mut rows = rows.query([])?;
        let mut names = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let entry = Envelope::parse(&row.get::<_, Vec<u8>>(0)?)?;
            let body: String = row.get(1)?;
            let named = match entry.header.public {
                Public::Created { .. } => serde_json::from_str::<CreatedBody>(&body)
                    .ok()
                    .map(|body| (MemberId::OWNER, body.name)),
                Public::MemberAdded { member, .. } => {
                    serde_json::from_str::<MemberAddedBody>(&body)
                        .ok()
                        .map(|body| (member, body.name))
                },
                _ => None,
            };
            names.extend(named);
        }
        Ok(names)
    }

    /// What the thread is called.
    pub(crate) fn label(&self) -> anyhow::Result<Option<String>> {
        let first = self.entries(0, 1)?;
        Ok(first
            .first()
            .and_then(|created| serde_json::from_str::<CreatedBody>(created.text.as_deref()?).ok())
            .map(|created| created.label))
    }
}
