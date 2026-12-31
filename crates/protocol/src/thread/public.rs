//! The public part of an entry: a fixed layout for each type, not encrypted.

use super::{Hash, MemberId, POINT_BYTES, Point, ProducerId, entry::EntryId};

/// Bytes of a previous key as a key change carries it: nonce and ciphertext.
pub const PREVIOUS_BYTES: usize = 72;

/// Bytes of a thread key wrapped for one member, after `enc`.
pub const WRAPPED_BYTES: usize = 48;

/// What an entry is, with its public part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Public {
    /// A prompt, reply, tool call, note and so on. Which one is inside the
    /// body, so the server cannot tell.
    Content,
    Created {
        signing: Point,
        ecdh: Point,
        commitment: Hash,
        /// When the thread ends, in Unix seconds. Any number is valid.
        end: u64,
    },
    MemberAdded {
        member: MemberId,
        /// The public key of the invite.
        invite: Point,
    },
    MemberKey {
        signing: Point,
        ecdh: Point,
    },
    MemberRemoved {
        cancelled: Vec<MemberId>,
        removed: Vec<MemberId>,
        change: KeyChange,
    },
    KeyChanged(KeyChange),
    Redacted {
        target: EntryId,
        body_hash: Hash,
    },
    Closed,
    /// `0x02` to `0x0f`: a later duet's, which can never carry rights or keys.
    Minor {
        code: u8,
        public: Vec<u8>,
    },
    /// Any other type this duet does not know, which may change members or
    /// keys, so nothing after it can be judged.
    Unknown {
        code: u8,
        public: Vec<u8>,
    },
}

/// A new thread key, for everyone who stays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyChange {
    pub commitment: Hash,
    /// The previous key, sealed under the new one.
    pub previous: [u8; PREVIOUS_BYTES],
    pub wraps: Vec<Wrap>,
}

/// The new key for one member, by HPKE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wrap {
    pub member: MemberId,
    pub enc: Point,
    pub ciphertext: [u8; WRAPPED_BYTES],
}

/// Why a public part does not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BadPublic {
    Layout,
    Point,
}

/// Reads fixed-size fields off the front of a slice.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], BadPublic> {
        let (field, rest) = self.0.split_first_chunk().ok_or(BadPublic::Layout)?;
        self.0 = rest;
        Ok(*field)
    }

    fn point(&mut self) -> Result<Point, BadPublic> {
        Point::parse(&self.take::<POINT_BYTES>()?).ok_or(BadPublic::Point)
    }

    fn hash(&mut self) -> Result<Hash, BadPublic> {
        self.take().map(Hash)
    }

    fn member(&mut self) -> Result<MemberId, BadPublic> {
        self.take().map(|id| MemberId(u16::from_be_bytes(id)))
    }

    fn u64(&mut self) -> Result<u64, BadPublic> {
        self.take().map(u64::from_be_bytes)
    }

    /// A count byte and that many of something.
    fn list<T>(
        &mut self,
        item: impl Fn(&mut Self) -> Result<T, BadPublic>,
    ) -> Result<Vec<T>, BadPublic> {
        let [count] = self.take()?;
        (0..count).map(|_| item(self)).collect()
    }

    fn key_change(&mut self) -> Result<KeyChange, BadPublic> {
        Ok(KeyChange {
            commitment: self.hash()?,
            previous: self.take()?,
            wraps: self.list(|r| {
                Ok(Wrap {
                    member: r.member()?,
                    enc: r.point()?,
                    ciphertext: r.take()?,
                })
            })?,
        })
    }
}

impl Public {
    /// The type byte.
    #[must_use]
    pub fn code(&self) -> u8 {
        match self {
            Self::Content => 0x01,
            Self::Created { .. } => 0x10,
            Self::MemberAdded { .. } => 0x11,
            Self::MemberKey { .. } => 0x12,
            Self::MemberRemoved { .. } => 0x13,
            Self::KeyChanged(_) => 0x14,
            Self::Redacted { .. } => 0x15,
            Self::Closed => 0x16,
            Self::Minor { code, .. } | Self::Unknown { code, .. } => *code,
        }
    }

