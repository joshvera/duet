//! The two ways a copy begins: creating a thread, and joining one.

use std::path::Path;

use anyhow::{Context, bail};
use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    address::ServerName,
    body::CreatedBody,
    entry::{EntryId, Envelope, Header},
    limits::ends_at,
    public::Public,
    state::{Member, State},
    wire::Blob,
};
use duet_relay::thread::sqlite::int;
use rusqlite::{Transaction, params};

use super::{
    Replica, keep_key,
    outbox::{CONTROL, producer_of},
};
use crate::thread::{
    crypto::{Invite, MemberKeys, ThreadKey, sign},
    link::Link,
    secret::{Secret, random_id},
};

/// What a copy knows from its first moment.
struct Start<'a> {
    server: &'a ServerName,
    root: Hash,
    signed_end: u64,
    now: u64,
    me: MemberId,
    keys: &'a MemberKeys,
    invite: Option<&'a Secret>,
}

#[cfg(test)]
use duet_protocol::thread::limits::MAX_LIFE_SECS;

fn begin(tx: &Transaction<'_>, start: &Start<'_>) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO thread (one, server, root, signed_end, stored_at, me, signing, ecdh, invite)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            start.server.to_string(),
            start.root.0,
            start.signed_end.to_be_bytes(),
            int(start.now),
            start.me.0,
            start.keys.signing.expose(),
            start.keys.ecdh.expose(),
            start.invite.map(Secret::expose),
        ],
    )?;
    Ok(())
}

fn queue(tx: &Transaction<'_>, envelope: &[u8]) -> anyhow::Result<()> {
    let entry = Envelope::parse(envelope)?;
    tx.execute(
        "INSERT INTO outbox (source, producer, n, hash, envelope, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            CONTROL,
            entry.header.id.producer.0,
            int(entry.header.id.n),
            entry.hash().0,
            envelope,
            int(envelope.len() as u64)
        ],
    )?;
    Ok(())
}

impl Replica {
    /// Make a new thread, with everything it takes on disk: key 1 is wrapped
    /// for nobody, so it must not be lost after `created` is sent.
    pub(crate) fn create(
        dir: &Path,
        server: &ServerName,
        body: &CreatedBody,
        end: u64,
        now: u64,
    ) -> anyhow::Result<Self> {
        let thread = dir
            .file_name()
            .and_then(|name| name.to_str()?.parse::<ThreadId>().ok())
            .context("a copy's directory is named by its thread")?;
        let mut replica = Self::new(dir, thread)?;
        let keys = MemberKeys::random()?;
        let key = ThreadKey {
            number: 1,
            secret: Secret::random()?,
        };
        replica.write(|tx, _| {
            let header = Header {
                thread,
                id: EntryId {
                    member: MemberId::OWNER,
                    producer: producer_of(tx, CONTROL)?,
                    n: 1,
                },
                prev: Hash::ZERO,
                seen_seq: 0,
                seen_log: State::new(thread).head(),
                key: 1,
                turn: 0,
                public: Public::Created {
                    signing: keys.signing_point()?,
                    ecdh: keys.ecdh_point()?,
                    commitment: key.commitment(thread)?,
                    end,
                },
            };
            let sealed = key.seal_body(&header, &serde_json::to_vec(body)?)?;
            let unsigned = header.with_body(sealed);
            let signature = sign(&keys.signing, &unsigned.signed_bytes())?;
            let envelope = unsigned.sign(signature);
            begin(
                tx,
                &Start {
                    server,
                    root: Envelope::parse(&envelope)?.hash(),
                    signed_end: end,
                    now,
                    me: MemberId::OWNER,
                    keys: &keys,
                    invite: None,
                },
            )?;
            keep_key(tx, &key)?;
            queue(tx, &envelope)
        })?;
        Ok(replica)
    }

