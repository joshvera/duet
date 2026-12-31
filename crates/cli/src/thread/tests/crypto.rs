//! duet's own code, held to the vectors printed in docs/threads-vectors.md.

use duet_protocol::thread::{
    Fingerprint, Hash, MemberId, ThreadId, challenge,
    entry::{Envelope, no_body},
    invite_token_hash,
    public::Public,
    state::State,
};
use sha2::Digest;

use super::*;

#[path = "../../../tests/common/vectors.rs"]
mod vectors;
use vectors::printed;

fn named(name: &str) -> Secret {
    Secret::new(&Sha256::digest(format!("duet thread test vector: {name}")).into())
}

fn thread() -> ThreadId {
    let id = named("thread id");
    ThreadId(id.expose()[..16].try_into().unwrap())
}

fn key(number: u32) -> ThreadKey {
    ThreadKey {
        number,
        secret: named(&format!("thread key {number}")),
    }
}

fn keys(member: u16) -> MemberKeys {
    MemberKeys {
        signing: named(&format!("member {member} signing key")),
        ecdh: named(&format!("member {member} ecdh key")),
    }
}

fn envelopes() -> Vec<Envelope> {
    let (_, entries) = printed();
    entries
        .iter()
        .map(|entry| {
            let length = u32::try_from(entry.sealed.len()).unwrap().to_be_bytes();
            let bytes = [&entry.header, &entry.signature, &length[..], &entry.sealed].concat();
            Envelope::parse(&bytes).unwrap()
        })
        .collect()
}

#[test]
fn derived_values_are_as_printed() {
    let (values, _) = printed();
    let is = |name: &str, bytes: &[u8]| assert_eq!(values[name], hex::encode(bytes), "{name}");
    let invite = Invite::new(thread(), named("invite secret"));
    let token = invite.admission_token().unwrap();
    is("thread id", &thread().0);
    is("admission token", token.expose());
    is("token hash", &invite_token_hash(token.expose()).0);
    is("invite signing key", invite.signing_key().unwrap().expose());
    is("invite wrapping key", &*invite.wrapping_key().unwrap());
    is(
        "H(L(\"sealed\")), the body hash of an entry without a body",
        &no_body().0,
    );
    let nonce = named("nonce invite").expose()[..24].try_into().unwrap();
    let sealed = seal_with(
        &invite.wrapping_key().unwrap(),
        &nonce,
        &invite.ad(MemberId(2), 1),
        key(1).secret.expose(),
    )
    .unwrap();
    is(
        "sealed key in the invite record, for member 2 and key 1",
        &sealed,
    );
    for number in 1..=3 {
        let key = key(number);
        is(
            &format!("commitment to key {number}"),
            &key.commitment(thread()).unwrap().0,
        );
    }
    let member = keys(2);
    let signing = member.signing_point().unwrap();
    let fingerprint = Fingerprint::of(
        thread(),
        MemberId(2),
        &signing,
        &member.ecdh_point().unwrap(),
    );
    assert_eq!(
        values["the same, as shown to a person"],
        fingerprint.to_string()
    );
    let nonce = named("challenge nonce");
    let server = "threads.example".parse().unwrap();
    let asked = challenge(thread(), MemberId(2), &server, nonce.expose());
    is(
        "its signature by member 2, for threads.example:443",
        &sign(&member.signing, &asked).unwrap(),
    );
    is("log hash 0", &State::new(thread()).head().0);
}

#[test]
fn the_printed_log_is_valid_and_opens() {
    let (_, printed) = printed();
    let mut state = State::new(thread());
    for (entry, printed) in envelopes().iter().zip(&printed) {
        assert_eq!(entry.hash().0[..], printed.hash);
        let number = entry.header.key;
        if let Some(plaintext) = &printed.plaintext {
            let opened = key(number).open_body(entry).unwrap();
            assert_eq!(String::from_utf8_lossy(&opened), *plaintext);
            assert!(key(number + 1).open_body(entry).is_none(), "another key");
        }
        // The signature is RFC 6979, so signing again gives the same bytes.
        let signer = match (&entry.header.public, entry.header.id.member) {
            (Public::MemberKey { .. }, _) => Invite::new(thread(), named("invite secret"))
                .signing_key()
                .unwrap(),
            (_, member) => keys(member.0).signing,
        };
        let unsigned = entry.header.clone().with_body(entry.sealed().to_vec());
        let signature = sign(&signer, &unsigned.signed_bytes()).unwrap();
        assert_eq!(unsigned.sign(signature), entry.bytes());
        state.apply(entry).unwrap();
        assert_eq!(state.head().0[..], printed.log);
    }
    assert_eq!(state.seq(), 7);
}

#[test]
fn the_printed_key_changes_open_and_lead_back() {
    let mut opened = 0;
    for entry in envelopes() {
        let number = entry.header.key + 1;
        let (Public::KeyChanged(change) | Public::MemberRemoved { change, .. }) =
            &entry.header.public
        else {
            continue;
        };
        for wrap in &change.wraps {
            let got = keys(wrap.member.0)
                .unwrap_key(thread(), wrap.member, number, change)
                .unwrap();
            assert_eq!(got.secret.expose(), key(number).secret.expose());
            assert_eq!(got.commitment(thread()).unwrap(), change.commitment);
            let previous = got.previous(thread(), change).unwrap();
            assert_eq!(previous.secret.expose(), key(number - 1).secret.expose());
            assert_eq!(previous.number, number - 1);
            opened += 1;
        }
        let other = keys(9).unwrap_key(thread(), MemberId(9), number, change);
        assert!(other.is_err(), "a member it does not name");
    }
    assert!(opened >= 2);
}

#[test]
fn an_invite_record_opens_with_its_own_secret_only() {
    let invite = Invite::new(thread(), named("invite secret"));
    let record = invite.record(MemberId(2), 5, &key(1)).unwrap();
    let opened = invite.open_record(&record).unwrap();
    assert_eq!(opened.secret.expose(), key(1).secret.expose());
    let mut other = record.clone();
    other.member = MemberId(3);
    assert!(invite.open_record(&other).is_err(), "bound to its member");
    other = record.clone();
    other.key = 2;
    assert!(invite.open_record(&other).is_err(), "bound to its number");
    let stranger = Invite::new(thread(), named("thread key 1"));
    assert!(stranger.open_record(&record).is_err());
    assert_ne!(
        record.sealed_key,
        invite.record(MemberId(2), 5, &key(1)).unwrap().sealed_key,
        "a fresh nonce each time"
    );
}

#[test]
fn secrets_are_never_shown() {
    let shown = format!("{:?} {:?}", keys(1), key(1));
    assert!(shown.contains("REDACTED"));
    let bytes = format!("{:?}", keys(1).signing.expose());
    assert!(!shown.contains(&bytes));
    let hash = Hash(*key(1).secret.expose()).to_string();
    assert!(!shown.contains(&hash));
}
