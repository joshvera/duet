//! The state of a thread and the rules that make an entry valid
//! (`docs/threads-format.md`, "State and checks").
//!
//! The server and every client apply the log in `seq` order to this one
//! implementation. The rules here are complete: nothing else makes an entry
//! invalid, and none of them asks what time it is.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    Hash, MemberId, Point, ProducerId, ThreadId,
    entry::{EntryId, Envelope, no_body},
    hash,
    limits::MAX_MEMBERS,
    public::{KeyChange, Public},
};

/// Why an entry is not valid here, by the rule it breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Invalid {
    #[error("rule 1: the entry or its public part is too large")]
    Size,
    #[error("rule 1: the bytes do not have the layout of their type")]
    Layout,
    #[error("rule 2: another version of the format")]
    Version,
    #[error("rule 2: an entry of another thread")]
    Thread,
    #[error("rule 3: `created` must be the first entry, and only that")]
    First,
    #[error("rule 4: its author is not a member who may write it")]
    Author,
    #[error("rule 5: it does not follow its producer's last entry")]
    Producer,
    #[error("rule 6: the signature is not its author's")]
    Signature,
    #[error("rule 7: its author had seen another history")]
    Seen,
    #[error("rule 8: not the key that was current for its author")]
    Key,
    #[error("rule 9: the thread is closed")]
    Closed,
    #[error("rule 10: the body or its hash is not what the type needs")]
    Body,
    #[error("only the owner may write this")]
    NotOwner,
    #[error("not a valid public key")]
    Point,
    #[error("a public key that was already used, or twice the same")]
    UsedKey,
    #[error("not the next member id")]
    MemberId,
    #[error("the thread has as many members as it can")]
    Full,
    #[error("the members it cancels or removes are not the right ones")]
    Removal,
    #[error("the key change does not fit the current key or members")]
    KeyChange,
    #[error("what it redacts is not there, or was already redacted")]
    Target,
}

/// What stops the log at an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("invalid entry: {0}")]
    Invalid(#[from] Invalid),
    /// An entry that only a newer duet can judge.
    #[error("an entry of type {0:#04x}, which needs a newer duet")]
    NeedsNewer(u8),
}

/// What a member id stands for now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Member {
    Invited {
        /// The invite's public key.
        key: Point,
    },
    Keyed {
        signing: Point,
        ecdh: Point,
        /// The `seq` that gave it these keys.
        since: u64,
    },
    Removed,
}

/// A thread key, as the log shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEpoch {
    pub number: u32,
    pub commitment: Hash,
    /// The `seq` that made it current.
    pub since: u64,
}

/// An entry that took members out.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Removal {
    seq: u64,
    seen_seq: u64,
    members: Vec<MemberId>,
}

#[derive(Clone, Copy, Debug)]
struct Producer {
    n: u64,
    hash: Hash,
}

#[derive(Clone, Copy, Debug)]
struct Body {
    seq: u64,
    hash: Hash,
    redacted: bool,
}

/// What the log shows about the timing of an entry, for whoever reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    /// Members whose removal its author had not seen.
    pub unseen_removals: Vec<MemberId>,
    /// It arrived while its own author was being removed.
    pub during_removal: bool,
}

/// Everything the log up to some `seq` says.
#[derive(Clone, Debug)]
pub struct State {
    thread: ThreadId,
    /// The log hash after each `seq`, from 0.
    log: Vec<Hash>,
    root: Hash,
    end: u64,
    members: BTreeMap<MemberId, Member>,
    used_keys: HashSet<Point>,
    keys: Vec<KeyEpoch>,
    producers: HashMap<(MemberId, ProducerId), Producer>,
    bodies: HashMap<EntryId, Body>,
    removals: Vec<Removal>,
    closed: bool,
}

/// Whether to check a signature: not again for a log this machine already
/// checked and stored itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signatures {
    Check,
    Trust,
}

impl State {
    #[must_use]
    pub fn new(thread: ThreadId) -> Self {
        Self {
            thread,
            log: vec![hash("log", &[&thread.0])],
            root: Hash::ZERO,
            end: 0,
            members: BTreeMap::new(),
            used_keys: HashSet::new(),
            keys: Vec::new(),
            producers: HashMap::new(),
            bodies: HashMap::new(),
            removals: Vec::new(),
            closed: false,
        }
    }

    #[must_use]
    pub fn thread(&self) -> ThreadId {
        self.thread
    }