    /// Prepare to join with `link`, after judging `log`, which the server
    /// gave out without bodies. The keys, the invite's secret and the signed
    /// `member_key` are on disk when this returns, and nothing was sent.
    ///
    /// The log itself is not kept: it comes again, with its bodies.
    pub(crate) fn join(dir: &Path, link: &Link, log: &[Blob], now: u64) -> anyhow::Result<Self> {
        let thread = link.thread;
        let mut state = State::new(thread);
        for (entry, seq) in log.iter().zip(1_u64..) {
            let entry = Envelope::received(&entry.0)
                .with_context(|| format!("the server showed an invalid entry at {seq}"))?;
            if seq == 1 && entry.hash() != link.root {
                bail!("this is not the thread of the invite: its first entry is another one");
            }
            state.apply(&entry).with_context(|| {
                format!("the server showed an entry that does not fit at {seq}")
            })?;
        }
        if state.seq() == 0 {
            bail!("the server showed no entries");
        }
        if now >= ends_at(state.signed_end(), now) {
            bail!("the thread has ended");
        }
        if state.is_closed() {
            bail!("the thread is closed, so nobody can join any more");
        }
        let invite = Invite::new(thread, link.secret.clone());
        let mine = invite.public_key()?;
        let me = state
            .members()
            .iter()
            .find(|(_, member)| matches!(member, Member::Invited { key } if *key == mine))
            .map(|(id, _)| *id)
            .context("the thread has no open invite for this link: ask the owner for a new one")?;
        let key = state.current_key().context("the thread has no key")?.number;
        let keys = MemberKeys::random()?;

        let mut replica = Self::new(dir, thread)?;
        replica.write(|tx, _| {
            let unsigned = Header {
                thread,
                id: EntryId {
                    member: me,
                    producer: producer_of(tx, CONTROL)?,
                    n: 1,
                },
                prev: Hash::ZERO,
                seen_seq: state.seq(),
                seen_log: state.head(),
                key,
                turn: 0,
                public: Public::MemberKey {
                    signing: keys.signing_point()?,
                    ecdh: keys.ecdh_point()?,
                },
            }
            .with_body(Vec::new());
            let signature = sign(&invite.signing_key()?, &unsigned.signed_bytes())?;
            begin(
                tx,
                &Start {
                    server: &link.server,
                    root: link.root,
                    signed_end: state.signed_end(),
                    now,
                    me,
                    keys: &keys,
                    invite: Some(&link.secret),
                },
            )?;
            queue(tx, &unsigned.sign(signature))
        })?;
        Ok(replica)
    }
}

#[cfg(test)]
impl Replica {
    /// A copy that holds nothing but where it is from.
    pub(crate) fn for_tests(
        dir: &Path,
        thread: ThreadId,
        root: Hash,
        me: MemberId,
    ) -> anyhow::Result<Self> {
        let mut replica = Self::new(dir, thread)?;
        let start = 1_800_000_000;
        replica.write(|tx, _| {
            begin(
                tx,
                &Start {
                    server: &"threads.example".parse()?,
                    root,
                    signed_end: start + MAX_LIFE_SECS,
                    now: start,
                    me,
                    keys: &MemberKeys::random()?,
                    invite: None,
                },
            )?;
            Ok(())
        })?;
        Ok(replica)
    }

    pub(crate) fn set_keys(&mut self, keys: &MemberKeys) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute(
                "UPDATE thread SET signing = ?1, ecdh = ?2",
                params![keys.signing.expose(), keys.ecdh.expose()],
            )?;
            Ok(())
        })
    }

    pub(crate) fn set_end(&mut self, end: u64) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("UPDATE thread SET signed_end = ?1", [end.to_be_bytes()])?;
            Ok(())
        })
    }

    pub(crate) fn set_me(&mut self, me: MemberId, keys: &[ThreadKey]) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("UPDATE thread SET me = ?1", [me.0])?;
            for key in keys {
                keep_key(tx, key)?;
            }
            Ok(())
        })
    }

    pub(crate) fn unhalt(&mut self) -> anyhow::Result<()> {
        self.write(|tx, _| {
            tx.execute("UPDATE thread SET halted = NULL", [])?;
            Ok(())
        })
    }
}

/// An id for a new thread.
pub(crate) fn new_thread() -> anyhow::Result<ThreadId> {
    random_id().map(ThreadId)
}
