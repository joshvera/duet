//! One entry of the log: a signed header and a sealed body.
//!
//! ```text
//! envelope = header ‖ signature (64) ‖ body length (u32) ‖ sealed body
//! ```
//!
//! These bytes are stored and forwarded as they are.

use serde::{Deserialize, Serialize};

use super::{
    FORMAT_VERSION, Hash, MemberId, Point, ProducerId, ThreadId, hash, label,
    limits::{MAX_CONTROL_BODY, MAX_ENVELOPE, MAX_PUBLIC, SEAL_OVERHEAD},
    public::{BadPublic, Public},
    state::Invalid,
};

/// Header bytes before the public part.
const FIXED: usize = 130;

/// Bytes of a signature.
pub const SIGNATURE_BYTES: usize = 64;

/// What identifies an entry: never its `seq`, which is the server's word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntryId {
    pub member: MemberId,
    pub producer: ProducerId,
    pub n: u64,
}

/// What an entry's author says and signs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub thread: ThreadId,
    pub id: EntryId,
    /// Entry hash of the producer's previous entry, or zeros for its first.
    pub prev: Hash,
    /// The newest `seq` the author had applied, and the log hash there.
    pub seen_seq: u64,
    pub seen_log: Hash,
    /// The number of the key current at `seen_seq`.
    pub key: u32,
    /// The turn the author held, or 0.
    pub turn: u64,
    pub public: Public,
}

impl Header {
    /// The header without its last field, the hash of the sealed body: what
    /// can be known before sealing.
    fn unhashed(&self) -> Vec<u8> {
        let public = self.public.encode();
        let mut out = Vec::with_capacity(FIXED + public.len() + 32);
        out.extend([FORMAT_VERSION, self.public.code()]);
        out.extend(self.thread.0);
        out.extend(self.id.member.0.to_be_bytes());
        out.extend(self.id.producer.0);
        out.extend(self.id.n.to_be_bytes());
        out.extend(self.prev.0);
        out.extend(self.seen_seq.to_be_bytes());
        out.extend(self.seen_log.0);
        out.extend(self.key.to_be_bytes());
        out.extend(self.turn.to_be_bytes());
        // Longer than any entry may be, and refused as such, if this is cut.
        out.extend(
            u16::try_from(public.len())
                .unwrap_or(u16::MAX)
                .to_be_bytes(),
        );
        out.extend(public);
        out
    }

    /// The associated data that this entry's body is sealed with.
    #[must_use]
    pub fn body_ad(&self) -> Vec<u8> {
        [label("body"), self.unhashed()].concat()
    }

    /// The entry with this sealed body (empty for none), to be signed.
    #[must_use]
    pub fn with_body(self, sealed: Vec<u8>) -> Unsigned {
        let mut raw = self.unhashed();
        raw.extend(body_hash(&sealed).0);
        Unsigned { raw, sealed }
    }
}

/// `H(L("sealed") ‖ sealed body)`.
#[must_use]
pub fn body_hash(sealed: &[u8]) -> Hash {
    hash("sealed", &[sealed])
}

/// The body hash of an entry that has no body, so that "has none" and "it
/// was erased" can always be told apart.
#[must_use]
pub fn no_body() -> Hash {
    body_hash(&[])
}

/// An entry that only lacks its signature.
pub struct Unsigned {
    raw: Vec<u8>,
    sealed: Vec<u8>,
}

impl Unsigned {
    /// What its author signs, with ECDSA-SHA256.
    #[must_use]
    pub fn signed_bytes(&self) -> Vec<u8> {
        [label("entry"), self.raw.clone()].concat()
    }

    /// The finished bytes.
    #[must_use]
    pub fn sign(self, signature: [u8; SIGNATURE_BYTES]) -> Vec<u8> {
        assemble(&self.raw, &signature, &self.sealed)
    }
}

fn assemble(header: &[u8], signature: &[u8; SIGNATURE_BYTES], sealed: &[u8]) -> Vec<u8> {
    let length = u32::try_from(sealed.len()).unwrap_or(u32::MAX);
    [header, signature, &length.to_be_bytes(), sealed].concat()
}

/// A parsed entry with the bytes it came in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub header: Header,
    pub body_hash: Hash,
    raw_header: Vec<u8>,
    signature: [u8; SIGNATURE_BYTES],
    sealed: Vec<u8>,
}

impl Envelope {
    /// Read an envelope from its author or from this machine's own disk. It
    /// is not judged yet: see [`super::state::State`]. Whoever stores it for
    /// others also asks [`Self::check_body`].
    pub fn parse(bytes: &[u8]) -> Result<Self, Invalid> {
        if bytes.len() > MAX_ENVELOPE {
            return Err(Invalid::Size);
        }
        let (mut entry, body) = Self::split(bytes)?;
        entry.sealed = exact(body).ok_or(Invalid::Layout)?.to_vec();
        Ok(entry)
    }

