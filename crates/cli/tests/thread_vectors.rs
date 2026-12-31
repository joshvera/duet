//! The test vectors printed in docs/threads-vectors.md, through the crates
//! themselves and none of duet's own code: they show that the crates and the
//! text agree. duet's types are held to the same vectors in their own tests.

#![expect(clippy::unwrap_used, reason = "a test that cannot go on has failed")]

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use hpke::{Deserializable, OpModeR, Serializable, single_shot_open};
use p256::{
    ecdsa::{
        Signature, SigningKey, VerifyingKey,
        signature::{Signer, Verifier},
    },
    elliptic_curve::sec1::ToSec1Point,
};
use sha2::{Digest, Sha256};

#[path = "common/vectors.rs"]
mod vectors;

use vectors::printed;

type Kem = hpke::kem::DhP256HkdfSha256;
type Kdf = hpke::kdf::HkdfSha256;
type HpkeAead = hpke::aead::ChaCha20Poly1305;

fn secret(name: &str) -> [u8; 32] {
    Sha256::digest(format!("duet thread test vector: {name}")).into()
}

fn label(purpose: &str) -> Vec<u8> {
    [b"duet/thread/v1/", purpose.as_bytes(), &[0]].concat()
}

fn hash(purpose: &str, parts: &[&[u8]]) -> [u8; 32] {
    Sha256::digest([label(purpose), parts.concat()].concat()).into()
}

fn kdf<const N: usize>(ikm: &[u8], purpose: &str, thread: &[u8], context: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    hkdf::Hkdf::<Sha256>::new(None, ikm)
        .expand(&[&label(purpose), thread, context].concat(), &mut out)
        .unwrap();
    out
}

fn seal(key: &[u8; 32], nonce: &[u8], aad: &[u8], msg: &[u8]) -> Vec<u8> {
    let sealed = XChaCha20Poly1305::new(key.into())
        .encrypt(&XNonce::try_from(nonce).unwrap(), Payload { msg, aad })
        .unwrap();
    [nonce, &sealed].concat()
}

fn point(key: &[u8; 32]) -> Vec<u8> {
    let key = p256::SecretKey::from_slice(key).unwrap();
    key.public_key().to_sec1_point(false).as_bytes().to_vec()
}

/// `KDF48` modulo the group order, by schoolbook subtraction, so that no
/// curve crate's own reduction is trusted here.
fn reduce(wide: &[u8; 48]) -> [u8; 32] {
    let order =
        hex::decode("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551").unwrap();
    let mut rest = [0u8; 33];
    for bit in wide
        .iter()
        .flat_map(|b| (0..8).rev().map(move |i| b >> i & 1))
    {
        let mut carry = bit;
        for byte in rest.iter_mut().rev() {
            let shifted = u16::from(*byte) << 1 | u16::from(carry);
            *byte = shifted as u8;
            carry = (shifted >> 8) as u8;
        }
        if rest[0] > 0 || rest[1..] >= order[..] {
            let mut borrow = 0i16;
            for i in (0..33).rev() {
                let less = if i == 0 { 0 } else { i16::from(order[i - 1]) };
                let diff = i16::from(rest[i]) - less - borrow;
                borrow = i16::from(diff < 0);
                rest[i] = diff.rem_euclid(256) as u8;
            }
        }
    }
    rest[1..].try_into().unwrap()
}

/// HPKE base mode by hand (RFC 9180, 4.1 and 5.1), with a chosen ephemeral
/// key, which the `hpke` crate has no way to take: gives `enc ‖ ciphertext`.
fn hpke_seal(ephemeral: &[u8; 32], to: &[u8], info: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let extract = |salt: &[u8], suite: &[u8], name: &str, ikm: &[u8]| -> Vec<u8> {
        let ikm = [b"HPKE-v1", suite, name.as_bytes(), ikm].concat();
        hkdf::Hkdf::<Sha256>::extract(Some(salt), &ikm).0.to_vec()
    };
    let expand = |prk: &[u8], suite: &[u8], name: &str, info: &[u8], len: u16| -> Vec<u8> {
        let info = [
            &len.to_be_bytes(),
            &b"HPKE-v1"[..],
            suite,
            name.as_bytes(),
            info,
        ]
        .concat();
        let mut out = vec![0; len.into()];
        hkdf::Hkdf::<Sha256>::from_prk(prk)
            .unwrap()
            .expand(&info, &mut out)
            .unwrap();
        out
    };
    let scalar = *p256::SecretKey::from_slice(ephemeral)
        .unwrap()
        .to_nonzero_scalar();
    let receiver = p256::PublicKey::from_sec1_bytes(to)
        .unwrap()
        .to_projective();
    let shared = (receiver * scalar).to_affine().to_sec1_point(false);
    let enc = point(ephemeral);
    let kem = b"KEM\x00\x10";
    let eae = extract(b"", kem, "eae_prk", shared.x().unwrap());
    let secret = expand(&eae, kem, "shared_secret", &[&enc, to].concat(), 32);
    let suite = b"HPKE\x00\x10\x00\x01\x00\x03";
    let context = [
        vec![0],
        extract(b"", suite, "psk_id_hash", b""),
        extract(b"", suite, "info_hash", info),
    ]
    .concat();
    let prk = extract(&secret, suite, "secret", b"");
    let key = expand(&prk, suite, "key", &context, 32);
    let nonce = expand(&prk, suite, "base_nonce", &context, 12);
    let sealed = chacha20poly1305::ChaCha20Poly1305::new_from_slice(&key)
        .unwrap()
        .encrypt(
            &chacha20poly1305::Nonce::try_from(&nonce[..]).unwrap(),
            plaintext,
        )
        .unwrap();
    [enc, sealed].concat()
}

