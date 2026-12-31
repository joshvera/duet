//! Makes entries that no client would: anything a header can say, signed
//! with the keys of real members.

use duet_protocol::thread::{
    Hash, MemberId, ProducerId, ThreadId,
    entry::{EntryId, Envelope, Header},
    label,
    public::{KeyChange, Public},
    state::State,
};

use crate::thread::{
    crypto::{Invite, MemberKeys, ThreadKey, sign},
    secret::{Secret, random_id},
};

/// A thread as someone sees it who has everybody's keys.
pub(super) struct Forge {
    pub(super) state: State,
    pub(super) log: Vec<Vec<u8>>,
    pub(super) members: Vec<MemberKeys>,
    pub(super) keys: Vec<ThreadKey>,
    pub(super) invites: Vec<(MemberId, Secret)>,
}

/// Offsets in an envelope, as in the format's table.
pub(super) const PUBLIC: usize = 130;

impl Forge {
    pub(super) fn new(end: u64) -> Self {
        let thread = ThreadId(random_id().unwrap());
        let mut forge = Self {
            state: State::new(thread),
            log: Vec::new(),
            members: vec![MemberKeys::random().unwrap()],
            keys: vec![ThreadKey {
                number: 1,
                secret: Secret::random().unwrap(),
            }],
            invites: Vec::new(),
        };
        let created = forge.created(end);
        forge.push(&created);
        forge
    }

    pub(super) fn thread(&self) -> ThreadId {
        self.state.thread()
    }

