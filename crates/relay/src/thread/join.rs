//! What an admission token is good for: the log so far without bodies, and
//! one `member_key`. Never a body, the invite's record or a later entry.

use duet_protocol::thread::{
    MemberId, ThreadId, invite_token_hash,
    public::Public,
    wire::{Blob, JoinLog, Problem, ProblemCode, Receipt},
};
use rusqlite::{OptionalExtension, params};

use super::{
    sqlite::{int, uint},
    store::{Store, failed, problem, unauthorized},
};

/// Headers in one answer.
const PAGE: i64 = 1_000;

struct OpenInvite {
    member: MemberId,
    snapshot: Option<u64>,
}

impl Store {
    /// The open invite this admission token belongs to.
    fn open_invite(&mut self, thread: ThreadId, token: &str) -> Result<OpenInvite, Problem> {
        self.load(thread)?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(token, &mut bytes).map_err(|_| unauthorized())?;
        let given = invite_token_hash(&bytes);
        let now = self.clock.now();
        let find = || -> rusqlite::Result<Option<OpenInvite>> {
            let mut open = self.db.prepare_cached(
                "SELECT member, token, snapshot FROM invites
                 WHERE thread = ?1 AND token IS NOT NULL AND expiry > ?2",
            )?;
            let mut rows = open.query(params![thread.0, int(now)])?;
            let mut found = None;
            while let Some(row) = rows.next()? {
                if duet_protocol::thread::Hash(row.get(1)?).matches(&given) {
                    found = Some(OpenInvite {
                        member: MemberId(row.get(0)?),
                        snapshot: row.get::<_, Option<i64>>(2)?.map(uint),
                    });
                }
            }
            Ok(found)
        };
        find()
            .map_err(|error| failed(&error))?
            .ok_or_else(unauthorized)
    }

    /// The log as it was when this token was first used, a page at a time.
    pub(crate) fn join_log(
        &mut self,
        thread: ThreadId,
        token: &str,
        after: u64,
    ) -> Result<JoinLog, Problem> {
        let invite = self.open_invite(thread, token)?;
        let until = match invite.snapshot {
            Some(until) => until,
            None => {
                let until = self.load(thread)?.state.seq();
                self.db
                    .execute(
                        "UPDATE invites SET snapshot = ?3 WHERE thread = ?1 AND member = ?2",
                        params![thread.0, invite.member.0, int(until)],
                    )
                    .map_err(|error| failed(&error))?;
                until
            },
        };
        let page = || -> rusqlite::Result<Vec<Blob>> {
            let mut heads = self.db.prepare_cached(
                "SELECT head FROM entries
                 WHERE thread = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq LIMIT ?4",
            )?;
            let rows = heads.query_map(params![thread.0, int(after), int(until), PAGE], |row| {
                row.get(0).map(Blob)
            })?;
            rows.collect()
        };
        Ok(JoinLog {
            entries: page().map_err(|error| failed(&error))?,
            until,
        })
    }

    /// Take the `member_key` of whoever holds this token, and end the token
    /// in the same transaction.
    pub(crate) fn join(
        &mut self,
        thread: ThreadId,
        token: &str,
        entry: Vec<u8>,
    ) -> Result<Receipt, Problem> {
        let invite = self.open_invite(thread, token)?;
        let receipts = self.store(
            thread,
            &[entry],
            |entry| {
                let theirs = entry.header.id.member == invite.member
                    && matches!(entry.header.public, Public::MemberKey { .. });
                theirs.then_some(()).ok_or_else(|| {
                    problem(
                        ProblemCode::Unauthorized,
                        "an admission token is good for its own member_key only",
                    )
                })
            },
            None,
        )?;
        receipts
            .into_iter()
            .next()
            .ok_or_else(|| problem(ProblemCode::Server, "the server gave no receipt"))
    }

    /// The invite's copy of the thread key, for the member who joined with
    /// that invite and nobody else.
    pub(crate) fn invite_record(
        &self,
        thread: ThreadId,
        member: MemberId,
    ) -> Result<Option<Blob>, Problem> {
        self.db
            .query_row(
                "SELECT record FROM invites
                 WHERE thread = ?1 AND member = ?2 AND token IS NULL",
                params![thread.0, member.0],
                |row| row.get(0).map(Blob),
            )
            .optional()
            .map_err(|error| failed(&error))
    }

    /// The member has the key on its own disk.
    pub(crate) fn record_opened(
        &mut self,
        thread: ThreadId,
        member: MemberId,
    ) -> Result<(), Problem> {
        self.member(thread, member)?;
        let deleted = self
            .db
            .execute(
                "DELETE FROM invites WHERE thread = ?1 AND member = ?2 AND token IS NULL",
                params![thread.0, member.0],
            )
            .map_err(|error| failed(&error))?;
        self.unclean |= deleted > 0;
        self.clean();
        Ok(())
    }
}