    /// What people and logs call the type.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Created { .. } => "created",
            Self::MemberAdded { .. } => "member_added",
            Self::MemberKey { .. } => "member_key",
            Self::MemberRemoved { .. } => "member_removed",
            Self::KeyChanged(_) => "key_changed",
            Self::Redacted { .. } => "redacted",
            Self::Closed => "closed",
            Self::Minor { .. } | Self::Unknown { .. } => "unknown",
        }
    }

    /// Whether this duet can judge entries of that type.
    #[must_use]
    pub fn knows(code: u8) -> bool {
        !matches!(Self::parse(code, &[]), Ok(Self::Unknown { .. }))
    }

    pub(crate) fn parse(code: u8, bytes: &[u8]) -> Result<Self, BadPublic> {
        let mut r = Reader(bytes);
        let public = match code {
            0x01 => Self::Content,
            0x10 => Self::Created {
                signing: r.point()?,
                ecdh: r.point()?,
                commitment: r.hash()?,
                end: r.u64()?,
            },
            0x11 => Self::MemberAdded {
                member: r.member()?,
                invite: r.point()?,
            },
            0x12 => Self::MemberKey {
                signing: r.point()?,
                ecdh: r.point()?,
            },
            0x13 => Self::MemberRemoved {
                cancelled: r.list(Reader::member)?,
                removed: r.list(Reader::member)?,
                change: r.key_change()?,
            },
            0x14 => Self::KeyChanged(r.key_change()?),
            0x15 => Self::Redacted {
                target: EntryId {
                    member: r.member()?,
                    producer: ProducerId(r.take()?),
                    n: r.u64()?,
                },
                body_hash: r.hash()?,
            },
            0x16 => Self::Closed,
            0x02..=0x0f => {
                return Ok(Self::Minor {
                    code,
                    public: bytes.to_vec(),
                });
            },
            _ => {
                return Ok(Self::Unknown {
                    code,
                    public: bytes.to_vec(),
                });
            },
        };
        if r.0.is_empty() {
            Ok(public)
        } else {
            Err(BadPublic::Layout)
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Content | Self::Closed => {},
            Self::Created {
                signing,
                ecdh,
                commitment,
                end,
            } => {
                out.extend(signing.bytes());
                out.extend(ecdh.bytes());
                out.extend(commitment.0);
                out.extend(end.to_be_bytes());
            },
            Self::MemberAdded { member, invite } => {
                out.extend(member.0.to_be_bytes());
                out.extend(invite.bytes());
            },
            Self::MemberKey { signing, ecdh } => {
                out.extend(signing.bytes());
                out.extend(ecdh.bytes());
            },
            Self::MemberRemoved {
                cancelled,
                removed,
                change,
            } => {
                for list in [cancelled, removed] {
                    out.push(count(list.len()));
                    out.extend(list.iter().flat_map(|id| id.0.to_be_bytes()));
                }
                change.encode(&mut out);
            },
            Self::KeyChanged(change) => change.encode(&mut out),
            Self::Redacted { target, body_hash } => {
                out.extend(target.member.0.to_be_bytes());
                out.extend(target.producer.0);
                out.extend(target.n.to_be_bytes());
                out.extend(body_hash.0);
            },
            Self::Minor { public, .. } | Self::Unknown { public, .. } => out.extend(public),
        }
        out
    }
}

/// A list's count byte. No list gets near 255: a thread has at most
/// [`super::limits::MAX_MEMBERS`] members, and an entry that wrote a wrong
/// count would not parse.
fn count(len: usize) -> u8 {
    u8::try_from(len).unwrap_or(u8::MAX)
}

impl KeyChange {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend(self.commitment.0);
        out.extend(self.previous);
        out.push(count(self.wraps.len()));
        for wrap in &self.wraps {
            out.extend(wrap.member.0.to_be_bytes());
            out.extend(wrap.enc.bytes());
            out.extend(wrap.ciphertext);
        }
    }
}