#[test]
fn the_named_values_follow_from_their_names() {
    let (values, _) = printed();
    let is = |name: &str, bytes: &[u8]| assert_eq!(values[name], hex::encode(bytes), "{name}");
    let thread = &secret("thread id")[..16];
    is("thread id", thread);
    for name in [
        "thread key 1",
        "thread key 2",
        "thread key 3",
        "invite secret",
        "member 1 signing key",
        "member 1 ecdh key",
        "member 2 signing key",
        "member 2 ecdh key",
        "challenge nonce",
    ] {
        is(name, &secret(name));
    }
    is(
        "H(L(\"sealed\")), the body hash of an entry without a body",
        &hash("sealed", &[]),
    );

    let invite = secret("invite secret");
    let token: [u8; 32] = kdf(&invite, "invite-token", thread, &[]);
    is("admission token", &token);
    is("token hash", &hash("invite-token-hash", &[&token]));
    is(
        "invite signing key",
        &reduce(&kdf(&invite, "invite-sign", thread, &[])),
    );
    let wrapping: [u8; 32] = kdf(&invite, "invite-wrap", thread, &[]);
    is("invite wrapping key", &wrapping);
    is(
        "sealed key in the invite record, for member 2 and key 1",
        &seal(
            &wrapping,
            &secret("nonce invite")[..24],
            &[&label("invite-wrap"), thread, &[0, 2], &[0, 0, 0, 1]].concat(),
            &secret("thread key 1"),
        ),
    );

    for number in 1..=3u32 {
        let key = secret(&format!("thread key {number}"));
        let derive = |purpose| kdf::<32>(&key, purpose, thread, &number.to_be_bytes());
        is(&format!("commitment to key {number}"), &derive("commit"));
        if number < 3 {
            is(&format!("body key {number}"), &derive("body"));
        }
        if number > 1 {
            is(
                &format!("key that seals the previous key, in key {number}"),
                &derive("previous"),
            );
        }
    }

    let signing = secret("member 2 signing key");
    let fingerprint = hash(
        "fingerprint",
        &[
            thread,
            &[0, 2],
            &point(&signing),
            &point(&secret("member 2 ecdh key")),
        ],
    );
    is("fingerprint of member 2", &fingerprint);
    let shown: Vec<String> = fingerprint[..16].chunks(2).map(hex::encode).collect();
    assert_eq!(values["the same, as shown to a person"], shown.join(" "));

    let server = b"threads.example:443";
    let challenge = [
        &label("challenge"),
        thread,
        &[0, 2, 0, server.len() as u8],
        server,
        &secret("challenge nonce"),
    ]
    .concat();
    let signature: Signature = SigningKey::from_slice(&signing).unwrap().sign(&challenge);
    is(
        "its signature by member 2, for threads.example:443",
        &signature.to_bytes(),
    );
    is("log hash 0", &hash("log", &[thread]));
}