    pub(super) fn created(&self, end: u64) -> Vec<u8> {
        let owner = &self.members[0];
        let mut header = self.header(MemberId::OWNER, Public::Closed);
        header.public = Public::Created {
            signing: owner.signing_point().unwrap(),
            ecdh: owner.ecdh_point().unwrap(),
            commitment: self.keys[0].commitment(self.thread()).unwrap(),
            end,
        };
        header.key = 1;
        self.seal(header, br#"{"label":"t","name":"Alice"}"#)
    }

    pub(super) fn signing(&self, member: MemberId) -> &Secret {
        &self.members[usize::from(member.0) - 1].signing
    }

    pub(super) fn key(&self) -> &ThreadKey {
        self.keys.last().unwrap()
    }

    /// A header that is right for `member`'s next entry, under a producer of
    /// its own.
    pub(super) fn header(&self, member: MemberId, public: Public) -> Header {
        Header {
            thread: self.thread(),
            id: EntryId {
                member,
                producer: ProducerId(random_id().unwrap()),
                n: 1,
            },
            prev: Hash::ZERO,
            seen_seq: self.state.seq(),
            seen_log: self.state.head(),
            key: self.state.current_key().map_or(1, |key| key.number),
            turn: 0,
            public,
        }
    }

    pub(super) fn sign_with(header: Header, sealed: Vec<u8>, key: &Secret) -> Vec<u8> {
        let unsigned = header.with_body(sealed);
        let signature = sign(key, &unsigned.signed_bytes()).unwrap();
        unsigned.sign(signature)
    }

    pub(super) fn sign(&self, header: Header, sealed: Vec<u8>) -> Vec<u8> {
        let key = self.signing(header.id.member).clone();
        Self::sign_with(header, sealed, &key)
    }

    pub(super) fn seal(&self, header: Header, body: &[u8]) -> Vec<u8> {
        let key = &self.keys[header.key as usize - 1];
        let sealed = key.seal_body(&header, body).unwrap();
        self.sign(header, sealed)
    }

    pub(super) fn note(&self, member: MemberId) -> Vec<u8> {
        let header = self.header(member, Public::Content);
        self.seal(header, br#"{"kind":"note","text":"x"}"#)
    }

    /// An entry without a body.
    pub(super) fn plain(&self, member: MemberId, public: Public) -> Vec<u8> {
        self.sign(self.header(member, public), Vec::new())
    }

    /// Change bytes of the signed header, and sign the result as `member`.
    pub(super) fn altered(
        &self,
        envelope: &[u8],
        member: MemberId,
        change: impl FnOnce(&mut Vec<u8>),
    ) -> Vec<u8> {
        let public = usize::from(u16::from_be_bytes([envelope[128], envelope[129]]));
        let end = PUBLIC + public + 32;
        let mut header = envelope[..end].to_vec();
        change(&mut header);
        let signed = [label("entry"), header.clone()].concat();
        let signature = sign(self.signing(member), &signed).unwrap();
        [&header, &signature[..], &envelope[end + 64..]].concat()
    }

    pub(super) fn push(&mut self, envelope: &[u8]) {
        self.state
            .apply(&Envelope::parse(envelope).unwrap())
            .unwrap();
        self.log.push(envelope.to_vec());
    }

    pub(super) fn member_added(&self, member: MemberId, invite: &Secret) -> Vec<u8> {
        let invite = Invite::new(self.thread(), invite.clone());
        let header = self.header(
            MemberId::OWNER,
            Public::MemberAdded {
                member,
                invite: invite.public_key().unwrap(),
            },
        );
        self.seal(header, br#"{"name":"Bob"}"#)
    }

    pub(super) fn invite(&mut self) -> MemberId {
        let secret = Secret::random().unwrap();
        let member = self.state.next_member().unwrap();
        self.push(&self.member_added(member, &secret));
        self.invites.push((member, secret));
        member
    }

    pub(super) fn member_key(&self, member: MemberId, keys: &MemberKeys) -> Vec<u8> {
        let header = self.header(
            member,
            Public::MemberKey {
                signing: keys.signing_point().unwrap(),
                ecdh: keys.ecdh_point().unwrap(),
            },
        );
        Self::sign_with(header, Vec::new(), &self.invite_key(member))
    }

    pub(super) fn invite_key(&self, member: MemberId) -> Secret {
        let (_, secret) = self.invites.iter().find(|(id, _)| *id == member).unwrap();
        Invite::new(self.thread(), secret.clone())
            .signing_key()
            .unwrap()
    }

    /// Take `member`, the last one invited, in.
    pub(super) fn join(&mut self, member: MemberId) {
        let keys = MemberKeys::random().unwrap();
        self.push(&self.member_key(member, &keys));
        while self.members.len() < usize::from(member.0) {
            self.members.push(keys.clone());
        }
    }

    /// A change to a new key for everyone who is keyed, but for `without`.
    pub(super) fn change(&self, without: &[MemberId]) -> KeyChange {
        let staying = self.state.keyed().filter(|(id, _)| !without.contains(id));
        self.key().change(self.thread(), staying).unwrap()
    }

    /// Put an entry that changes the key in the log, and take the new key.
    pub(super) fn push_change(&mut self, public: Public) {
        let (Public::KeyChanged(change) | Public::MemberRemoved { change, .. }) = &public else {
            panic!("not a key change");
        };
        let number = self.key().number + 1;
        let next = self.members[0]
            .unwrap_key(self.thread(), MemberId::OWNER, number, change)
            .unwrap();
        self.push(&self.plain(MemberId::OWNER, public));
        self.keys.push(next);
    }

    pub(super) fn change_key(&mut self) {
        self.push_change(Public::KeyChanged(self.change(&[])));
    }

    pub(super) fn removal(&self, cancelled: &[u16], removed: &[u16]) -> Public {
        let ids = |ids: &[u16]| ids.iter().copied().map(MemberId).collect::<Vec<_>>();
        Public::MemberRemoved {
            cancelled: ids(cancelled),
            removed: ids(removed),
            change: self.change(&ids(removed)),
        }
    }

    /// The redaction of the entry at `seq`.
    pub(super) fn redaction(&self, seq: usize) -> Public {
        let entry = Envelope::parse(&self.log[seq - 1]).unwrap();
        Public::Redacted {
            target: entry.header.id,
            body_hash: entry.body_hash,
        }
    }
}
