//! Sealing, opening and wrapping (`docs/threads-format.md`, "Hashes and
//! signature" and "Keys"). One fixed set of algorithms, nothing negotiated.

use anyhow::{Context, bail};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use duet_protocol::thread::{
    Hash, MemberId, Point, ThreadId,
    entry::{Envelope, Header, SIGNATURE_BYTES},
    label,
    limits::SEAL_OVERHEAD,
    public::{KeyChange, Wrap},
    wire::InviteRecord,
};
use hpke::{Deserializable, OpModeR, OpModeS, Serializable, single_shot_open, single_shot_seal};
use p256::{
    SecretKey,
    ecdsa::{Signature, SigningKey, signature::Signer},
    elliptic_curve::ops::Reduce,
};
use secrecy::zeroize::{Zeroize, Zeroizing};
use sha2::Sha256;

use super::secret::{Secret, random};

type Kem = hpke::kem::DhP256HkdfSha256;
type HpkeKdf = hpke::kdf::HkdfSha256;
type HpkeAead = hpke::aead::ChaCha20Poly1305;

const NONCE: usize = 24;

/// `KDF(ikm, purpose, context)`, for as many bytes as the caller takes.
fn derive<const N: usize>(
    ikm: &Secret,
    purpose: &str,
    thread: ThreadId,
    context: &[u8],
) -> anyhow::Result<Zeroizing<[u8; N]>> {
    let info = [&label(purpose), &thread.0[..], context].concat();
    let mut out = Zeroizing::new([0; N]);
    hkdf::Hkdf::<Sha256>::new(None, ikm.expose())
        .expand(&info, &mut *out)
        .map_err(|_| anyhow::anyhow!("could not derive a key"))?;
    Ok(out)
}