    /// The newest `seq`, 0 for an empty log.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.log.len() as u64 - 1
    }

    /// The log hash after `seq`, if the log is that long.
    #[must_use]
    pub fn log_hash(&self, seq: u64) -> Option<Hash> {
        self.log.get(usize::try_from(seq).ok()?).copied()
    }

    /// The log hash after the newest entry.
    #[must_use]
    pub fn head(&self) -> Hash {
        self.log.last().copied().unwrap_or(Hash::ZERO)
    }

    /// The entry hash of `created`, which an invite link pins.
    #[must_use]
    pub fn root(&self) -> Hash {
        self.root
    }

    /// The signed end, in Unix seconds, as its owner wrote it. A side that
    /// asks whether the thread has ended uses [`super::limits::ends_at`].
    #[must_use]
    pub fn signed_end(&self) -> u64 {
        self.end
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    #[must_use]
    pub fn members(&self) -> &BTreeMap<MemberId, Member> {
        &self.members
    }

    #[must_use]
    pub fn member(&self, id: MemberId) -> Option<&Member> {
        self.members.get(&id)
    }

    /// The signing key of a member who may write now.
    #[must_use]
    pub fn signing_key(&self, id: MemberId) -> Option<&Point> {
        match self.members.get(&id)? {
            Member::Keyed { signing, .. } => Some(signing),
            Member::Invited { .. } | Member::Removed => None,
        }
    }

    /// Ids with an open invite, ascending.
    pub fn invited(&self) -> impl Iterator<Item = MemberId> + '_ {
        self.members
            .iter()
            .filter(|(_, member)| matches!(member, Member::Invited { .. }))
            .map(|(id, _)| *id)
    }

    /// Ids of the members who may write, ascending, with their ECDH keys.
    pub fn keyed(&self) -> impl Iterator<Item = (MemberId, &Point)> + '_ {
        self.members.iter().filter_map(|(id, member)| match member {
            Member::Keyed { ecdh, .. } => Some((*id, ecdh)),
            Member::Invited { .. } | Member::Removed => None,
        })
    }

    /// The id the next member gets, or none when all were given.
    #[must_use]
    pub fn next_member(&self) -> Option<MemberId> {
        let highest = self.members.last_key_value().map_or(0, |(id, _)| id.0);
        highest.checked_add(1).map(MemberId)
    }

    #[must_use]
    pub fn current_key(&self) -> Option<KeyEpoch> {
        self.keys.last().copied()
    }

    /// The key with this number, if the log has had it.
    #[must_use]
    pub fn key(&self, number: u32) -> Option<KeyEpoch> {
        self.keys.iter().find(|key| key.number == number).copied()
    }

    /// Whether someone joined since the last key change, so that the owner's
    /// machine has to change the key.
    #[must_use]
    pub fn key_is_older_than_a_join(&self) -> bool {
        let since = self.current_key().map_or(0, |key| key.since);
        self.members
            .values()
            .any(|member| matches!(member, Member::Keyed { since: joined, .. } if *joined > since))
    }

    /// A producer's last `n` and entry hash, 0 and zeros for a new one.
    #[must_use]
    pub fn last_of(&self, member: MemberId, producer: ProducerId) -> (u64, Hash) {
        self.producers
            .get(&(member, producer))
            .map_or((0, Hash::ZERO), |last| (last.n, last.hash))
    }

    /// Where an entry is, whether its body was erased, and the hash of it.
    #[must_use]
    pub fn entry(&self, id: &EntryId) -> Option<(u64, bool, Hash)> {
        self.bodies
            .get(id)
            .map(|body| (body.seq, body.redacted, body.hash))
    }

    /// What the log up to here shows about the timing of an entry in it.
    #[must_use]
    pub fn timing(&self, seq: u64, seen_seq: u64, author: MemberId) -> Timing {
        let unseen = self
            .removals
            .iter()
            .filter(|removal| seen_seq < removal.seq && removal.seq < seq);
        Timing {
            unseen_removals: unseen.flat_map(|r| r.members.iter().copied()).collect(),
            during_removal: self.removals.iter().any(|removal| {
                removal.seen_seq < seq && seq < removal.seq && removal.members.contains(&author)
            }),
        }
    }

    /// Judge `entry` as the next one and, if it is valid, take it in.
    pub fn apply(&mut self, entry: &Envelope) -> Result<u64, Refusal> {
        self.judge(entry, Signatures::Check)?;
        Ok(self.advance(entry))
    }

    /// The same for an entry this machine had judged before and stored
    /// itself, without the slow part, its signature. Never for one that
    /// comes from anywhere else.
    pub fn restore(&mut self, entry: &Envelope) -> Result<u64, Refusal> {
        self.judge(entry, Signatures::Trust)?;
        Ok(self.advance(entry))
    }

    /// Whether `entry` would be valid as the next one.
    pub fn check(&self, entry: &Envelope) -> Result<(), Refusal> {
        self.judge(entry, Signatures::Check)
    }

    fn judge(&self, entry: &Envelope, signatures: Signatures) -> Result<(), Refusal> {
        self.judge_any(entry, signatures)?;
        if let Public::Unknown { code, .. } = entry.header.public {
            // Only now: an entry that breaks rules 1 to 8 is invalid, or a
            // server alone could tell people to update.
            return Err(Refusal::NeedsNewer(code));
        }
        self.judge_open_and_kind(entry)?;
        self.judge_type(entry)?;
        Ok(())
    }

    /// Rules 1 to 8, for every entry. Parsing has already covered rule 1 and
    /// the version.
    fn judge_any(&self, entry: &Envelope, signatures: Signatures) -> Result<(), Invalid> {
        let header = &entry.header;
        if header.thread != self.thread {
            return Err(Invalid::Thread);
        }
        let first = self.seq() == 0;
        if first != matches!(header.public, Public::Created { .. }) {
            return Err(Invalid::First);
        }
        let author = header.id.member;
        let key = match (&header.public, self.members.get(&author)) {
            (Public::Created { signing, .. }, _) if author == MemberId::OWNER => signing,
            (Public::MemberKey { .. }, Some(Member::Invited { key })) => key,
            (Public::MemberKey { .. } | Public::Created { .. }, _) => return Err(Invalid::Author),
            (_, Some(Member::Keyed { signing, .. })) => signing,
            _ => return Err(Invalid::Author),
        };
        let (last_n, last_hash) = self.last_of(author, header.id.producer);
        if last_n.checked_add(1) != Some(header.id.n) || header.prev != last_hash {
            return Err(Invalid::Producer);
        }
        if signatures == Signatures::Check && !entry.signed_by(key) {
            return Err(Invalid::Signature);
        }
        let seen_any = header.seen_seq > 0;
        if seen_any == first || self.log_hash(header.seen_seq) != Some(header.seen_log) {
            return Err(Invalid::Seen);
        }
        let current = match first {
            true => Some(1),
            false => self.key_number_at(header.seen_seq),
        };
        if current != Some(header.key) {
            return Err(Invalid::Key);
        }
        Ok(())
    }

    /// Rules 9 and 10. The body itself is not judged: the log hash does not
    /// cover it, so two readers of one log could come to two verdicts.
    fn judge_open_and_kind(&self, entry: &Envelope) -> Result<(), Invalid> {
        let public = &entry.header.public;
        let when_closed = matches!(
            public,
            Public::Redacted { .. } | Public::MemberRemoved { .. }
        );
        if self.closed && !when_closed {
            return Err(Invalid::Closed);
        }
        let needs_body = match public {
            Public::Minor { .. } | Public::Unknown { .. } => None,
            Public::Content | Public::Created { .. } | Public::MemberAdded { .. } => Some(true),
            _ => Some(false),
        };
        if needs_body.is_some_and(|needs| needs != entry.has_body()) {
            return Err(Invalid::Body);
        }
        Ok(())
    }

    /// The rules of each type.
    fn judge_type(&self, entry: &Envelope) -> Result<(), Invalid> {
        let header = &entry.header;
        let author = header.id.member;
        let owner_only = match &header.public {
            Public::Created { .. }
            | Public::MemberAdded { .. }
            | Public::MemberRemoved { .. }
            | Public::KeyChanged(_)
            | Public::Closed => true,
            Public::Content
            | Public::MemberKey { .. }
            | Public::Redacted { .. }
            | Public::Minor { .. }
            | Public::Unknown { .. } => false,
        };
        if owner_only && author != MemberId::OWNER {
            return Err(Invalid::NotOwner);
        }
        match &header.public {
            Public::Created { signing, ecdh, .. } | Public::MemberKey { signing, ecdh } => {
                if signing == ecdh || self.was_used(signing) || self.was_used(ecdh) {
                    return Err(Invalid::UsedKey);
                }
            },
            Public::MemberAdded { member, invite } => {
                if self.next_member() != Some(*member) {
                    return Err(Invalid::MemberId);
                }
                if self.was_used(invite) {
                    return Err(Invalid::UsedKey);
                }
                if self.keyed().count() + self.invited().count() >= MAX_MEMBERS {
                    return Err(Invalid::Full);
                }
            },
            Public::MemberRemoved {
                cancelled,
                removed,
                change,
            } => {
                self.judge_removal(cancelled, removed)?;
                self.judge_key_change(header.key, change, removed)?;
            },
            Public::KeyChanged(change) => self.judge_key_change(header.key, change, &[])?,
            Public::Redacted { target, body_hash } => {
                let body = self.bodies.get(target).ok_or(Invalid::Target)?;
                if body.hash != *body_hash || body.hash == no_body() || body.redacted {
                    return Err(Invalid::Target);
                }
                if author != target.member && author != MemberId::OWNER {
                    return Err(Invalid::NotOwner);
                }
            },
            Public::Content | Public::Closed | Public::Minor { .. } | Public::Unknown { .. } => {},
        }
        Ok(())
    }

    fn judge_removal(&self, cancelled: &[MemberId], removed: &[MemberId]) -> Result<(), Invalid> {
        let is_keyed = |id: &MemberId| matches!(self.members.get(id), Some(Member::Keyed { .. }));
        let is_invited =
            |id: &MemberId| matches!(self.members.get(id), Some(Member::Invited { .. }));
        let right = ascending(cancelled)
            && ascending(removed)
            && !(cancelled.is_empty() && removed.is_empty())
            && cancelled.iter().all(is_invited)
            && removed.iter().all(is_keyed)
            && !removed.contains(&MemberId::OWNER)
            // Each open invite could open the old key.
            && (removed.is_empty() || self.invited().eq(cancelled.iter().copied()));
        right.then_some(()).ok_or(Invalid::Removal)
    }

    fn judge_key_change(
        &self,
        key: u32,
        change: &KeyChange,
        removed: &[MemberId],
    ) -> Result<(), Invalid> {
        let current = self.current_key().map(|current| current.number);
        let staying = self
            .keyed()
            .map(|(id, _)| id)
            .filter(|id| !removed.contains(id));
        // Members are held in ascending order, so this also says that the
        // list is strictly ascending.
        let right = current == Some(key) && staying.eq(change.wraps.iter().map(|wrap| wrap.member));
        right.then_some(()).ok_or(Invalid::KeyChange)
    }

    fn was_used(&self, key: &Point) -> bool {
        self.used_keys.contains(key)
    }

    /// The number of the key that was current after `seq`.
    fn key_number_at(&self, seq: u64) -> Option<u32> {
        let then = self.keys.iter().rev().find(|key| key.since <= seq);
        then.map(|key| key.number)
    }

    /// Take in an entry that was judged valid.
    fn advance(&mut self, entry: &Envelope) -> u64 {
        let header = &entry.header;
        let entry_hash = entry.hash();
        let seq = self.seq() + 1;
        let author = header.id.member;
        match &header.public {
            Public::Created {
                signing,
                ecdh,
                commitment,
                end,
            } => {
                self.root = entry_hash;
                self.end = *end;
                self.keys.push(KeyEpoch {
                    number: 1,
                    commitment: *commitment,
                    since: seq,
                });
                self.give_keys(author, *signing, *ecdh, seq);
            },
            Public::MemberAdded { member, invite } => {
                self.used_keys.insert(*invite);
                self.members
                    .insert(*member, Member::Invited { key: *invite });
            },
            Public::MemberKey { signing, ecdh } => self.give_keys(author, *signing, *ecdh, seq),
            Public::MemberRemoved {
                cancelled,
                removed,
                change,
            } => {
                for id in cancelled.iter().chain(removed) {
                    self.members.insert(*id, Member::Removed);
                }
                if !removed.is_empty() {
                    self.removals.push(Removal {
                        seq,
                        seen_seq: header.seen_seq,
                        members: removed.clone(),
                    });
                }
                self.change_key(header.key, change, seq);
            },
            Public::KeyChanged(change) => self.change_key(header.key, change, seq),
            Public::Redacted { target, .. } => {
                if let Some(body) = self.bodies.get_mut(target) {
                    body.redacted = true;
                }
            },
            Public::Closed => self.closed = true,
            Public::Content | Public::Minor { .. } | Public::Unknown { .. } => {},
        }
        let producer = Producer {
            n: header.id.n,
            hash: entry_hash,
        };
        self.producers
            .insert((author, header.id.producer), producer);
        let body = Body {
            seq,
            hash: entry.body_hash,
            redacted: false,
        };
        self.bodies.insert(header.id, body);
        let log = hash(
            "log",
            &[
                &self.thread.0,
                &seq.to_be_bytes(),
                &self.head().0,
                &entry_hash.0,
            ],
        );
        self.log.push(log);
        seq
    }

    fn give_keys(&mut self, member: MemberId, signing: Point, ecdh: Point, since: u64) {
        self.used_keys.extend([signing, ecdh]);
        self.members.insert(
            member,
            Member::Keyed {
                signing,
                ecdh,
                since,
            },
        );
    }

    fn change_key(&mut self, old: u32, change: &KeyChange, since: u64) {
        self.keys.push(KeyEpoch {
            number: old.saturating_add(1),
            commitment: change.commitment,
            since,
        });
    }
}

fn ascending(ids: &[MemberId]) -> bool {
    ids.windows(2).all(|pair| pair[0] < pair[1])
}
