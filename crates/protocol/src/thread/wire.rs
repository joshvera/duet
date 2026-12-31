//! What a member's machine and the thread server say to each other.
//!
//! A joiner uses two plain requests, since its admission token is good for
//! no more. Members use one WebSocket, in JSON.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    Hash, MemberId,
    address::ServerName,
    limits::SEAL_OVERHEAD,
    turn::{Claim, ClaimAnswer, ClaimId, SessionId, Turn},
};

/// The base path of every request. A thread's own are below its id.
pub const BASE_PATH: &str = "/threads";

/// The format versions a side can use, as `min-max`. Sent with every request
/// and every answer, so that nothing else is said first.
pub const VERSIONS_HEADER: &str = "duet-thread-versions";

/// The address the client dialled, which must be a name the server was
/// started with. Never the request's `Host`.
pub const SERVER_HEADER: &str = "duet-thread-server";

/// The most bytes of one WebSocket message: a full batch in base64, and room
/// for the JSON around it.
pub const MAX_MESSAGE: usize = 1_600_000;

/// The format versions one side can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Versions {
    pub min: u8,
    pub max: u8,
}

/// Which side has to be updated before the two can talk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outdated {
    Client,
    Server,
}

impl Versions {
    pub const OURS: Self = Self {
        min: super::FORMAT_VERSION,
        max: super::FORMAT_VERSION,
    };

    /// Whether a client and a server have a version in common.
    pub fn agree(client: Self, server: Self) -> Result<u8, Outdated> {
        if client.max < server.min {
            Err(Outdated::Client)
        } else if server.max < client.min {
            Err(Outdated::Server)
        } else {
            Ok(client.max.min(server.max))
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (min, max) = text.split_once('-')?;
        let versions = Self {
            min: min.parse().ok()?,
            max: max.parse().ok()?,
        };
        (versions.min <= versions.max).then_some(versions)
    }
}

impl std::fmt::Display for Versions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.min, self.max)
    }
}

/// Bytes, as base64.
#[derive(Clone, PartialEq, Eq)]
pub struct Blob(pub Vec<u8>);

impl std::fmt::Debug for Blob {
    /// Never the bytes: they can hold the nonce of a body that was erased.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Blob({} bytes)", self.0.len())
    }
}

impl Serialize for Blob {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        to.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let text = String::deserialize(from)?;
        STANDARD
            .decode(text)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// The invite's copy of a thread key. Not an entry, since it must be deleted,
/// and not signed: the joiner checks the key against its commitment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteRecord {
    pub member: MemberId,
    pub token_hash: Hash,
    /// In Unix seconds.
    pub expiry: u64,
    pub key: u32,
    pub sealed_key: [u8; 32 + SEAL_OVERHEAD],
}

impl InviteRecord {
    pub const BYTES: usize = 2 + 32 + 8 + 4 + 32 + SEAL_OVERHEAD;

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::BYTES);
        out.extend(self.member.0.to_be_bytes());
        out.extend(self.token_hash.0);
        out.extend(self.expiry.to_be_bytes());
        out.extend(self.key.to_be_bytes());
        out.extend(self.sealed_key);
        out
    }

    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (member, rest) = bytes.split_first_chunk()?;
        let (token_hash, rest) = rest.split_first_chunk()?;
        let (expiry, rest) = rest.split_first_chunk()?;
        let (key, rest) = rest.split_first_chunk()?;
        Some(Self {
            member: MemberId(u16::from_be_bytes(*member)),
            token_hash: Hash(*token_hash),
            expiry: u64::from_be_bytes(*expiry),
            key: u32::from_be_bytes(*key),
            sealed_key: rest.try_into().ok()?,
        })
    }
}

/// Why the server did not do something. Its message is for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub code: ProblemCode,
    pub message: String,
    /// Seconds after which to try again, when that can help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemCode {
    /// The two sides have no format version in common.
    Version,
    /// A server that was not started with the name it was dialled by.
    WrongServer,
    /// A token or signature that is not, or no longer, good.
    Unauthorized,
    /// There is no such thread here, or no longer.
    NoThread,
    /// The thread has ended.
    Ended,
    /// The entry breaks a rule of the format.
    Invalid,
    /// Another entry has this member, producer and `n`.
    Conflict,
    /// An entry that should have a body came without one.
    BodyMissing,
    /// A type this server does not know.
    UnknownType,
    /// A quota is used up. Trying again does not help by itself.
    Full,
    /// Too much at once: try again later.
    TooFast,
    /// The request makes no sense.
    BadRequest,
    /// The server failed.
    Server,
    #[serde(other)]
    Other,
}

/// `POST /threads`, with a creation token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateRequest {
    pub entry: Blob,
}

/// `POST /threads/{T}/challenge`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChallengeRequest {
    pub member: MemberId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChallengeReply {
    pub nonce: Hash,
}

/// `POST /threads/{T}/access`: the answer to a challenge.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccessRequest {
    pub member: MemberId,
    /// The address the client dialled, which the signature covers.
    pub server: ServerName,
    pub nonce: Hash,
    pub signature: Blob,
}

/// Its token is a credential: `Debug` never shows it.
#[derive(Clone, Serialize, Deserialize)]
pub struct AccessReply {
    pub token: String,
    /// Seconds it is good for.
    pub expires_in: u64,
}