/// `nonce ‖ XChaCha20-Poly1305`, always with a fresh random nonce.
fn seal(key: &[u8; 32], ad: &[u8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut nonce = [0; NONCE];
    random(&mut nonce)?;
    seal_with(key, &nonce, ad, plaintext)
}

fn seal_with(
    key: &[u8; 32],
    nonce: &[u8; NONCE],
    ad: &[u8],
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let payload = Payload {
        msg: plaintext,
        aad: ad,
    };
    let sealed = XChaCha20Poly1305::new(key.into())
        .encrypt(&XNonce::from(*nonce), payload)
        .map_err(|_| anyhow::anyhow!("could not seal"))?;
    Ok([nonce, &sealed[..]].concat())
}

fn open(key: &[u8; 32], ad: &[u8], sealed: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let (nonce, ciphertext) = sealed.split_first_chunk::<NONCE>()?;
    let payload = Payload {
        msg: ciphertext,
        aad: ad,
    };
    XChaCha20Poly1305::new(key.into())
        .decrypt(&XNonce::from(*nonce), payload)
        .ok()
        .map(Zeroizing::new)
}

/// Thread key `K` with its number.
#[derive(Clone, Debug)]
pub(crate) struct ThreadKey {
    pub(crate) number: u32,
    pub(crate) secret: Secret,
}

impl ThreadKey {
    fn derive(&self, purpose: &str, thread: ThreadId) -> anyhow::Result<Zeroizing<[u8; 32]>> {
        derive(&self.secret, purpose, thread, &self.number.to_be_bytes())
    }

    /// What the log says of this key, so that everyone can check that they
    /// hold the same one.
    pub(crate) fn commitment(&self, thread: ThreadId) -> anyhow::Result<Hash> {
        Ok(Hash(*self.derive("commit", thread)?))
    }

    /// Seal the body of the entry that `header` begins.
    pub(crate) fn seal_body(&self, header: &Header, body: &[u8]) -> anyhow::Result<Vec<u8>> {
        seal(
            &*self.derive("body", header.thread)?,
            &header.body_ad(),
            body,
        )
    }

    pub(crate) fn open_body(&self, entry: &Envelope) -> Option<Zeroizing<Vec<u8>>> {
        let key = self.derive("body", entry.header.thread).ok()?;
        open(&key, &entry.header.body_ad(), entry.sealed())
    }

    /// Make the next key, wrapped for `members`, with this one sealed in it.
    pub(crate) fn change<'a>(
        &self,
        thread: ThreadId,
        members: impl Iterator<Item = (MemberId, &'a Point)>,
    ) -> anyhow::Result<KeyChange> {
        let next = Self {
            number: self.number.checked_add(1).context("no more thread keys")?,
            secret: Secret::random()?,
        };
        let previous = seal(
            &*next.derive("previous", thread)?,
            &previous_ad(thread, next.number),
            self.secret.expose(),
        )?;
        Ok(KeyChange {
            commitment: next.commitment(thread)?,
            previous: fixed(&previous)?,
            wraps: members
                .map(|(member, ecdh)| wrap(&next, thread, member, ecdh))
                .collect::<anyhow::Result<_>>()?,
        })
    }

    /// The key before this one, out of the change that made this one.
    pub(crate) fn previous(&self, thread: ThreadId, change: &KeyChange) -> anyhow::Result<Self> {
        let ad = previous_ad(thread, self.number);
        let secret = open(&*self.derive("previous", thread)?, &ad, &change.previous)
            .and_then(|bytes| Secret::from_slice(&bytes))
            .context("the previous thread key does not open")?;
        Ok(Self {
            number: self.number.saturating_sub(1),
            secret,
        })
    }
}

fn previous_ad(thread: ThreadId, number: u32) -> Vec<u8> {
    [&label("previous"), &thread.0[..], &number.to_be_bytes()].concat()
}

fn wrap_info(thread: ThreadId, number: u32, member: MemberId) -> Vec<u8> {
    [
        &label("wrap"),
        &thread.0[..],
        &number.to_be_bytes(),
        &member.0.to_be_bytes(),
    ]
    .concat()
}

/// HPKE in base mode. `single_shot_seal` panics if the system has no
/// randomness, which it had a moment ago, for the key that is wrapped here.
fn wrap(key: &ThreadKey, thread: ThreadId, member: MemberId, ecdh: &Point) -> anyhow::Result<Wrap> {
    let to = <Kem as hpke::Kem>::PublicKey::from_bytes(ecdh.bytes())
        .map_err(|_| anyhow::anyhow!("{member} has no valid key"))?;
    let (enc, ciphertext) = single_shot_seal::<HpkeAead, HpkeKdf, Kem>(
        &OpModeS::Base,
        &to,
        &wrap_info(thread, key.number, member),
        key.secret.expose(),
        b"",
    )
    .map_err(|_| anyhow::anyhow!("could not wrap the thread key for {member}"))?;
    Ok(Wrap {
        member,
        enc: Point::parse(&enc.to_bytes()).context("not a valid point")?,
        ciphertext: fixed(&ciphertext)?,
    })
}

fn fixed<const N: usize>(bytes: &[u8]) -> anyhow::Result<[u8; N]> {
    bytes.try_into().context("sealed to an unexpected size")
}

/// A member's own two key pairs in one thread.
#[derive(Clone, Debug)]
pub(crate) struct MemberKeys {
    pub(crate) signing: Secret,
    pub(crate) ecdh: Secret,
}

impl MemberKeys {
    pub(crate) fn random() -> anyhow::Result<Self> {
        Ok(Self {
            signing: random_scalar()?,
            ecdh: random_scalar()?,
        })
    }

    pub(crate) fn signing_point(&self) -> anyhow::Result<Point> {
        public_point(&self.signing)
    }

    pub(crate) fn ecdh_point(&self) -> anyhow::Result<Point> {
        public_point(&self.ecdh)
    }

    /// The new thread key that `change` wraps for `me`.
    pub(crate) fn unwrap_key(
        &self,
        thread: ThreadId,
        me: MemberId,
        number: u32,
        change: &KeyChange,
    ) -> anyhow::Result<ThreadKey> {
        let wrap = change
            .wraps
            .iter()
            .find(|wrap| wrap.member == me)
            .context("the key change has no key for this machine")?;
        let bad = |_| anyhow::anyhow!("the new thread key does not open");
        let mut plain = single_shot_open::<HpkeAead, HpkeKdf, Kem>(
            &OpModeR::Base,
            &<Kem as hpke::Kem>::PrivateKey::from_bytes(self.ecdh.expose()).map_err(bad)?,
            &<Kem as hpke::Kem>::EncappedKey::from_bytes(wrap.enc.bytes()).map_err(bad)?,
            &wrap_info(thread, number, me),
            &wrap.ciphertext,
            b"",
        )
        .map_err(bad)?;
        let secret = Secret::from_slice(&plain);
        plain.zeroize();
        Ok(ThreadKey {
            number,
            secret: secret.context("the new thread key has the wrong size")?,
        })
    }
}

fn random_scalar() -> anyhow::Result<Secret> {
    loop {
        let secret = Secret::random()?;
        // Out of the curve's range about once in 2^32 tries.
        if SecretKey::from_slice(secret.expose()).is_ok() {
            return Ok(secret);
        }
    }
}

fn public_point(secret: &Secret) -> anyhow::Result<Point> {
    let key = SigningKey::from_slice(secret.expose()).context("not a valid private key")?;
    Point::of(key.verifying_key()).context("not a valid private key")
}

/// Sign with ECDSA-SHA256, the nonce from RFC 6979.
pub(crate) fn sign(key: &Secret, message: &[u8]) -> anyhow::Result<[u8; SIGNATURE_BYTES]> {
    let key = SigningKey::from_slice(key.expose()).context("not a valid private key")?;
    let signature: Signature = key.try_sign(message)?;
    Ok(signature.to_bytes().into())
}

/// What an invite secret `S` gives, by purpose.
pub(crate) struct Invite {
    secret: Secret,
    thread: ThreadId,
}

impl Invite {
    pub(crate) fn new(thread: ThreadId, secret: Secret) -> Self {
        Self { secret, thread }
    }

    pub(crate) fn secret(&self) -> &Secret {
        &self.secret
    }

    pub(crate) fn admission_token(&self) -> anyhow::Result<Secret> {
        let token = derive::<32>(&self.secret, "invite-token", self.thread, &[])?;
        Ok(Secret::new(&token))
    }

    /// 48 bytes modulo the group order, which leaves no bias that matters.
    pub(crate) fn signing_key(&self) -> anyhow::Result<Secret> {
        let wide = derive::<48>(&self.secret, "invite-sign", self.thread, &[])?;
        let (high, low) = wide.split_at(16);
        let mut bytes = Zeroizing::new([[0; 32]; 2]);
        bytes[0][16..].copy_from_slice(high);
        bytes[1].copy_from_slice(low);
        // high * 2^256 + low, all modulo the group order.
        let half = p256::Scalar::from(1_u64 << 32).square().square();
        let [high, low] = [&bytes[0], &bytes[1]]
            .map(|part| <p256::Scalar as Reduce<p256::FieldBytes>>::reduce(&(*part).into()));
        let scalar = high * half.square() + low;
        let bytes = Zeroizing::new(<[u8; 32]>::from(scalar.to_bytes()));
        if *bytes == [0; 32] {
            bail!("the invite's signing key is zero");
        }
        Ok(Secret::new(&bytes))
    }

    pub(crate) fn public_key(&self) -> anyhow::Result<Point> {
        public_point(&self.signing_key()?)
    }

    fn wrapping_key(&self) -> anyhow::Result<Zeroizing<[u8; 32]>> {
        derive(&self.secret, "invite-wrap", self.thread, &[])
    }

    fn ad(&self, member: MemberId, key: u32) -> Vec<u8> {
        [
            &label("invite-wrap"),
            &self.thread.0[..],
            &member.0.to_be_bytes(),
            &key.to_be_bytes(),
        ]
        .concat()
    }

    /// The record that the server keeps for whoever joins with this invite.
    pub(crate) fn record(
        &self,
        member: MemberId,
        expiry: u64,
        key: &ThreadKey,
    ) -> anyhow::Result<InviteRecord> {
        let sealed = seal(
            &*self.wrapping_key()?,
            &self.ad(member, key.number),
            key.secret.expose(),
        )?;
        Ok(InviteRecord {
            member,
            token_hash: duet_protocol::thread::invite_token_hash(self.admission_token()?.expose()),
            expiry,
            key: key.number,
            sealed_key: fixed::<{ 32 + SEAL_OVERHEAD }>(&sealed)?,
        })
    }

    /// The thread key in the record. The caller checks it against the log.
    pub(crate) fn open_record(&self, record: &InviteRecord) -> anyhow::Result<ThreadKey> {
        let ad = self.ad(record.member, record.key);
        let secret = open(&*self.wrapping_key()?, &ad, &record.sealed_key)
            .and_then(|bytes| Secret::from_slice(&bytes))
            .context("the key that came with the invite does not open")?;
        Ok(ThreadKey {
            number: record.key,
            secret,
        })
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a test that cannot go on has failed")]
#[path = "tests/crypto.rs"]
mod tests;
