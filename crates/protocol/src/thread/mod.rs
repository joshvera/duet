//! Shared threads: the log that several people's agents record to.
//!
//! `docs/threads-format.md` fixes every byte of an entry and every rule that
//! makes one valid. The server and every member's machine judge entries with
//! the one implementation here ([`state::State`]), because two that disagreed
//! would stop a thread for good. Sealing, opening and private keys stay in
//! the CLI.

/// Fixed-size bytes shown, read and sent as lowercase hex.
macro_rules! hex_bytes {
    ($(#[$doc:meta])* $name:ident, $size:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; $size]);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&hex::encode(self.0))
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }

        impl FromStr for $name {
            type Err = NotHex;

            fn from_str(text: &str) -> Result<Self, NotHex> {
                let mut bytes = [0; $size];
                hex::decode_to_slice(text, &mut bytes).map_err(|_| NotHex($size * 2))?;
                Ok(Self(bytes))
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
                to.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
                String::deserialize(from)?.parse().map_err(D::Error::custom)
            }
        }
    };
}

pub mod address;
pub mod body;
pub mod entry;
pub mod limits;
pub mod public;
pub mod state;
pub mod turn;
pub mod wire;

use std::str::FromStr;

use p256::ecdsa::VerifyingKey;
use serde::{Deserialize, Serialize, de::Error as _};
use sha2::{Digest, Sha256};

/// The one version of the format there is.
pub const FORMAT_VERSION: u8 = 1;

/// `L(p)`: what every hash, signature, derivation and associated data of the
/// format starts with.
#[must_use]
pub fn label(purpose: &str) -> Vec<u8> {
    let mut label = b"duet/thread/v1/".to_vec();
    label.extend(purpose.as_bytes());
    label.push(0);
    label
}

/// `H(L(purpose) ‖ parts)`.
pub(crate) fn hash(purpose: &str, parts: &[&[u8]]) -> Hash {
    let mut hasher = Sha256::new_with_prefix(label(purpose));
    for part in parts {
        hasher.update(part);
    }
    Hash(hasher.finalize().into())
}

/// Text that is not the hex of a fixed number of bytes.
#[derive(Debug, thiserror::Error)]
#[error("expected {0} hex digits")]
pub struct NotHex(usize);

hex_bytes!(
    /// `T`: which thread. Never a credential.
    ThreadId,
    16
);
hex_bytes!(
    /// One harness session or script of a member. It names a producer only
    /// together with that member's id.
    ProducerId,
    16
);
hex_bytes!(
    /// A SHA-256 hash of the format, or a commitment to a key.
    Hash,
    32
);

impl Hash {
    pub const ZERO: Self = Self([0; 32]);

    /// Equality in constant time, for the hash of a token.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        let differ = self
            .0
            .iter()
            .zip(other.0)
            .fold(0, |acc, (a, b)| acc | (a ^ b));
        differ == 0
    }
}

/// Which member of a thread. Ids are never used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemberId(pub u16);

impl MemberId {
    /// The creator, for the life of the thread.
    pub const OWNER: Self = Self(1);
}

impl std::fmt::Display for MemberId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "m{}", self.0)
    }
}

impl FromStr for MemberId {
    type Err = std::num::ParseIntError;

    /// `m2` or `2`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.strip_prefix('m').unwrap_or(text).parse().map(Self)
    }
}

/// Bytes of a [`Point`].
pub const POINT_BYTES: usize = 65;

/// A public key: `0x04 ‖ x ‖ y`, on the curve, both coordinates below the
/// prime. No other form exists here, compressed ones included.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Point([u8; POINT_BYTES]);

impl Point {
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let bytes: [u8; POINT_BYTES] = bytes.try_into().ok()?;
        // `from_sec1_bytes` also takes compressed points, so look first.
        if bytes[0] != 4 {
            return None;
        }
        VerifyingKey::from_sec1_bytes(&bytes).ok()?;
        Some(Self(bytes))
    }

    #[must_use]
    pub fn of(key: &VerifyingKey) -> Option<Self> {
        Self::parse(key.to_sec1_point(false).as_bytes())
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8; POINT_BYTES] {
        &self.0
    }

    /// Whether `signature` by this key covers `message`.
    pub(crate) fn verifies(&self, message: &[u8], signature: &[u8; 64]) -> bool {
        use p256::ecdsa::{Signature, signature::Verifier};
        let Ok(key) = VerifyingKey::from_sec1_bytes(&self.0) else {
            return false;
        };
        Signature::from_slice(signature).is_ok_and(|s| key.verify(message, &s).is_ok())
    }
}

impl std::fmt::Debug for Point {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Point({})", hex::encode(self.0))
    }
}

/// What a person compares over another channel: a hash over both of a
/// member's keys, since the ECDH key is the one that receives thread keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint(pub Hash);

impl Fingerprint {
    #[must_use]
    pub fn of(thread: ThreadId, member: MemberId, signing: &Point, ecdh: &Point) -> Self {
        Self(hash(
            "fingerprint",
            &[&thread.0, &member.0.to_be_bytes(), &signing.0, &ecdh.0],
        ))
    }
}

impl std::fmt::Display for Fingerprint {
    /// The first 16 bytes, as eight groups of four digits, and never less.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let groups: Vec<String> = self.0.0[..16].chunks(2).map(hex::encode).collect();
        f.write_str(&groups.join(" "))
    }
}

/// What the server keeps of an invite's admission token.
#[must_use]
pub fn invite_token_hash(admission_token: &[u8; 32]) -> Hash {
    hash("invite-token-hash", &[admission_token])
}

/// What a member signs, with ECDSA-SHA256, to be given an access token.
#[must_use]
pub fn challenge(
    thread: ThreadId,
    member: MemberId,
    server: &address::ServerName,
    nonce: &[u8; 32],
) -> Vec<u8> {
    let server = server.to_string();
    let mut signed = label("challenge");
    signed.extend(thread.0);
    signed.extend(member.0.to_be_bytes());
    // A server name is at most 260 bytes.
    signed.extend((server.len() as u16).to_be_bytes());
    signed.extend(server.as_bytes());
    signed.extend(nonce);
    signed
}

/// Whether `signature` by `key` answers a [`challenge`].
#[must_use]
pub fn answers_challenge(key: &Point, challenge: &[u8], signature: &[u8; 64]) -> bool {
    key.verifies(challenge, signature)
}

#[cfg(test)]
mod tests;