#[test]
fn the_entries_are_signed_sealed_and_chained_as_printed() {
    let (values, entries) = printed();
    assert_eq!(entries.len(), 7);
    let thread = hex::decode(&values["thread id"]).unwrap();
    let mut log: [u8; 32] = hash("log", &[&thread]);
    let signers = [
        "member 1 signing key",
        "member 1 signing key",
        "invite signing key",
        "member 1 signing key",
        "member 2 signing key",
        "member 2 signing key",
        "member 1 signing key",
    ];
    let producers = [1, 1, 2, 1, 3, 2, 1];
    for (i, entry) in entries.iter().enumerate() {
        let seq = i + 1;
        let (unhashed, body_hash) = entry.header.split_at(entry.header.len() - 32);
        assert_eq!(hash("sealed", &[&entry.sealed]), body_hash, "entry {seq}");
        assert_eq!(
            hash("entry", &[&entry.header]),
            entry.hash[..],
            "entry {seq}"
        );
        assert_eq!(unhashed[84..116], log, "seen_log of entry {seq}");
        assert_eq!(
            unhashed[20..36],
            secret(&format!("producer {}", producers[i]))[..16],
            "producer of entry {seq}"
        );
        log = hash(
            "log",
            &[&thread, &(seq as u64).to_be_bytes(), &log, &entry.hash],
        );
        assert_eq!(log, entry.log[..], "log hash {seq}");

        let key = SigningKey::from_slice(&hex::decode(&values[signers[i]]).unwrap()).unwrap();
        let signed = [label("entry"), entry.header.clone()].concat();
        let signature: Signature = key.sign(&signed);
        assert_eq!(signature.to_bytes()[..], entry.signature[..], "entry {seq}");
        VerifyingKey::from(&key)
            .verify(&signed, &signature)
            .unwrap();

        let Some(plaintext) = &entry.plaintext else {
            assert!(entry.sealed.is_empty(), "entry {seq}");
            continue;
        };
        let number = &unhashed[116..120];
        let nonce = [
            "nonce created",
            "nonce member_added",
            "",
            "",
            "nonce content",
        ][i];
        let ad = [label("body"), unhashed.to_vec()].concat();
        let thread_key = secret(&format!("thread key {}", number[3]));
        let body_key = kdf(&thread_key, "body", &thread, number);
        assert_eq!(
            seal(&body_key, &secret(nonce)[..24], &ad, plaintext.as_bytes()),
            entry.sealed,
            "entry {seq}"
        );
        let opened = XChaCha20Poly1305::new(&body_key.into())
            .decrypt(
                &XNonce::try_from(&entry.sealed[..24]).unwrap(),
                Payload {
                    msg: &entry.sealed[24..],
                    aad: &ad,
                },
            )
            .unwrap();
        assert_eq!(opened, plaintext.as_bytes(), "entry {seq}");
    }
}

#[test]
fn the_key_changes_open_for_every_member_they_name() {
    let (values, entries) = printed();
    let thread = hex::decode(&values["thread id"]).unwrap();
    for (seq, lists, new, members) in [(4, 0, 2u32, &[1u16, 2][..]), (7, 4, 3, &[1][..])] {
        let header = &entries[seq - 1].header;
        let change = &header[130 + lists..header.len() - 32];
        let new_key = secret(&format!("thread key {new}"));
        let number = new.to_be_bytes();
        assert_eq!(
            change[..32],
            kdf::<32>(&new_key, "commit", &thread, &number)
        );
        assert_eq!(
            change[32..104],
            seal(
                &kdf(&new_key, "previous", &thread, &number),
                &secret(&format!("nonce previous {new}"))[..24],
                &[&label("previous"), &thread[..], &number].concat(),
                &secret(&format!("thread key {}", new - 1)),
            )
        );
        assert_eq!(usize::from(change[104]), members.len());
        let wraps: Vec<&[u8]> = change[105..].chunks(115).collect();
        assert_eq!(wraps.len(), members.len());
        for (wrap, member) in wraps.iter().zip(members) {
            assert_eq!(wrap[..2], member.to_be_bytes());
            let ecdh = secret(&format!("member {member} ecdh key"));
            let info = [&label("wrap"), &thread[..], &number, &member.to_be_bytes()].concat();
            let opened = single_shot_open::<HpkeAead, Kdf, Kem>(
                &OpModeR::Base,
                &<Kem as hpke::Kem>::PrivateKey::from_bytes(&ecdh).unwrap(),
                &<Kem as hpke::Kem>::EncappedKey::from_bytes(&wrap[2..67]).unwrap(),
                &info,
                &wrap[67..],
                b"",
            )
            .unwrap();
            assert_eq!(opened, new_key, "key {new} for member {member}");
            let ephemeral = secret(&format!("ephemeral key {new} member {member}"));
            assert_eq!(
                hpke_seal(&ephemeral, &point(&ecdh), &info, &new_key),
                wrap[2..],
                "key {new} for member {member}"
            );
            // The crate names the same public key for the same private one.
            let public = <Kem as hpke::Kem>::sk_to_pk(
                &<Kem as hpke::Kem>::PrivateKey::from_bytes(&ecdh).unwrap(),
            );
            assert_eq!(public.to_bytes()[..], point(&ecdh));
        }
    }
}