impl std::fmt::Debug for AccessReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AccessReply(for {} s)", self.expires_in)
    }
}

/// `GET /threads/{T}/join?after=SEQ`, with the admission token: the log as it
/// was when the token was first used, without bodies.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinLog {
    pub entries: Vec<Blob>,
    /// The last `seq` this token is shown.
    pub until: u64,
}

/// `POST /threads/{T}/join`, with the admission token, which this ends.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub entry: Blob,
}

/// What became of an entry that was sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Its entry hash.
    pub entry: Hash,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Stored {
        seq: u64,
    },
    /// It was there already, and nothing changed.
    Duplicate {
        seq: u64,
    },
    Refused {
        problem: Problem,
    },
}

/// An entry as the server gives it out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivered {
    pub seq: u64,
    pub entry: Blob,
    /// When it arrived, by the server's clock, in Unix seconds.
    pub at: u64,
    /// It belongs to a turn that was already over when it arrived.
    pub late: bool,
}

/// From a member's machine.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Always the first: the newest entry this machine has.
    Hello {
        seq: u64,
        log: Hash,
    },
    Append {
        entries: Vec<Blob>,
    },
    /// `member_added` and its record, both stored or neither.
    Invite {
        entry: Blob,
        record: Blob,
    },
    /// The thread key from the invite record is on this machine's disk, so
    /// the server can delete the record.
    RecordOpened,
    Claim(Claim),
    /// Nobody waits for this claim any more.
    Withdraw {
        claim: ClaimId,
    },
    /// The work of a claim is over.
    Release {
        claim: ClaimId,
        turn: u64,
    },
    /// The work of a turn goes on.
    Renew {
        session: SessionId,
        turn: u64,
    },
    /// End this turn without starting another.
    Stop {
        turn: u64,
    },
    /// Owner only: delete the server's copy.
    DeleteThread,
}

/// From the server.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// The answer to `Hello`.
    Welcome {
        /// The server's newest `seq`.
        seq: u64,
        /// The server's log hash at the lower of both sides' newest `seq`.
        log: Hash,
        /// The invite's copy of the thread key, only for the member it was
        /// made for, until `RecordOpened`.
        record: Option<Blob>,
        /// How much of the thread's quota is used, in percent.
        used: u8,
    },
    Entries {
        entries: Vec<Delivered>,
    },
    Receipts {
        receipts: Vec<Receipt>,
        used: u8,
    },
    /// The turn, on connecting and whenever it changes.
    Turn {
        turn: Turn,
    },
    Claimed {
        claim: ClaimId,
        answer: ClaimAnswer,
    },
    /// Whether the turn is still that session's.
    Renewed {
        turn: u64,
        held: bool,
    },
    /// Whether it ended that turn, which it does not when the turn had
    /// already moved on.
    Stopped {
        turn: u64,
        ended: bool,
    },
    Deleted,
    /// The last message of a connection.
    Goodbye {
        problem: Problem,
    },
}

/// Read a message, or say what was wrong with it without quoting it: it may
/// hold ciphertext that must not reach a log.
pub fn read<T: DeserializeOwned>(text: &str) -> Result<T, UnreadableMessage> {
    serde_json::from_str(text).map_err(|error| UnreadableMessage {
        line: error.line(),
        column: error.column(),
    })
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("a message that does not parse, at line {line}, column {column}")]
pub struct UnreadableMessage {
    line: usize,
    column: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_side_to_update_is_the_one_that_is_behind() {
        let range = |min, max| Versions { min, max };
        assert_eq!(Versions::agree(range(1, 2), range(1, 3)), Ok(2));
        assert_eq!(
            Versions::agree(range(1, 1), range(2, 3)),
            Err(Outdated::Client)
        );
        assert_eq!(
            Versions::agree(range(2, 2), range(1, 1)),
            Err(Outdated::Server)
        );
        assert_eq!(Versions::parse("1-2"), Some(range(1, 2)));
        for text in ["", "1", "2-1", "1-", "a-b", "1-256"] {
            assert_eq!(Versions::parse(text), None, "{text}");
        }
        assert_eq!(
            Versions::parse(&Versions::OURS.to_string()),
            Some(Versions::OURS)
        );
    }

    #[test]
    fn an_invite_record_has_the_printed_layout() {
        let record = InviteRecord {
            member: MemberId(2),
            token_hash: Hash([7; 32]),
            expiry: 1_800_000_000,
            key: 1,
            sealed_key: [9; 72],
        };
        let bytes = record.encode();
        assert_eq!(bytes.len(), InviteRecord::BYTES);
        assert_eq!(bytes[34..46], [0, 0, 0, 0, 0x6b, 0x49, 0xd2, 0, 0, 0, 0, 1]);
        assert_eq!(InviteRecord::parse(&bytes), Some(record));
        assert_eq!(InviteRecord::parse(&bytes[1..]), None);
        assert_eq!(InviteRecord::parse(&[bytes, vec![0]].concat()), None);
    }

    #[test]
    fn an_unreadable_message_is_never_quoted() {
        let text = r#"{"type":"append","entries":["c2VjcmV0!"]}"#;
        let Err(error) = read::<ClientMessage>(text) else {
            panic!("parsed");
        };
        assert!(!error.to_string().contains("c2Vj"), "{error}");
    }
}
