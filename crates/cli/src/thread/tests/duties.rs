//! What the log cannot show, where a mistake would be silent: every entry
//! stays valid (`docs/threads-format.md`, "Writing entries").

use duet_protocol::thread::{
    MemberId,
    entry::Envelope,
    public::Public,
    wire::{Outcome, Receipt},
};

use super::{paper::*, *};
use crate::thread::replica::{Halt, Outgoing, Report};

fn all(replica: &mut Replica) -> usize {
    replica.seal(&|| START).unwrap()
}

fn reopen(replica: Replica) -> Replica {
    let (dir, thread) = (replica.dir(), replica.thread());
    drop(replica);
    Replica::open(&dir, thread).unwrap()
}

fn public(sent: &Outgoing) -> Public {
    Envelope::parse(&sent.entry.0).unwrap().header.public
}

fn alice_and_bob(dir: &Dir) -> (Paper, Replica, Replica) {
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let bob = paper.with_bob(&mut alice, &dir.0.join("bob"));
    (paper, alice, bob)
}

#[test]
fn a_server_that_hides_entries_behind_receipts_gets_nothing_more() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    // Alice removes a third member, and the server does not tell Bob.
    let (carol, _, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    alice.remove(carol, START).unwrap();
    paper.sync(&mut alice);

    note(&mut bob, "one", START).unwrap();
    assert_eq!(all(&mut bob), 1);
    let receipts = paper.collect(&mut bob);
    assert!(matches!(receipts[0].outcome, Outcome::Stored { .. }));
    for text in ["two", "three"] {
        note(&mut bob, text, START).unwrap();
        assert_eq!(all(&mut bob), 0, "the receipt names an entry not seen yet");
    }
    let mut bob = reopen(bob);
    assert_eq!(all(&mut bob), 0, "nor after a restart");
    // Showing part of the log is not enough either.
    let hidden = paper.after(bob.state().seq());
    bob.apply(&hidden[..1]).unwrap();
    assert_eq!(all(&mut bob), 0);
    bob.apply(&hidden[1..]).unwrap();
    assert_eq!(all(&mut bob), 2);
    let sent = bob.outgoing(START).unwrap();
    let key = Envelope::parse(&sent[0].entry.0).unwrap().header.key;
    assert_eq!(key, 3, "the key that the removal brought");
}

#[test]
fn a_receipt_for_another_place_stops_the_thread() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "mine", START).unwrap();
    all(&mut bob);
    let sent = bob.outgoing(START).unwrap();
    let seq = paper.state.seq() + 1;
    bob.receipts(&[Receipt {
        entry: hash_of(&sent[0]),
        outcome: Outcome::Stored { seq },
    }])
    .unwrap();
    note(&mut alice, "hers", START).unwrap();
    paper.sync(&mut alice);
    assert!(paper.show(&mut bob).halted.is_some());
    assert!(note(&mut bob, "more", START).is_err());
}

#[test]
fn a_server_that_gives_no_receipts_gets_one_batch() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    for n in 0..250 {
        note(&mut bob, &format!("note {n}"), START).unwrap();
    }
    assert_eq!(all(&mut bob), 100);
    assert_eq!(all(&mut bob), 0);
    let mut bob = reopen(bob);
    assert_eq!(all(&mut bob), 0);
    let before = bob.outgoing(START).unwrap();
    assert_eq!(before.len(), 100);
    let again = bob.outgoing(START).unwrap();
    let bytes = |sent: &[Outgoing]| sent.iter().map(|s| s.entry.clone()).collect::<Vec<_>>();
    assert_eq!(bytes(&before), bytes(&again), "the same bytes again");
}

#[test]
fn a_batch_is_a_mebibyte_at_most() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    let long = "x".repeat(60_000);
    for _ in 0..30 {
        note(&mut bob, &long, START).unwrap();
    }
    all(&mut bob);
    let sent = bob.outgoing(START).unwrap();
    let bytes: usize = sent.iter().map(|sent| sent.entry.0.len()).sum();
    assert!(bytes <= 1 << 20, "{bytes}");
    assert!(bytes > 900_000, "{bytes}");
}