    /// Read an entry of the log as a server gives it out. The log hash does
    /// not cover the body, so one that does not fit says nothing about the
    /// entry: it counts as not sent, and everyone goes on with the same log.
    pub fn received(bytes: &[u8]) -> Result<Self, Invalid> {
        let (mut entry, body) = Self::split(bytes)?;
        if let Some(sealed) = exact(body).filter(|sealed| entry.fits(sealed)) {
            entry.sealed = sealed.to_vec();
        }
        Ok(entry)
    }

    /// The header and signature of an envelope, and what comes after them.
    fn split(bytes: &[u8]) -> Result<(Self, &[u8]), Invalid> {
        let fixed: &[u8; FIXED] = bytes.first_chunk().ok_or(Invalid::Layout)?;
        if fixed[0] != FORMAT_VERSION {
            return Err(Invalid::Version);
        }
        let public_len = usize::from(u16::from_be_bytes(field(fixed, 128)));
        if public_len > MAX_PUBLIC {
            return Err(Invalid::Size);
        }
        let header_len = FIXED + public_len + 32;
        let (raw_header, rest) = bytes.split_at_checked(header_len).ok_or(Invalid::Layout)?;
        let (signature, rest) = rest.split_first_chunk().ok_or(Invalid::Layout)?;
        let (public, body_hash) = raw_header[FIXED..].split_at(public_len);
        let public = Public::parse(fixed[1], public).map_err(|bad| match bad {
            BadPublic::Layout => Invalid::Layout,
            BadPublic::Point => Invalid::Point,
        })?;
        let entry = Self {
            header: Header {
                thread: ThreadId(field(fixed, 2)),
                id: EntryId {
                    member: MemberId(u16::from_be_bytes(field(fixed, 18))),
                    producer: ProducerId(field(fixed, 20)),
                    n: u64::from_be_bytes(field(fixed, 36)),
                },
                prev: Hash(field(fixed, 44)),
                seen_seq: u64::from_be_bytes(field(fixed, 76)),
                seen_log: Hash(field(fixed, 84)),
                key: u32::from_be_bytes(field(fixed, 116)),
                turn: u64::from_be_bytes(field(fixed, 120)),
                public,
            },
            body_hash: Hash(body_hash.try_into().map_err(|_| Invalid::Layout)?),
            raw_header: raw_header.to_vec(),
            signature: *signature,
            sealed: Vec::new(),
        };
        Ok((entry, rest))
    }

    /// Whether the body that is here, if any, is one that a server may store.
    pub fn check_body(&self) -> Result<(), Invalid> {
        let right = self.sealed.is_empty() || self.fits(&self.sealed);
        right.then_some(()).ok_or(Invalid::Body)
    }

    fn fits(&self, sealed: &[u8]) -> bool {
        let most = match self.header.public {
            Public::Created { .. } | Public::MemberAdded { .. } => MAX_CONTROL_BODY + SEAL_OVERHEAD,
            _ => MAX_ENVELOPE.saturating_sub(self.raw_header.len() + SIGNATURE_BYTES + 4),
        };
        (SEAL_OVERHEAD..=most).contains(&sealed.len()) && body_hash(sealed) == self.body_hash
    }

    /// The entry's identity: a hash of its header alone, so that another
    /// valid signature, or an erased body, leaves it the same entry.
    #[must_use]
    pub fn hash(&self) -> Hash {
        hash("entry", &[&self.raw_header])
    }

    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        assemble(&self.raw_header, &self.signature, &self.sealed)
    }

    /// The same entry with its body erased or withheld.
    #[must_use]
    pub fn bytes_without_body(&self) -> Vec<u8> {
        assemble(&self.raw_header, &self.signature, &[])
    }

    /// The sealed body, empty when there is none or it was not sent.
    #[must_use]
    pub fn sealed(&self) -> &[u8] {
        &self.sealed
    }

    /// Whether its author gave it a body, present here or not.
    #[must_use]
    pub fn has_body(&self) -> bool {
        self.body_hash != no_body()
    }

    /// Whether it has a body that is not here.
    #[must_use]
    pub fn lacks_body(&self) -> bool {
        self.has_body() && self.sealed.is_empty()
    }

    pub(crate) fn signed_by(&self, key: &Point) -> bool {
        key.verifies(
            &[label("entry"), self.raw_header.clone()].concat(),
            &self.signature,
        )
    }
}

/// A length and as many bytes, with nothing after them.
fn exact(rest: &[u8]) -> Option<&[u8]> {
    let (length, sealed) = rest.split_first_chunk()?;
    (usize::try_from(u32::from_be_bytes(*length)) == Ok(sealed.len())).then_some(sealed)
}

/// The `N` bytes at `at` of the fixed part, which is long enough for each
/// offset used above.
fn field<const N: usize>(fixed: &[u8; FIXED], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&fixed[at..at + N]);
    out
}

/// Put a sealed body back on an envelope that was stored without it, as
/// [`Envelope::bytes_without_body`] gives it.
pub fn put_body(envelope: &mut Vec<u8>, sealed: &[u8]) {
    envelope.truncate(envelope.len().saturating_sub(4));
    let length = u32::try_from(sealed.len()).unwrap_or(u32::MAX);
    envelope.extend(length.to_be_bytes());
    envelope.extend(sealed);
}
