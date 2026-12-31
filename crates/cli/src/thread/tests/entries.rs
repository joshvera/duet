//! For every numbered rule and every condition of a type, an entry that
//! breaks only that one: refused by the rules, by a real server and by a
//! client alike.

use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    entry::{Envelope, Header},
    limits::{MAX_CONTENT, MAX_ENVELOPE, MAX_PUBLIC},
    public::Public,
    state::{Invalid, Refusal},
    wire::{Blob, Delivered, Outcome, ProblemCode},
};

use super::{forge::*, *};
use crate::thread::{
    crypto::MemberKeys,
    replica::{BodyState, Halt},
    secret::Secret,
};

pub(super) const ALICE: MemberId = MemberId(1);
pub(super) const BOB: MemberId = MemberId(2);
pub(super) const CAROL: MemberId = MemberId(3);
const DORA: MemberId = MemberId(4);

/// Alice, Bob and Carol, with an invite open for a fourth and the third key.
/// The entry at 4 is a note by Bob, and at 5 its redaction.
pub(super) fn thread() -> Forge {
    let mut forge = Forge::new(START + 30 * DAY);
    let bob = forge.invite();
    forge.join(bob);
    forge.push(&forge.note(BOB));
    forge.push(&forge.plain(BOB, forge.redaction(4)));
    forge.change_key();
    let carol = forge.invite();
    forge.join(carol);
    forge.change_key();
    forge.push(&forge.note(BOB));
    forge.push(&forge.note(CAROL));
    forge.invite();
    forge
}

pub(super) const BOBS_NOTE: usize = 10;
pub(super) const CAROLS_NOTE: usize = 11;