#[test]
fn a_server_that_refuses_everything_gets_one_batch() {
    let dir = Dir::new();
    let (paper, _, mut bob) = alice_and_bob(&dir);
    for n in 0..250 {
        note(&mut bob, &format!("note {n}"), START).unwrap();
    }
    let mut texts = std::collections::BTreeSet::new();
    for _ in 0..5 {
        all(&mut bob);
        let sent = bob.outgoing(START).unwrap();
        assert_eq!(sent.len(), 100, "the same texts are sealed again");
        for sent in &sent {
            // The server cannot read them. The test can, with Bob's keys.
            let entry = Envelope::parse(&sent.entry.0).unwrap();
            texts.insert(bob.read_sealed(&entry).unwrap());
        }
        let receipts: Vec<Receipt> = sent
            .iter()
            .map(|sent| Receipt {
                entry: hash_of(sent),
                outcome: refuse("no"),
            })
            .collect();
        bob.receipts(&receipts).unwrap();
    }
    assert_eq!(texts.len(), 100, "and count once");
    let report = |n| bob.report("script", n).unwrap();
    assert_eq!(report(1), Some(Report::Waiting(Some("no".into()))));
    assert_eq!(report(200), Some(Report::Waiting(None)));
    assert_eq!(bob.unsent().unwrap(), 250, "nothing is lost");
    drop(paper);
}

#[test]
fn a_refused_entry_that_appears_after_all_is_not_sent_again() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "one", START).unwrap();
    all(&mut bob);
    let sent = bob.outgoing(START).unwrap();
    bob.receipts(&[Receipt {
        entry: hash_of(&sent[0]),
        outcome: refuse("no"),
    }])
    .unwrap();
    // The server lied. It stored it, and shows it later.
    paper.take(&sent[0]);
    all(&mut bob);
    paper.show(&mut bob);
    assert!(bob.outgoing(START).unwrap().is_empty());
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["one"]);
    assert!(matches!(
        bob.report("script", 1).unwrap(),
        Some(Report::Logged(_))
    ));
}

#[test]
fn the_owner_seals_no_body_until_a_removal_is_in_the_log() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    note(&mut alice, "after", START).unwrap();
    alice.remove(MemberId(2), START).unwrap();
    assert_eq!(all(&mut alice), 0, "pending");
    assert!(alice.invite_member("Dora", START).is_err(), "a body too");
    let mut alice = reopen(alice);
    assert_eq!(all(&mut alice), 0, "pending, after a restart");

    let sent = alice.outgoing(START).unwrap();
    assert_eq!(sent.len(), 1);
    alice
        .receipts(&[Receipt {
            entry: hash_of(&sent[0]),
            outcome: refuse("no"),
        }])
        .unwrap();
    assert_eq!(all(&mut alice), 0, "refused");
    let mut alice = reopen(alice);
    assert_eq!(all(&mut alice), 0, "refused, after a restart");

    // It is tried again with a new key, and names the same member.
    assert!(alice.owner_duties(START).unwrap());
    let again = alice.outgoing(START).unwrap();
    let (
        Public::MemberRemoved {
            change: first,
            removed: before,
            ..
        },
        Public::MemberRemoved {
            change: second,
            removed: after,
            ..
        },
    ) = (public(&sent[0]), public(&again[0]))
    else {
        panic!("not removals");
    };
    assert_ne!(first.commitment, second.commitment);
    assert_eq!(before, after);

    // Either may turn up. Here it is the first, which was refused.
    paper.take(&sent[0]);
    paper.sync(&mut alice);
    assert!(alice.held().unwrap().is_none());
    assert_eq!(notes(&alice), ["after"]);
    assert!(!paper.has(MemberId(2)));
    // Bob holds the old key, and cannot read what came after.
    paper.show(&mut bob);
    assert!(notes(&bob).is_empty());
    assert!(note(&mut bob, "still here", START).is_err());
    assert_eq!(all(&mut bob), 0);
}

/// As two entries, a server could show the removal and hold the key back.
#[test]
fn a_removal_brings_the_new_key_by_itself() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut carols = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut carols);
    for replica in [&mut alice, &mut bob, &mut carols] {
        paper.sync(replica);
    }
    let old = bob.state().current_key().unwrap().number;
    alice.remove(carol, START).unwrap();
    paper.collect(&mut alice);
    let shown = paper.after(bob.state().seq());
    assert_eq!(shown.len(), 1, "that one entry");
    bob.apply(&shown).unwrap();
    note(&mut bob, "without Carol", START).unwrap();
    assert_eq!(all(&mut bob), 1);
    let sent = bob.outgoing(START).unwrap().remove(0);
    let entry = Envelope::parse(&sent.entry.0).unwrap();
    assert_eq!(entry.header.key, old + 1);
    // Carol takes the removal in too, and it holds nothing for her.
    carols.apply(&shown).unwrap();
    assert_eq!(carols.read_sealed(&entry), None);
    assert!(alice.apply(&shown).unwrap().halted.is_none());
    assert!(alice.read_sealed(&entry).unwrap().contains("without Carol"));
}

