//! A body is outside the log hash, so what is wrong with one says nothing
//! about the entry: a client goes on without it.

use duet_protocol::thread::{
    MemberId,
    entry::Envelope,
    public::Public,
    wire::{Outcome, ProblemCode},
};

use super::{entries::*, forge::*, *};
use crate::thread::replica::BodyState;

/// Bodies that no honest server hands out, each on an entry that is fine.
fn unfit(forge: &Forge) -> Vec<(&'static str, Vec<u8>)> {
    let note = forge.note(BOB);
    let cut = |bytes: &[u8], by: usize| bytes[..bytes.len() - by].to_vec();
    let mut flipped = note.clone();
    *flipped.last_mut().unwrap() ^= 1;
    let mut longer = note.clone();
    longer.push(0);
    let length = Envelope::parse(&note).unwrap().bytes_without_body().len() - 4;
    let mut wrong_length = note.clone();
    wrong_length[length] ^= 0x80;
    let public = Public::MemberAdded {
        member: MemberId(5),
        invite: crate::thread::crypto::MemberKeys::random()
            .unwrap()
            .signing_point()
            .unwrap(),
    };
    let content = |sealed| forge.sign(forge.header(BOB, Public::Content), sealed);
    vec![
        ("one bit changed", flipped),
        ("a byte too many", longer),
        ("cut short", cut(&note, 1)),
        ("cut before its length", cut(&note, note.len() - length)),
        ("another length", wrong_length),
        ("39 bytes", content(vec![0; 39])),
        (
            "over the cap",
            forge.seal(
                forge.header(BOB, Public::Content),
                &vec![b' '; duet_protocol::thread::limits::MAX_CONTENT + 1],
            ),
        ),
        (
            "over the cap of its type",
            forge.seal(forge.header(ALICE, public), &[b' '; 1_025]),
        ),
    ]
}

#[test]
fn a_client_goes_on_without_a_body_that_does_not_fit() {
    let dir = Dir::new();
    for at in 0..unfit(&thread()).len() {
        let mut forge = thread();
        let mut replica = follower(&dir, &forge);
        let (name, bytes) = unfit(&forge).remove(at);
        let seq = forge.state.seq() + 1;
        let applied = replica.apply(&[delivered(seq, &bytes)]).unwrap();
        assert_eq!((applied.seq, applied.halted), (seq, None), "{name}");
        let shown = replica.entries(seq - 1, 1).unwrap();
        let missing = (BodyState::Withheld, None);
        assert_eq!((shown[0].body, shown[0].text.clone()), missing, "{name}");
        // Whoever got the body whole has the same log, and it goes on.
        if name == "one bit changed" {
            let mut whole = bytes.clone();
            *whole.last_mut().unwrap() ^= 1;
            forge.push(&whole);
            assert_eq!(replica.state().head(), forge.state.head());
            let next = forge.note(CAROL);
            let applied = replica.apply(&[delivered(seq + 1, &next)]).unwrap();
            assert_eq!((applied.seq, applied.halted), (seq + 1, None));
        }
    }
}

/// The key of a body can come after the body, which then waits on disk.
#[test]
fn a_damaged_body_is_not_kept_for_a_key_that_is_still_to_come() {
    let dir = Dir::new();
    let mut forge = Forge::new(START + DAY);
    let bob = forge.invite();
    forge.join(bob);
    forge.push(&forge.note(BOB));
    let damaged = forge.log.len();
    forge.push(&forge.note(BOB));
    // Carol is not in this thread yet, so she has none of its keys.
    let mut replica = observer(&dir, &forge.log[0]);
    let mut log = forge.log.clone();
    *log[damaged - 1].last_mut().unwrap() ^= 1;
    show(&mut replica, &log);
    let state = |seq: usize| replica.entries(seq as u64 - 1, 1).unwrap()[0].body;
    assert_eq!(state(damaged), BodyState::Withheld);
    assert_eq!(state(damaged + 1), BodyState::Locked);
}

#[tokio::test]
async fn a_server_takes_no_body_that_does_not_fit() {
    let world = World::new().await;
    let forge = thread();
    let mut sockets = world.upload(&forge).await;
    for (name, bytes) in unfit(&forge) {
        let by = usize::from(u16::from_be_bytes([bytes[18], bytes[19]]));
        let message = match by {
            1 => ClientMessage::Invite {
                entry: Blob(bytes),
                record: Blob(world.record(&forge, MemberId(5)).encode()),
            },
            _ => ClientMessage::Append {
                entries: vec![Blob(bytes)],
            },
        };
        let receipts = append(&mut sockets[by - 1], &message).await;
        let Outcome::Refused { problem } = &receipts[0].outcome else {
            panic!("{name}: {:?}", receipts[0]);
        };
        assert!(problem.message.contains("rule 1"), "{name}: {problem:?}");
    }
    // A body that is not there at all is another problem, and it can be sent
    // again. To a client, the same entry only has its body withheld.
    let bare = Envelope::parse(&forge.note(BOB))
        .unwrap()
        .bytes_without_body();
    let message = ClientMessage::Append {
        entries: vec![Blob(bare)],
    };
    let receipts = append(&mut sockets[1], &message).await;
    let Outcome::Refused { problem } = &receipts[0].outcome else {
        panic!("{:?}", receipts[0]);
    };
    assert_eq!(problem.code, ProblemCode::BodyMissing);
    // The same entry with its body whole is taken, so nothing was stored.
    let whole = ClientMessage::Append {
        entries: vec![Blob(forge.note(BOB))],
    };
    let receipts = append(&mut sockets[1], &whole).await;
    let seq = forge.state.seq() + 1;
    assert_eq!(receipts[0].outcome, Outcome::Stored { seq });
}

#[test]
fn a_body_that_names_a_field_twice_is_unreadable() {
    let dir = Dir::new();
    let mut forge = thread();
    let mut replica = follower(&dir, &forge);
    let cases = [
        (r#"{"kind":"note","text":"a","text":"b"}"#, false),
        (r#"{"kind":"note","kind":"reply","text":"a"}"#, false),
        (r#"{"kind":"note","text":"a","te\u0078t":"b"}"#, false),
        (r#"{"kind":"note","text":"a","new":1,"new":2}"#, false),
        (r#"{"kind":"new","deep":[{"x":1,"x":2}]}"#, false),
        (r#"[{"kind":"note","text":"a"}]"#, false),
        (r#"{"kind":"note","text":"a"} {}"#, false),
        (r#"{"kind":"new","a":{"x":1},"b":{"x":[1.5,null]}}  "#, true),
    ];
    for (text, readable) in cases {
        let header = forge.header(BOB, Public::Content);
        forge.push(&forge.seal(header, text.as_bytes()));
        let seq = forge.state.seq();
        let entry = forge.log.last().unwrap();
        replica.apply(&[delivered(seq, entry)]).unwrap();
        let shown = replica.entries(seq - 1, 1).unwrap();
        let expected = match readable {
            true => (BodyState::Open, Some(text.to_owned())),
            false => (BodyState::Unreadable, None),
        };
        assert_eq!((shown[0].body, shown[0].text.clone()), expected, "{text}");
    }
}