type Bad = (&'static str, Invalid, Vec<u8>);

fn with(header: Header, change: impl FnOnce(&mut Header)) -> Header {
    let mut header = header;
    change(&mut header);
    header
}

/// Entries that are wrong for `thread()`, each in one way.
fn bad(f: &Forge) -> Vec<Bad> {
    let mut bad: Vec<Bad> = Vec::new();
    let note = f.note(BOB);
    let content = || f.header(BOB, Public::Content);
    let text = br#"{"kind":"note","text":"x"}"#;
    let noted = |change: &dyn Fn(&mut Header)| f.seal(with(content(), change), text);

    // Rule 1.
    bad.push((
        "cut short in its signature",
        Invalid::Layout,
        note[..PUBLIC + 32 + 63].to_vec(),
    ));
    let public = |length: usize| Public::Minor {
        code: 0x02,
        public: vec![0; length],
    };
    bad.push((
        "a public part over the cap",
        Invalid::Size,
        f.plain(BOB, public(MAX_PUBLIC + 1)),
    ));
    let redaction = f.plain(BOB, f.redaction(BOBS_NOTE));
    bad.push((
        "a public part too long for its type",
        Invalid::Layout,
        f.altered(&redaction, BOB, |header| {
            header.insert(PUBLIC, 0);
            header[129] += 1;
        }),
    ));
    // Rule 2.
    bad.push((
        "another version",
        Invalid::Version,
        f.altered(&note, BOB, |header| header[0] = 2),
    ));
    let elsewhere = noted(&|h| h.thread = ThreadId([7; 16]));
    bad.push(("another thread", Invalid::Thread, elsewhere));
    // Rule 3.
    bad.push((
        "a second `created`",
        Invalid::First,
        f.created(START + 30 * DAY),
    ));
    // Rule 4.
    let mut stranger = content();
    stranger.id.member = MemberId(9);
    bad.push((
        "by nobody",
        Invalid::Author,
        Forge::sign_with(stranger, vec![0; 60], f.signing(BOB)),
    ));
    let mut zero = content();
    zero.id.member = MemberId(0);
    bad.push((
        "by member 0",
        Invalid::Author,
        Forge::sign_with(zero, vec![0; 60], f.signing(BOB)),
    ));
    let mut invited = content();
    invited.id.member = DORA;
    bad.push((
        "content by someone only invited",
        Invalid::Author,
        Forge::sign_with(invited, vec![0; 60], &f.invite_key(DORA)),
    ));
    let fresh = MemberKeys::random().unwrap();
    let mut second = f.header(
        CAROL,
        Public::MemberKey {
            signing: fresh.signing_point().unwrap(),
            ecdh: fresh.ecdh_point().unwrap(),
        },
    );
    second.id.member = CAROL;
    bad.push((
        "a second `member_key`",
        Invalid::Author,
        f.sign(second, Vec::new()),
    ));
    // Rule 5.
    let last = Envelope::parse(&f.log[BOBS_NOTE - 1]).unwrap();
    let after = |n: u64, prev: Hash| {
        noted(&|h| {
            h.id = last.header.id;
            h.id.n = n;
            h.prev = prev;
        })
    };
    bad.push(("n is 0", Invalid::Producer, noted(&|h| h.id.n = 0)));
    bad.push(("starts at 2", Invalid::Producer, noted(&|h| h.id.n = 2)));
    bad.push((
        "a first entry with a `prev`",
        Invalid::Producer,
        noted(&|h| h.prev = last.hash()),
    ));
    bad.push(("n twice", Invalid::Producer, after(1, Hash::ZERO)));
    bad.push(("a gap in n", Invalid::Producer, after(3, last.hash())));
    bad.push(("a wrong `prev`", Invalid::Producer, after(2, Hash([1; 32]))));
    // Rule 6.
    bad.push((
        "signed by another member",
        Invalid::Signature,
        f.altered(&note, CAROL, |_| {}),
    ));
    let mut flipped = note.clone();
    flipped[127] ^= 1;
    bad.push(("changed after signing", Invalid::Signature, flipped));
    let keys = MemberKeys::random().unwrap();
    let own = f.header(
        DORA,
        Public::MemberKey {
            signing: keys.signing_point().unwrap(),
            ecdh: keys.ecdh_point().unwrap(),
        },
    );
    bad.push((
        "a `member_key` signed by the key it brings",
        Invalid::Signature,
        Forge::sign_with(own, Vec::new(), &keys.signing),
    ));
    // Rule 7.
    let start = f.state.log_hash(0).unwrap();
    bad.push((
        "`seen_seq` 0",
        Invalid::Seen,
        noted(&|h| {
            h.seen_seq = 0;
            h.seen_log = start;
            h.key = 1;
        }),
    ));
    bad.push((
        "`seen_seq` ahead of the log",
        Invalid::Seen,
        noted(&|h| h.seen_seq += 1),
    ));
    bad.push((
        "a wrong `seen_log`",
        Invalid::Seen,
        noted(&|h| h.seen_log = Hash([1; 32])),
    ));
    // Rule 8.
    bad.push(("an old key", Invalid::Key, noted(&|h| h.key -= 1)));
    let next = with(content(), |h| h.key += 1);
    bad.push((
        "a key still to come",
        Invalid::Key,
        f.sign(next, vec![0; 60]),
    ));
    // Rule 10.
    bad.push((
        "content that says it has no body",
        Invalid::Body,
        f.sign(content(), Vec::new()),
    ));
    bad.push((
        "a redaction with a body",
        Invalid::Body,
        f.sign(f.header(BOB, f.redaction(BOBS_NOTE)), vec![0; 60]),
    ));
    bad.push((
        "`closed` with a body",
        Invalid::Body,
        f.sign(f.header(ALICE, Public::Closed), vec![0; 60]),
    ));
    let point = MemberKeys::random().unwrap().signing_point().unwrap();
    let added = |member| Public::MemberAdded {
        member,
        invite: point,
    };
    bad.push((
        "a `member_added` without a body",
        Invalid::Body,
        f.plain(ALICE, added(MemberId(5))),
    ));

    bad.extend(bad_members(f));
    bad.extend(bad_points(f));
    bad.extend(bad_removals(f));
    bad
}

/// The conditions of `member_added`, `member_key`, `redacted` and `closed`.
fn bad_members(f: &Forge) -> Vec<Bad> {
    let mut bad: Vec<Bad> = Vec::new();
    let secret = Secret::random().unwrap();
    let body = br#"{"name":"Eve"}"#;
    let invite = MemberKeys::random().unwrap().signing_point().unwrap();
    let added =
        |by, member, invite| f.seal(f.header(by, Public::MemberAdded { member, invite }), body);
    let five = MemberId(5);
    bad.push((
        "a skipped member id",
        Invalid::MemberId,
        f.member_added(MemberId(6), &secret),
    ));
    bad.push((
        "a repeated member id",
        Invalid::MemberId,
        f.member_added(CAROL, &secret),
    ));
    bad.push((
        "an invite by another member",
        Invalid::NotOwner,
        added(BOB, five, invite),
    ));
    let bobs = f.members[1].ecdh_point().unwrap();
    bad.push((
        "an invite with a used key",
        Invalid::UsedKey,
        added(ALICE, five, bobs),
    ));
    let (_, doras) = f.invites.last().unwrap();
    bad.push((
        "an invite with another invite's key",
        Invalid::UsedKey,
        f.member_added(five, doras),
    ));
    let keys = MemberKeys::random().unwrap();
    let same = MemberKeys {
        signing: keys.signing.clone(),
        ecdh: keys.signing.clone(),
    };
    let used = MemberKeys {
        signing: keys.signing.clone(),
        ecdh: f.members[1].ecdh.clone(),
    };
    let used_signing = MemberKeys {
        signing: f.members[2].signing.clone(),
        ecdh: keys.ecdh.clone(),
    };
    bad.push(("one key twice", Invalid::UsedKey, f.member_key(DORA, &same)));
    bad.push(("a used key", Invalid::UsedKey, f.member_key(DORA, &used)));
    bad.push((
        "a used signing key",
        Invalid::UsedKey,
        f.member_key(DORA, &used_signing),
    ));

    let redact = |by, public| f.plain(by, public);
    bad.push((
        "a redaction of someone else's entry",
        Invalid::NotOwner,
        redact(BOB, f.redaction(CAROLS_NOTE)),
    ));
    bad.push((
        "a second redaction",
        Invalid::Target,
        redact(BOB, f.redaction(4)),
    ));
    bad.push((
        "a redaction of an entry without a body",
        Invalid::Target,
        redact(BOB, f.redaction(5)),
    ));
    let Public::Redacted { target, body_hash } = f.redaction(BOBS_NOTE) else {
        panic!("not a redaction");
    };
    let mut missing = target;
    missing.n = 2;
    bad.push((
        "a redaction of nothing",
        Invalid::Target,
        redact(
            BOB,
            Public::Redacted {
                target: missing,
                body_hash,
            },
        ),
    ));
    bad.push((
        "a redaction with another body hash",
        Invalid::Target,
        redact(
            BOB,
            Public::Redacted {
                target,
                body_hash: Hash([1; 32]),
            },
        ),
    ));
    bad.push((
        "`closed` by another member",
        Invalid::NotOwner,
        f.plain(BOB, Public::Closed),
    ));
    bad
}

/// Points that are not valid, wherever an entry has one.
fn bad_points(f: &Forge) -> Vec<Bad> {
    let mut bad: Vec<Bad> = Vec::new();
    let prime = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
    let prime: [u8; 32] = hex::decode(prime).unwrap().try_into().unwrap();
    let change = f.change(&[]);
    let keys = MemberKeys::random().unwrap();
    let places = [
        (
            f.member_added(MemberId(5), &Secret::random().unwrap()),
            ALICE,
            2,
        ),
        // The commitment, the previous key, the count and a member id.
        (
            f.plain(ALICE, Public::KeyChanged(change)),
            ALICE,
            32 + 72 + 1 + 2,
        ),
        (f.member_key(DORA, &keys), DORA, 0),
        (f.member_key(DORA, &keys), DORA, 65),
    ];
    for (entry, by, at) in places {
        let at = PUBLIC + at;
        // Parsing refuses a point before anyone looks at the signature.
        let by = if by == DORA { BOB } else { by };
        let mut alter = |name, change: &dyn Fn(&mut [u8])| {
            let altered = f.altered(&entry, by, |header| change(&mut header[at..at + 65]));
            bad.push((name, Invalid::Point, altered));
        };
        alter("a point off the curve", &|p| p[64] ^= 1);
        alter("a compressed point", &|p| p[0] = 0x02 + (p[64] & 1));
        alter("a hybrid point", &|p| p[0] = 0x06 + (p[64] & 1));
        alter("the point at infinity", &|p| p.fill(0));
        alter("a coordinate at the prime", &|p| {
            p[1..33].copy_from_slice(&prime);
        });
        alter("a coordinate above the prime", &|p| p[33..].fill(0xff));
    }
    bad
}

/// The conditions of `key_changed` and `member_removed`.
fn bad_removals(f: &Forge) -> Vec<Bad> {
    let mut bad: Vec<Bad> = Vec::new();
    let mut removal = |name, cancelled: &[u16], removed: &[u16]| {
        let entry = f.plain(ALICE, f.removal(cancelled, removed));
        bad.push((name, Invalid::Removal, entry));
    };
    removal("a removal of nobody", &[], &[]);
    removal("a removal of member 0", &[4], &[0]);
    removal("a cancelled invite of member 0", &[0, 4], &[]);
    removal("a removal of the owner", &[4], &[1]);
    removal("a removal of an id never given", &[4], &[9]);
    removal("a cancelled invite never given", &[4, 9], &[]);
    removal("a removal that leaves an invite open", &[], &[2]);
    removal("a cancelled invite of someone who joined", &[3], &[]);
    removal("a removal of someone only invited", &[], &[4]);
    removal("removed twice in one list", &[4], &[2, 2]);
    removal("cancelled twice in one list", &[4, 4], &[]);
    removal("a list out of order", &[4], &[3, 2]);
    bad.push((
        "a removal by another member",
        Invalid::NotOwner,
        f.plain(BOB, f.removal(&[4], &[3])),
    ));

    let change = f.change(&[]);
    let changed = |edit: &dyn Fn(&mut duet_protocol::thread::public::KeyChange)| {
        let mut change = change.clone();
        edit(&mut change);
        f.plain(ALICE, Public::KeyChanged(change))
    };
    bad.push((
        "a key change by another member",
        Invalid::NotOwner,
        f.plain(BOB, Public::KeyChanged(change.clone())),
    ));
    let mut wrong = |name, entry| bad.push((name, Invalid::KeyChange, entry));
    wrong(
        "a key change that misses a member",
        changed(&|c| {
            c.wraps.pop();
        }),
    );
    wrong(
        "a key change with one too many",
        changed(&|c| {
            let mut extra = c.wraps[0].clone();
            extra.member = DORA;
            c.wraps.push(extra);
        }),
    );
    wrong(
        "a key change out of order",
        changed(&|c| c.wraps.swap(0, 1)),
    );
    wrong(
        "a key change with a member twice",
        changed(&|c| c.wraps[1] = c.wraps[0].clone()),
    );
    let mut late = f.header(ALICE, Public::KeyChanged(change.clone()));
    late.seen_seq = 8;
    late.seen_log = f.state.log_hash(8).unwrap();
    late.key = 2;
    wrong(
        "a change from a key that is not current",
        f.sign(late, Vec::new()),
    );
    let Public::MemberRemoved { change, .. } = f.removal(&[], &[]) else {
        panic!("not a removal");
    };
    wrong(
        "a removal that still wraps the key for whom it removes",
        f.plain(
            ALICE,
            Public::MemberRemoved {
                cancelled: vec![DORA],
                removed: vec![BOB],
                change,
            },
        ),
    );
    bad
}

pub(super) fn delivered(seq: u64, entry: &[u8]) -> Delivered {
    Delivered {
        seq,
        entry: Blob(entry.to_vec()),
        at: START,
        late: false,
    }
}

/// A copy that has taken in all of `forge`'s log.
pub(super) fn follower(dir: &Dir, forge: &Forge) -> Replica {
    let mut replica = observer(dir, &forge.log[0]);
    replica.set_keys(&forge.members[2]).unwrap();
    show(&mut replica, &forge.log);
    replica
}

/// The same, for a thread with this signed end.
pub(super) fn follow(dir: &Dir, forge: &Forge, end: u64) -> Replica {
    let mut replica = observer(dir, &forge.log[0]);
    replica.set_end(end).unwrap();
    replica.set_keys(&forge.members[0]).unwrap();
    replica.set_me(ALICE, &forge.keys).unwrap();
    show(&mut replica, &forge.log);
    replica
}

/// A copy for Carol's machine that holds nothing yet.
pub(super) fn observer(dir: &Dir, created: &[u8]) -> Replica {
    let created = Envelope::parse(created).unwrap();
    let name = hex::encode(crate::thread::secret::random_id().unwrap());
    Replica::for_tests(
        &dir.0.join(name),
        created.header.thread,
        created.hash(),
        CAROL,
    )
    .unwrap()
}

pub(super) fn show(replica: &mut Replica, log: &[Vec<u8>]) {
    let log: Vec<Delivered> = (1..).zip(log).map(|(seq, e)| delivered(seq, e)).collect();
    let applied = replica.apply(&log).unwrap();
    assert_eq!(applied.halted, None);
}

#[test]
fn the_rules_and_the_client_refuse_each_bad_entry_for_its_own_reason() {
    let forge = thread();
    let dir = Dir::new();
    let mut replica = follower(&dir, &forge);
    let seq = forge.state.seq() + 1;
    for (name, why, bytes) in bad(&forge) {
        let judged = Envelope::parse(&bytes)
            .map_err(Refusal::from)
            .and_then(|entry| forge.state.check(&entry));
        assert_eq!(judged, Err(why.into()), "{name}");
        let applied = replica.apply(&[delivered(seq, &bytes)]).unwrap();
        let rule = why.to_string();
        assert_eq!(applied.halted, Some(Halt::Invalid { seq, rule }), "{name}");
        assert_eq!(applied.seq, seq - 1, "{name}");
        replica.unhalt().unwrap();
    }
    let good = forge.note(BOB);
    let applied = replica.apply(&[delivered(seq, &good)]).unwrap();
    assert_eq!((applied.seq, applied.halted), (seq, None));
}

#[test]
fn a_first_entry_is_created_by_member_one_and_nothing_else() {
    let forge = Forge::new(START + DAY);
    let empty = State::new(forge.thread());
    let judge = |bytes: &[u8]| {
        Envelope::parse(bytes)
            .map_err(Refusal::from)
            .and_then(|entry| empty.check(&entry))
    };
    let first = Envelope::parse(&forge.log[0]).unwrap().header;
    let sealed = vec![0; 60];
    let made = |change: &dyn Fn(&mut Header)| {
        let mut header = first.clone();
        change(&mut header);
        Forge::sign_with(header, sealed.clone(), &forge.members[0].signing)
    };
    assert_eq!(judge(&made(&|_| {})), Ok(()));
    let cases: [(&str, Invalid, Vec<u8>); 6] = [
        ("a note", Invalid::First, forge.note(ALICE)),
        ("member 2", Invalid::Author, made(&|h| h.id.member = BOB)),
        ("key 2", Invalid::Key, made(&|h| h.key = 2)),
        ("something seen", Invalid::Seen, made(&|h| h.seen_seq = 1)),
        (
            "a wrong start",
            Invalid::Seen,
            made(&|h| h.seen_log = Hash::ZERO),
        ),
        (
            "one key twice",
            Invalid::UsedKey,
            made(&|h| {
                if let Public::Created { signing, ecdh, .. } = &mut h.public {
                    *ecdh = *signing;
                }
            }),
        ),
    ];
    for (name, why, bytes) in cases {
        assert_eq!(judge(&bytes), Err(why.into()), "{name}");
    }
}

#[test]
fn a_closed_thread_takes_redactions_and_removals_only() {
    let mut forge = thread();
    let change = forge.change(&[]);
    forge.push(&forge.plain(ALICE, Public::Closed));
    let judge = |bytes: &[u8]| forge.state.check(&Envelope::parse(bytes).unwrap());
    let minor = Public::Minor {
        code: 0x02,
        public: Vec::new(),
    };
    let keys = MemberKeys::random().unwrap();
    for (name, bytes) in [
        ("content", forge.note(BOB)),
        ("a second `closed`", forge.plain(ALICE, Public::Closed)),
        (
            "a key change",
            forge.plain(ALICE, Public::KeyChanged(change)),
        ),
        ("a member", forge.member_key(DORA, &keys)),
        (
            "an invite",
            forge.member_added(MemberId(5), &Secret::random().unwrap()),
        ),
        ("type 0x02", forge.plain(BOB, minor)),
    ] {
        assert_eq!(judge(&bytes), Err(Invalid::Closed.into()), "{name}");
    }
    assert_eq!(judge(&forge.plain(BOB, forge.redaction(BOBS_NOTE))), Ok(()));
    assert_eq!(
        judge(&forge.plain(ALICE, forge.removal(&[4], &[2]))),
        Ok(())
    );
}

#[test]
fn an_id_that_was_removed_cannot_be_removed_or_used_again() {
    let mut forge = thread();
    forge.push_change(forge.removal(&[4], &[2]));
    let judge = |bytes: &[u8]| forge.state.check(&Envelope::parse(bytes).unwrap());
    let again = forge.plain(ALICE, forge.removal(&[], &[2]));
    assert_eq!(judge(&again), Err(Invalid::Removal.into()));
    let note = forge.sign(forge.header(BOB, Public::Content), vec![0; 60]);
    assert_eq!(judge(&note), Err(Invalid::Author.into()));
    let join = forge.member_key(DORA, &MemberKeys::random().unwrap());
    assert_eq!(judge(&join), Err(Invalid::Author.into()));
    let secret = Secret::random().unwrap();
    let reused = forge.member_added(DORA, &secret);
    assert_eq!(judge(&reused), Err(Invalid::MemberId.into()));
}

#[test]
fn a_thread_has_thirty_two_members_at_most() {
    let mut forge = Forge::new(START + DAY);
    for _ in 0..31 {
        forge.invite();
    }
    let secret = Secret::random().unwrap();
    let one_more = forge.member_added(MemberId(33), &secret);
    let judged = forge.state.check(&Envelope::parse(&one_more).unwrap());
    assert_eq!(judged, Err(Invalid::Full.into()));
}

#[test]
fn what_must_not_be_refused_is_not() {
    let mut forge = thread();
    let dir = Dir::new();
    let mut replica = follower(&dir, &forge);

    // Two members with the same producer id.
    let bobs = Envelope::parse(&forge.log[BOBS_NOTE - 1]).unwrap();
    let mut same = forge.header(CAROL, Public::Content);
    same.id.producer = bobs.header.id.producer;
    forge.push(&forge.seal(same, b"{}"));
    // The largest entry there can be.
    let header = forge.header(BOB, Public::Content);
    let largest = forge.seal(header, &vec![b' '; MAX_CONTENT]);
    assert_eq!(largest.len(), MAX_ENVELOPE);
    forge.push(&largest);
    // A body that the server withholds.
    let note = forge.note(BOB);
    let withheld = forge.log.len() + 1;
    forge.push(&Envelope::parse(&note).unwrap().bytes_without_body());
    // Entries of a later duet, with a body and without, and a redaction.
    let minor = |code| Public::Minor {
        code,
        public: vec![1, 2, 3],
    };
    forge.push(&forge.plain(BOB, minor(0x02)));
    let header = forge.header(BOB, minor(0x0f));
    forge.push(&forge.seal(header, b"{}"));
    let unknown = forge.log.len();
    forge.push(&forge.plain(BOB, forge.redaction(unknown)));
    // An entry whose author had not seen a key change.
    let old = forge.note(CAROL);
    forge.change_key();
    forge.push(&old);
    // The owner redacts someone else's entry.
    forge.push(&forge.plain(ALICE, forge.redaction(BOBS_NOTE)));
    // Any end, and a body that does not open.
    let header = forge.header(BOB, Public::Content);
    forge.push(&forge.sign(header, vec![9; 40]));

    show(&mut replica, &forge.log);
    assert_eq!(replica.state().head(), forge.state.head());
    let shown = replica.entries(withheld as u64 - 1, 1).unwrap();
    assert_eq!(shown[0].body, BodyState::Withheld);
    for end in [0, u64::MAX, START + 60 * DAY] {
        assert_eq!(Forge::new(end).state.signed_end(), end);
    }
}

#[test]
fn the_other_valid_signature_is_the_same_entry() {
    let forge = thread();
    let note = forge.note(BOB);
    let other = other_s(&note);
    let (one, two) = (
        Envelope::parse(&note).unwrap(),
        Envelope::parse(&other).unwrap(),
    );
    assert_ne!(note, other);
    assert_eq!(one.hash(), two.hash());
    assert_eq!(forge.state.check(&two), Ok(()));
    let dir = Dir::new();
    let mut replica = follower(&dir, &forge);
    let seq = forge.state.seq() + 1;
    replica.apply(&[delivered(seq, &note)]).unwrap();
    let applied = replica.apply(&[delivered(seq, &other)]).unwrap();
    assert_eq!(applied.halted, None);
}

/// The envelope with `n - s` for `s`.
pub(super) fn other_s(envelope: &[u8]) -> Vec<u8> {
    let public = usize::from(u16::from_be_bytes([envelope[128], envelope[129]]));
    let at = PUBLIC + public + 32;
    let signature = p256::ecdsa::Signature::from_slice(&envelope[at..at + 64]).unwrap();
    let (r, s) = signature.split_scalars();
    let other = p256::ecdsa::Signature::from_scalars(r, -s).unwrap();
    let mut envelope = envelope.to_vec();
    envelope[at..at + 64].copy_from_slice(&other.to_bytes());
    envelope
}

#[test]
fn a_type_that_only_a_newer_duet_can_judge_stops_the_log_without_blame() {
    let forge = thread();
    let dir = Dir::new();
    let mut replica = follower(&dir, &forge);
    let seq = forge.state.seq() + 1;
    let unknown = Public::Unknown {
        code: 0x20,
        public: vec![1],
    };
    let entry = forge.plain(ALICE, unknown.clone());
    let applied = replica.apply(&[delivered(seq, &entry)]).unwrap();
    assert_eq!(applied.halted, Some(Halt::NeedsNewer { seq, code: 0x20 }));
    replica.unhalt().unwrap();
    // One that breaks a rule for every entry is invalid all the same, or a
    // server alone could tell people to update.
    let header = forge.header(ALICE, unknown);
    let forged = Forge::sign_with(header, Vec::new(), forge.signing(BOB));
    let applied = replica.apply(&[delivered(seq, &forged)]).unwrap();
    assert!(matches!(applied.halted, Some(Halt::Invalid { .. })));
}

#[test]
fn a_key_that_does_not_match_its_commitment_is_never_used() {
    let mut forge = thread();
    let dir = Dir::new();
    let mut replica = follower(&dir, &forge);
    replica.set_keys(&forge.members[2]).unwrap();
    let mut change = forge.change(&[]);
    let next = forge.members[0]
        .unwrap_key(forge.thread(), ALICE, forge.key().number + 1, &change)
        .unwrap();
    change.commitment = Hash([5; 32]);
    forge.push(&forge.plain(ALICE, Public::KeyChanged(change)));
    forge.keys.push(next);
    forge.push(&forge.note(BOB));
    show(&mut replica, &forge.log);
    assert_eq!(replica.state().seq(), forge.state.seq(), "it is valid");
    let last = replica.entries(forge.state.seq() - 1, 1).unwrap();
    assert_eq!(last[0].body, BodyState::Locked);
    let trouble = replica.meta().unwrap().trouble.unwrap();
    assert!(trouble.contains("stopped recording"), "{trouble}");
    assert!(note(&mut replica, "x", START).is_err());
}

/// The same entries, sent to a real server by the members themselves.
#[tokio::test]
async fn a_server_refuses_each_bad_entry_for_its_own_reason() {
    use duet_protocol::thread::wire::{ClientMessage, ServerMessage};
    let world = World::new().await;
    let forge = thread();
    let mut sockets = world.upload(&forge).await;
    let mut checked = 0;
    for (name, why, bytes) in bad(&forge) {
        let by = usize::from(u16::from_be_bytes([bytes[18], bytes[19]]));
        // Only a member's own entries are taken from their connection.
        let Some(socket) = sockets.get_mut(by.wrapping_sub(1)) else {
            continue;
        };
        if bytes.len() > 100_000 {
            continue;
        }
        let public = Envelope::parse(&bytes).map(|entry| entry.header.public);
        let message = match public {
            Ok(Public::MemberAdded { member, .. }) => ClientMessage::Invite {
                entry: Blob(bytes),
                record: Blob(world.record(&forge, member).encode()),
            },
            _ => ClientMessage::Append {
                entries: vec![Blob(bytes)],
            },
        };
        socket.send(&message).await.unwrap();
        let receipts = loop {
            if let ServerMessage::Receipts { receipts, .. } = socket.receive().await.unwrap() {
                break receipts;
            }
        };
        let Outcome::Refused { problem } = &receipts[0].outcome else {
            panic!("{name}: {:?}", receipts[0]);
        };
        // An entry in the place of a known one is another entry there, and
        // one without its body is refused for that.
        let expected = match name {
            "n twice" => ProblemCode::Conflict,
            _ => ProblemCode::Invalid,
        };
        assert_eq!(problem.code, expected, "{name}: {}", problem.message);
        if expected == ProblemCode::Invalid {
            let rule = Refusal::from(why).to_string();
            assert_eq!(problem.message, rule, "{name}");
        }
        checked += 1;
    }
    assert!(checked > 60, "{checked}");
}