#[test]
fn a_removal_is_not_lost_behind_a_key_change() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut carols = paper.join(&dir.0.join("carol"), &link);
    paper.collect(&mut carols);
    paper.show(&mut alice);
    assert!(alice.owner_duties(START).unwrap(), "for Carol");
    alice.remove(MemberId(2), START).unwrap();
    note(&mut alice, "after", START).unwrap();
    paper.collect(&mut alice);
    paper.show(&mut alice);
    assert_eq!(all(&mut alice), 0, "a newer key, but Bob has it too");
    paper.sync(&mut alice);
    assert!(paper.has(carol) && !paper.has(MemberId(2)));
    assert_eq!(notes(&alice), ["after"]);
}

#[test]
fn only_the_person_gives_a_removal_up() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    note(&mut alice, "note", START).unwrap();
    alice.remove(MemberId(2), START).unwrap();
    let sent = alice.outgoing(START).unwrap();
    assert_eq!(give_up(&mut alice).remove, [MemberId(2)]);
    assert!(alice.outgoing(START).unwrap().is_empty());
    assert_eq!(all(&mut alice), 1);
    // A server that kept it can still use it, and that is valid.
    paper.take(&sent[0]);
    paper.sync(&mut alice);
    assert!(!paper.has(MemberId(2)));
    assert_eq!(notes(&alice), ["note"]);
    assert_eq!(alice.state().current_key().unwrap().number, 3);
    note(&mut alice, "again", START).unwrap();
    paper.sync(&mut alice);
    assert_eq!(notes(&alice), ["note", "again"], "with the key it brought");
}

#[test]
fn an_invite_that_ran_out_is_cancelled_with_a_new_key() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    let (carol, _, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let key = alice.state().current_key().unwrap().number;
    assert!(!alice.owner_duties(START + DAY - 1).unwrap());
    assert!(alice.owner_duties(START + DAY).unwrap());
    let sent = alice.outgoing(START + DAY).unwrap();
    let Public::MemberRemoved {
        cancelled, removed, ..
    } = public(&sent[0])
    else {
        panic!("not a removal");
    };
    assert_eq!((cancelled, removed), (vec![carol], vec![]));
    paper.sync(&mut alice);
    assert_eq!(alice.state().current_key().unwrap().number, key + 1);
}

#[test]
fn closing_waits_for_the_key_change_that_a_join_calls_for() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, link, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &link);
    paper.collect(&mut bob);
    paper.show(&mut alice);
    assert!(alice.close(START).is_err());
    paper.sync(&mut alice);
    alice.close(START).unwrap();
    paper.sync(&mut alice);
    assert!(paper.state.is_closed());
    assert!(!paper.state.key_is_older_than_a_join());
}

#[test]
fn a_script_that_repeats_itself_records_once() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    let mut record = |n| {
        bob.record(
            &Event {
                source: "ci".into(),
                n: Some(n),
                turn: 0,
                body: CleanBody::unchecked(r#"{"kind":"note","text":"x"}"#),
            },
            START,
        )
    };
    assert_eq!(record(1).unwrap(), Recorded::New { n: 1 });
    assert_eq!(record(1).unwrap(), Recorded::Duplicate { n: 1 });
    assert!(record(3).is_err(), "a gap");
    assert!(record(0).is_err());
    assert_eq!(record(2).unwrap(), Recorded::New { n: 2 });
}

#[test]
fn a_full_outbox_takes_nothing_more() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    let long = "x".repeat(65_000);
    let taken = (0..1_000)
        .take_while(|_| note(&mut bob, &long, START).is_ok())
        .count();
    assert_eq!(
        taken,
        (16 << 20) / (65_000 + r#"{"kind":"note","text":""}"#.len())
    );
}

#[test]
fn a_refused_member_key_is_sent_again_as_it_was() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, link, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &link);
    let first = bob.outgoing(START).unwrap();
    bob.receipts(&[Receipt {
        entry: hash_of(&first[0]),
        outcome: refuse("the server is full"),
    }])
    .unwrap();
    let mut bob = reopen(bob);
    let again = bob.outgoing(START).unwrap();
    assert_eq!(again.len(), 1, "without it this copy can never join");
    assert_eq!(again[0].entry, first[0].entry, "the same keys");
    paper.hand_over(&mut bob);
    assert!(paper.has(MemberId(2)));
}

#[test]
fn a_member_can_be_removed_from_a_closed_thread() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    alice.close(START).unwrap();
    paper.sync(&mut alice);
    assert!(paper.state.is_closed());
    alice.remove(MemberId(2), START).unwrap();
    // Refused once, and tried again like any other removal.
    let sent = alice.outgoing(START).unwrap();
    alice
        .receipts(&[Receipt {
            entry: hash_of(&sent[0]),
            outcome: refuse("no"),
        }])
        .unwrap();
    paper.sync(&mut alice);
    assert!(!paper.has(MemberId(2)));
    assert!(alice.held().unwrap().is_none());
    assert!(alice.invite_member("Dora", START).is_err());
    assert!(alice.close(START).is_err());
    assert!(note(&mut alice, "more", START).is_err());
}

#[test]
fn the_hold_for_a_key_change_lasts_until_the_new_key_is_in_the_log() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, link, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &link);
    paper.collect(&mut bob);
    paper.show(&mut alice);
    assert!(alice.owner_duties(START).unwrap());
    note(&mut alice, "after bob joined", START).unwrap();
    alice.apply(&[]).unwrap();
    assert_eq!(all(&mut alice), 0, "only the invite's key is there");
    paper.sync(&mut alice);
    assert_eq!(notes(&alice), ["after bob joined"]);
}

/// Stricter than a later key alone: the open invite could open the old one.
#[test]
fn the_hold_waits_for_every_invite_that_was_to_be_cancelled() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (carol, _, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let (dave, _, _) = alice.invite_member("Dave", START).unwrap();
    paper.sync(&mut alice);
    alice.remove(carol, START).unwrap();
    // This one is not in the entry that is on its way.
    alice.remove(dave, START).unwrap();
    note(&mut alice, "after", START).unwrap();
    paper.collect(&mut alice);
    paper.show(&mut alice);
    assert_eq!(alice.state().current_key().unwrap().number, 2);
    assert_eq!(all(&mut alice), 0, "Dave's invite is still open");
    paper.sync(&mut alice);
    assert_eq!(paper.state.invited().count(), 0);
    assert_eq!(notes(&alice), ["after"]);
}

#[test]
fn a_receipt_for_a_place_that_holds_another_entry_is_a_second_history() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "one", START).unwrap();
    all(&mut bob);
    let sent = bob.outgoing(START).unwrap();
    bob.receipts(&[Receipt {
        entry: hash_of(&sent[0]),
        outcome: Outcome::Stored { seq: 2 },
    }])
    .unwrap();
    assert_eq!(
        bob.meta().unwrap().halted,
        Some(Halt::TwoHistories { seq: 2 })
    );
}

#[test]
fn whoever_joined_is_new_until_a_person_was_told() {
    let dir = Dir::new();
    let (_, mut alice, _bob) = alice_and_bob(&dir);
    assert_eq!(alice.new_members().unwrap(), [MemberId(2)]);
    assert_eq!(
        alice.new_members().unwrap(),
        [MemberId(2)],
        "looking is not telling"
    );
    alice.greeted(MemberId(2)).unwrap();
    assert!(alice.new_members().unwrap().is_empty(), "told once");
}

#[test]
fn close_cannot_overtake_a_note_released_by_removal() {
    let dir = Dir::new();
    let (mut paper, mut alice, _) = alice_and_bob(&dir);
    alice.remove(MemberId(2), START).unwrap();
    note(&mut alice, "held", START).unwrap();
    assert_eq!(all(&mut alice), 0);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    assert!(!alice.owner_duties(START).unwrap());
    assert!(alice.held().unwrap().is_none());
    assert_eq!(alice.unsent().unwrap(), 1);
    assert!(alice.close(START).is_err(), "the note has not been sealed");
    assert_eq!(all(&mut alice), 1);
    assert!(alice.close(START).is_err(), "the note has not been logged");
    paper.sync(&mut alice);
    alice.close(START).unwrap();
    let mut other = Replica::open(&alice.dir(), alice.thread()).unwrap();
    assert!(note(&mut other, "too late", START).is_err());
    paper.sync(&mut alice);
    assert!(alice.state().is_closed());
    assert_eq!(notes(&alice), ["held"]);
    assert_eq!(alice.unsent().unwrap(), 0);
}
