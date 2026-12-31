//! What a refused entry can still do. The server may have kept it, so what
//! this machine seals instead takes the same place: one producer and `n`
//! holds one entry, and whichever is logged first shuts out the other.

use duet_protocol::thread::{
    entry::{Envelope, Header},
    public::Public,
    state::{Invalid, Refusal},
    wire::Outcome,
};

use super::{
    paper::{Paper, hash_of, refuse},
    *,
};
use crate::thread::replica::Outgoing;

fn alice_and_bob(dir: &Dir) -> (Paper, Replica, Replica) {
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let bob = paper.with_bob(&mut alice, &dir.0.join("bob"));
    (paper, alice, bob)
}

fn header(sent: &Outgoing) -> Header {
    Envelope::parse(&sent.entry.0).unwrap().header
}

/// Seal what waits, and give what would be sent.
fn sealed(replica: &mut Replica) -> Vec<Outgoing> {
    replica.seal(&|| START).unwrap();
    replica.outgoing(START).unwrap()
}

/// Tell `replica` that these were refused, though the server kept them.
fn refuse_all(replica: &mut Replica, sent: &[Outgoing]) {
    let receipts: Vec<Receipt> = sent
        .iter()
        .map(|sent| Receipt {
            entry: hash_of(sent),
            outcome: refuse("no"),
        })
        .collect();
    replica.receipts(&receipts).unwrap();
}

fn judged(paper: &Paper, sent: &Outgoing) -> Result<(), Refusal> {
    paper.state.check(&Envelope::parse(&sent.entry.0).unwrap())
}

#[test]
fn a_refused_entry_cannot_bring_back_what_was_redacted() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    let texts = ["password hunter2", "it follows", "and one more"];
    for text in texts {
        note(&mut bob, text, START).unwrap();
    }
    let kept = sealed(&mut bob);
    assert_eq!(kept.len(), 3);
    refuse_all(&mut bob, &kept[..1]);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), texts, "once each, in order");
    let last = bob.state().seq();
    for seq in last - 2..=last {
        bob.redact(seq, START).unwrap();
        paper.sync(&mut bob);
    }
    assert_eq!(notes(&bob), [""; 0]);
    // The server logs what it said it had refused, and what followed that.
    for old in &kept {
        assert_eq!(judged(&paper, old), Err(Invalid::Producer.into()));
    }
}

#[test]
fn a_retry_keeps_the_place_of_what_was_refused() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    for text in ["one", "two", "three"] {
        note(&mut bob, text, START).unwrap();
    }
    let mut before = sealed(&mut bob);
    for _ in 0..3 {
        refuse_all(&mut bob, &before[1..2]);
        let after = sealed(&mut bob);
        assert_eq!(after.len(), 3);
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(header(old).id, header(new).id);
        }
        assert_eq!(hash_of(&before[0]), hash_of(&after[0]), "not refused");
        assert_ne!(hash_of(&before[1]), hash_of(&after[1]));
        assert_eq!(header(&after[2]).prev, hash_of(&after[1]));
        before = after;
    }
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["one", "two", "three"]);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[test]
fn what_follows_a_refused_entry_that_was_logged_after_all_follows_that_one() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    for text in ["one", "two", "three"] {
        note(&mut bob, text, START).unwrap();
    }
    let kept = sealed(&mut bob);
    refuse_all(&mut bob, &kept);
    let retried = sealed(&mut bob);
    paper.take(&kept[0]);
    paper.show(&mut bob);
    let next = sealed(&mut bob);
    assert_eq!(next.len(), 2);
    assert_eq!(header(&next[0]).id, header(&kept[1]).id);
    assert_eq!(header(&next[0]).prev, hash_of(&kept[0]));
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["one", "two", "three"], "once each");
    for old in kept.iter().skip(1).chain(&retried) {
        assert_eq!(judged(&paper, old), Err(Invalid::Producer.into()));
    }
}

/// A copy of the machine, or the same one before a backup was put back.
#[test]
fn a_place_that_another_entry_took_is_left_with_a_new_producer() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "first", START).unwrap();
    paper.sync(&mut bob);
    let (path, thread) = (bob.dir(), bob.thread());
    drop(bob);
    let twin = dir.0.join("twin").join(thread.to_string());
    std::fs::create_dir_all(&twin).unwrap();
    for file in std::fs::read_dir(&path).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), twin.join(file.file_name())).unwrap();
    }
    let mut bob = Replica::open(&path, thread).unwrap();
    let mut twin = Replica::open(&twin, thread).unwrap();
    note(&mut twin, "from the twin", START).unwrap();
    note(&mut bob, "mine", START).unwrap();
    note(&mut bob, "mine too", START).unwrap();
    let mine = sealed(&mut bob);
    paper.sync(&mut twin);

    // The refusal alone says nothing about who has the place.
    let receipts = paper.collect(&mut bob);
    assert!(matches!(receipts[0].outcome, Outcome::Refused { .. }));
    assert_eq!(header(&sealed(&mut bob)[0]).id, header(&mine[0]).id);
    paper.show(&mut bob);
    let next = sealed(&mut bob);
    assert_ne!(header(&next[0]).id.producer, header(&mine[0]).id.producer);
    assert_eq!(header(&next[0]).id.n, 1);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["first", "from the twin", "mine", "mine too"]);
}

#[test]
fn a_removal_that_was_given_up_ends_with_the_next_control_entry() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    alice.remove(MemberId(2), START).unwrap();
    let kept = alice.outgoing(START).unwrap();
    give_up(&mut alice);
    assert_eq!(judged(&paper, &kept[0]), Ok(()), "it can still turn up");
    // A removal is valid in a closed thread, so only its place is against it.
    alice.close(START).unwrap();
    paper.sync(&mut alice);
    assert_eq!(judged(&paper, &kept[0]), Err(Invalid::Producer.into()));
}

/// An invite that was refused leaves its place to a removal, which the
/// server answers by logging the invite.
#[test]
fn a_removal_whose_place_was_taken_is_sealed_again() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    let (_, _, invite) = alice.invite_member("Carol", START).unwrap();
    let kept = alice.outgoing(START).unwrap();
    refuse_all(&mut alice, &kept);
    alice.remove(MemberId(2), START).unwrap();
    let removal = alice.outgoing(START).unwrap();
    assert_eq!(header(&removal[0]).id, header(&kept[0]).id);
    assert_eq!(alice.refusal(&invite).unwrap(), Some("no".into()));
    paper.take(&kept[0]);
    paper.show(&mut alice);
    assert!(alice.held().unwrap().is_some());
    assert!(alice.outgoing(START).unwrap().is_empty(), "it is dead");
    paper.sync(&mut alice);
    assert!(alice.held().unwrap().is_none());
    assert!(!paper.has(MemberId(2)));
    let open: Vec<_> = paper.state.invited().collect();
    assert!(open.is_empty(), "the late invite is cancelled too");
}

/// The same with a key change that was refused, and then takes the place of
/// one that cancels an invite.
#[test]
fn a_cancellation_whose_place_was_taken_is_sealed_again_with_a_new_key() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, bobs, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let (carol, _, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &bobs);
    paper.hand_over(&mut bob);
    paper.show(&mut alice);
    alice.owner_duties(START).unwrap();
    let change = alice.outgoing(START).unwrap();
    assert!(matches!(header(&change[0]).public, Public::KeyChanged(_)));
    refuse_all(&mut alice, &change);
    let cancels = |sent: &[Outgoing]| match header(&sent[0]).public {
        Public::MemberRemoved {
            cancelled, change, ..
        } => (cancelled, change.commitment),
        other => panic!("{other:?}"),
    };
    alice.remove(carol, START).unwrap();
    let (first, old) = cancels(&alice.outgoing(START).unwrap());
    paper.take(&change[0]);
    paper.show(&mut alice);
    note(&mut alice, "after", START).unwrap();
    assert!(alice.held().unwrap().is_some());
    alice.owner_duties(START).unwrap();
    let (second, new) = cancels(&sealed(&mut alice));
    assert_eq!((&first, &second), (&vec![carol], &vec![carol]));
    assert_ne!(old, new, "never the key of an earlier try");
    paper.sync(&mut alice);
    assert_eq!(paper.state.invited().count(), 0);
    assert_eq!(notes(&alice), ["after"]);
}

/// A key change is refused, and then its reader is removed. The server has
/// given her that key all the same, so the removal must not bring it again.
#[test]
fn a_removal_never_takes_the_key_of_a_refused_key_change() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut carols = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut carols);
    paper.show(&mut alice);
    alice.owner_duties(START).unwrap();
    let change = alice.outgoing(START).unwrap();
    let Public::KeyChanged(to_carol) = header(&change[0]).public else {
        panic!("not a key change");
    };
    refuse_all(&mut alice, &change);
    let thread = alice.thread();
    let number = alice.state().current_key().unwrap().number + 1;
    let hers = carols.my_keys().unwrap();
    let known = hers.unwrap_key(thread, carol, number, &to_carol).unwrap();

    alice.remove(carol, START).unwrap();
    let removal = alice.outgoing(START).unwrap();
    let Public::MemberRemoved { change, .. } = header(&removal[0]).public else {
        panic!("not a removal");
    };
    assert_ne!(change.commitment, known.commitment(thread).unwrap());
    paper.sync(&mut alice);
    paper.show(&mut bob);
    note(&mut bob, "without Carol", START).unwrap();
    let sent = sealed(&mut bob);
    let entry = Envelope::parse(&sent[0].entry.0).unwrap();
    assert_eq!(entry.header.key, number, "the same number, another key");
    assert_eq!(known.open_body(&entry), None);
    assert!(alice.read_sealed(&entry).unwrap().contains("without Carol"));
}

/// Whatever comes before, of either type, and whether it was refused or given
/// up: each entry that changes the key makes one of its own.
#[test]
fn every_entry_that_changes_the_key_makes_a_new_one() {
    let dir = Dir::new();
    let (mut paper, mut alice, _bob) = alice_and_bob(&dir);
    let (_, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let (dora, _, _) = alice.invite_member("Dora", START).unwrap();
    paper.sync(&mut alice);
    let mut carols = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut carols);
    paper.show(&mut alice);
    let mut keys = Vec::new();
    let mut seal = |alice: &mut Replica| {
        alice.owner_duties(START).unwrap();
        let sent = alice.outgoing(START).unwrap();
        let (is_removal, change) = match header(&sent[0]).public {
            Public::KeyChanged(change) => (false, change),
            Public::MemberRemoved { change, .. } => (true, change),
            other => panic!("{other:?}"),
        };
        assert!(!keys.contains(&change.commitment), "an earlier key again");
        keys.push(change.commitment);
        refuse_all(alice, &sent);
        is_removal
    };
    assert!(!seal(&mut alice) && !seal(&mut alice));
    alice.remove(dora, START).unwrap();
    assert!(seal(&mut alice) && seal(&mut alice), "a cancellation");
    alice.remove(MemberId(2), START).unwrap();
    assert!(seal(&mut alice) && seal(&mut alice), "a removal");
    // The join of Carol still calls for a new key.
    give_up(&mut alice);
    assert!(!seal(&mut alice) && !seal(&mut alice));
    assert_eq!(keys.len(), 8);
}

#[test]
fn a_server_that_refuses_for_ever_does_not_fill_the_disk() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "one", START).unwrap();
    for _ in 0..8 {
        let sent = sealed(&mut bob);
        assert_eq!(sent.len(), 1);
        refuse_all(&mut bob, &sent);
    }
    note(&mut bob, "two", START).unwrap();
    assert!(sealed(&mut bob).is_empty(), "no ninth seal or skipped slot");
    assert!(bob.is_stuck().unwrap());
    assert_eq!(bob.unsent().unwrap(), 2);
    let other = duet_protocol::thread::body::Content::Note {
        at: None,
        text: "other".into(),
    };
    let event = Event {
        source: "other".into(),
        n: None,
        turn: 0,
        body: CleanBody::unchecked(&serde_json::to_string(&other).unwrap()),
    };
    bob.record(&event, START).unwrap();
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["other"]);
    let file = rusqlite::Connection::open(bob.dir().join("thread.db")).unwrap();
    let count = "SELECT count(*) FROM outbox";
    let rows: i64 = file.query_row(count, [], |row| row.get(0)).unwrap();
    assert_eq!(rows, 8);
}

#[test]
fn the_oldest_refused_seal_still_identifies_the_erased_note() {
    for attempts in [8, 9] {
        let dir = Dir::new();
        let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
        note(&mut bob, "original", START).unwrap();
        let first = sealed(&mut bob).remove(0);
        for attempt in 1..=attempts {
            let sent = sealed(&mut bob);
            if attempt <= 8 {
                assert_eq!(sent.len(), 1);
            }
            for entry in &sent {
                assert_eq!(header(entry).id, header(&first).id);
            }
            refuse_all(&mut bob, &sent);
        }

        // Only the first seal was logged. Bob first sees it without its body.
        assert!(matches!(paper.take(&first).outcome, Outcome::Stored { .. }));
        paper.show(&mut alice);
        let seq = alice.state().seq();
        alice.redact(seq, START).unwrap();
        paper.sync(&mut alice);
        let original = &mut paper.log[seq as usize - 1];
        *original = Envelope::parse(original).unwrap().bytes_without_body();
        let mut bob = Replica::open(&bob.dir(), bob.thread()).unwrap();
        paper.show(&mut bob);
        assert!(notes(&bob).is_empty());
        paper.sync(&mut bob);
        paper.show(&mut alice);
        assert_eq!(
            notes(&alice),
            Vec::<String>::new(),
            "after {attempts} attempts"
        );
        assert_eq!(bob.unsent().unwrap(), 0);
    }
}

fn full(replica: &mut Replica, sent: &Outgoing) {
    use duet_protocol::thread::wire::{Problem, ProblemCode};
    replica
        .receipts(&[Receipt {
            entry: hash_of(sent),
            outcome: Outcome::Refused {
                problem: Problem {
                    code: ProblemCode::Full,
                    message: "no space".into(),
                    retry_after: None,
                },
            },
        }])
        .unwrap();
}

#[test]
fn full_reuses_the_seal_until_there_is_space() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "waiting", START).unwrap();
    note(&mut bob, "follower", START).unwrap();
    let original = sealed(&mut bob);
    let first = &original[0];
    for _ in 0..12 {
        full(&mut bob, first);
        refuse_all(&mut bob, &original[1..]);
        bob = Replica::open(&bob.dir(), bob.thread()).unwrap();
        let batch = sealed(&mut bob);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[1].entry, original[1].entry);
        assert_eq!(hash_of(&batch[0]), hash_of(first), "Full changed the seal");
        assert_eq!(batch[0].entry, first.entry);
    }
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["waiting", "follower"]);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[test]
fn full_retries_under_a_new_key_in_the_same_place() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    let (_, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    paper.show(&mut bob);
    note(&mut bob, "waiting", START).unwrap();
    let first = sealed(&mut bob).remove(0);
    full(&mut bob, &first);
    assert_eq!(bob.outgoing(START).unwrap().len(), 1);
    let mut carol = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut carol);
    paper.sync(&mut alice);
    paper.show(&mut bob);
    let retry = sealed(&mut bob).remove(0);
    assert_eq!(header(&retry).id, header(&first).id);
    assert!(header(&retry).key > header(&first).key);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["waiting"]);
}

#[test]
fn dropping_a_stopped_text_keeps_only_unsealed_followers() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    for text in ["first", "already sealed"] {
        note(&mut bob, text, START).unwrap();
    }
    let first = sealed(&mut bob);
    assert!(bob.entries_to_drop(1).is_err());
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    note(&mut bob, "unsealed", START).unwrap();
    let items = bob.entries_to_drop(1).unwrap();
    assert_eq!(items, [1, 2]);
    assert!(bob.drop_stopped(&[1]).is_err());
    bob.drop_stopped(&items).unwrap();
    assert!(bob.drop_stopped(&items).is_err());
    assert_eq!(
        bob.report("script", 1).unwrap(),
        Some(crate::thread::replica::Report::Dropped)
    );
    assert_eq!(bob.unsent().unwrap(), 1);
    let next = sealed(&mut bob);
    assert_eq!(header(&next[0]).id, header(&first[0]).id);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["unsealed"]);
    assert!(judged(&paper, &first[0]).is_err());
}

#[test]
fn close_with_the_confirmed_number_of_local_notes() {
    let dir = Dir::new();
    let (mut paper, mut alice, _) = alice_and_bob(&dir);
    note(&mut alice, "over quota", START).unwrap();
    let sent = sealed(&mut alice);
    full(&mut alice, &sent[0]);
    let pending = alice.pending_text().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(alice.close(START).is_err());
    let mut other = Replica::open(&alice.dir(), alice.thread()).unwrap();
    note(&mut other, "new arrival", START).unwrap();
    assert!(alice.close_confirmed(START, &pending).is_err());
    let pending = alice.pending_text().unwrap();
    assert_eq!(pending.len(), 2);
    alice.close_confirmed(START, &pending).unwrap();
    assert_eq!(other.seal(&|| START).unwrap(), 0);
    let batch = other.outgoing(START).unwrap();
    assert_eq!(batch.len(), 1);
    assert!(matches!(header(&batch[0]).public, Public::Closed));
    paper.sync(&mut other);
    paper.sync(&mut alice);
    assert!(paper.state.is_closed());
    assert!(notes(&alice).is_empty());
    assert!(alice.is_stuck().unwrap());
}

#[test]
fn a_stopped_batch_still_limits_all_sources_until_a_person_drops_text() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut guest = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut guest);
    paper.sync(&mut alice);
    paper.show(&mut bob);
    // Only Bob is kept behind the removal.
    alice.remove(carol, START).unwrap();
    paper.sync(&mut alice);
    let old = bob.state().current_key().unwrap().number;
    assert!(paper.state.current_key().unwrap().number > old);
    for _ in 0..100 {
        note(&mut bob, "first source", START).unwrap();
    }
    let first = sealed(&mut bob);
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        assert_eq!(batch.len(), 100);
        refuse_all(&mut bob, &batch);
    }
    let other = duet_protocol::thread::body::Content::Note {
        at: None,
        text: "other".into(),
    };
    let event = Event {
        source: "other".into(),
        n: None,
        turn: 0,
        body: CleanBody::unchecked(&serde_json::to_string(&other).unwrap()),
    };
    bob.record(&event, START).unwrap();
    bob.record(&event, START).unwrap();
    let mut bob = Replica::open(&bob.dir(), bob.thread()).unwrap();
    assert!(
        sealed(&mut bob).is_empty(),
        "more than one batch under the old key"
    );
    assert!(bob.is_stuck().unwrap());

    // Releasing just the last slot allows just one more old-key seal.
    let last = bob.entries_to_drop(100).unwrap();
    bob.drop_stopped(&last).unwrap();
    let extra = sealed(&mut bob);
    assert_eq!(extra.len(), 1);
    assert_eq!(header(&extra[0]).key, old);
    for entry in first.into_iter().take(99) {
        assert!(matches!(paper.take(&entry).outcome, Outcome::Stored { .. }));
    }
    paper.show(&mut bob);
    assert_eq!(
        bob.unsent().unwrap(),
        2,
        "the oldest seals are still recognized"
    );
    paper.sync(&mut bob);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[test]
fn a_stopped_note_and_its_followers_explain_how_to_resume() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "first", START).unwrap();
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    note(&mut bob, "second", START).unwrap();
    let status = crate::thread::show::status(&mut bob, START).unwrap();
    assert!(
        status.contains("stopped") && status.contains("thread drop"),
        "{status}"
    );
    for n in [1, 2] {
        let Some(crate::thread::replica::Report::Waiting(Some(why))) =
            bob.report("script", n).unwrap()
        else {
            panic!("no reason for {n}")
        };
        assert!(
            why.contains("stopped") && why.contains("eight") && why.contains("thread drop"),
            "{why}"
        );
    }
}

#[test]
fn a_stopped_follower_can_retry_when_its_predecessor_is_known() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    for text in ["first", "second", "third"] {
        note(&mut bob, text, START).unwrap();
    }
    let first = sealed(&mut bob);
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    paper.take(&first[0]);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["first", "second", "third"]);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[test]
fn close_after_interruption_resumes_the_queued_close() {
    let dir = Dir::new();
    let (mut paper, mut alice, _) = alice_and_bob(&dir);
    let queued = alice.close(START).unwrap();
    let mut again = Replica::open(&alice.dir(), alice.thread()).unwrap();
    assert_eq!(again.close(START).unwrap(), queued);
    paper.sync(&mut again);
    assert!(paper.state.is_closed());
}

#[test]
fn a_removal_holds_already_sealed_content_waiting_for_space() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob) = alice_and_bob(&dir);
    note(&mut alice, "waiting for room", START).unwrap();
    let first = sealed(&mut alice).remove(0);
    full(&mut alice, &first);
    let mut sender = Replica::open(&alice.dir(), alice.thread()).unwrap();
    alice.remove(MemberId(2), START).unwrap();
    let batch = sender.outgoing(START).unwrap();
    assert_eq!(batch.len(), 1, "content overtook the removal");
    assert!(matches!(
        header(&batch[0]).public,
        Public::MemberRemoved { .. }
    ));
    paper.collect(&mut sender);
    paper.show(&mut sender);
    let after = sealed(&mut sender);
    assert_eq!(after.len(), 1);
    assert!(header(&after[0]).key > header(&first).key);
    paper.sync(&mut sender);
    paper.show(&mut bob);
    assert_eq!(notes(&sender), ["waiting for room"]);
    assert!(notes(&bob).is_empty());
}

#[test]
fn drop_previews_each_signed_text_and_its_source_before_asking() {
    let dir = Dir::new();
    let (_, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "first line\n\u{1b}[2Jsecond line", START).unwrap();
    note(
        &mut bob,
        &format!("following {}end marker", "ä".repeat(300)),
        START,
    )
    .unwrap();
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    note(&mut bob, "kept unsealed", START).unwrap();
    let items = bob.entries_to_drop(1).unwrap();
    let prompt = crate::thread::show::drop_question(&bob, &items).unwrap();
    let (preview, _) = prompt.split_once("Drop local entry").unwrap();
    assert!(
        preview.contains("script") && preview.contains("first line"),
        "{prompt}"
    );
    assert!(preview.contains("following ä"));
    assert!(preview.lines().all(|line| line.contains("script")));
    assert!(!preview.contains("end marker"));
    assert!(!preview.contains("kept unsealed"));
    assert!(!preview.contains('\u{1b}'));
    assert_eq!(preview.lines().count(), 2);
}

#[test]
fn close_allows_a_subset_but_no_replacement_of_confirmed_notes() {
    let dir = Dir::new();
    let (mut paper, mut alice, _) = alice_and_bob(&dir);
    let mut other = Replica::open(&alice.dir(), alice.thread()).unwrap();
    note(&mut alice, "first", START).unwrap();
    note(&mut alice, "second", START).unwrap();
    let agreed = alice.pending_text().unwrap();
    let first = sealed(&mut other);
    paper.take(&first[0]);
    paper.show(&mut other);
    note(&mut other, "replacement", START).unwrap();
    assert_eq!(alice.pending_text().unwrap().len(), agreed.len());
    assert!(
        alice.close_confirmed(START, &agreed).is_err(),
        "equal count, different ids"
    );
    let agreed = alice.pending_text().unwrap();
    paper.take(&first[1]);
    paper.show(&mut other);
    assert_eq!(alice.pending_text().unwrap().len(), 1);
    alice.close_confirmed(START, &agreed).unwrap();
    paper.sync(&mut alice);
    assert!(alice.state().is_closed());
    assert_eq!(notes(&alice), ["first", "second"]);
}

#[test]
fn a_receipt_during_drop_confirmation_protects_the_whole_suffix() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "first", START).unwrap();
    note(&mut bob, "second", START).unwrap();
    let original = sealed(&mut bob);
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    let mut other = Replica::open(&bob.dir(), bob.thread()).unwrap();
    let agreed = bob.entries_to_drop(1).unwrap();
    assert_eq!(agreed.len(), 2);
    other.receipts(&[paper.take(&original[0])]).unwrap();
    assert!(bob.drop_stopped(&agreed).is_err());
    assert_eq!(bob.unsent().unwrap(), 2);
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["first", "second"]);
}

#[test]
fn a_late_dropped_seal_releases_a_stopped_replacement() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "dropped", START).unwrap();
    let old = sealed(&mut bob);
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        refuse_all(&mut bob, &batch);
    }
    let agreed = bob.entries_to_drop(1).unwrap();
    bob.drop_stopped(&agreed).unwrap();
    note(&mut bob, "replacement", START).unwrap();
    note(&mut bob, "follower", START).unwrap();
    for _ in 0..8 {
        let batch = sealed(&mut bob);
        assert_eq!(header(&batch[0]).id, header(&old[0]).id);
        refuse_all(&mut bob, &batch);
    }
    assert!(sealed(&mut bob).is_empty());
    let stale = bob.entries_to_drop(2).unwrap();
    paper.take(&old[0]);
    paper.show(&mut bob);
    assert!(bob.drop_stopped(&stale).is_err());
    assert!(bob.stopped_notices().unwrap().is_empty());
    paper.sync(&mut bob);
    assert_eq!(notes(&bob), ["dropped", "replacement", "follower"]);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[test]
fn status_explains_why_a_full_note_waits() {
    let dir = Dir::new();
    let (mut paper, _, mut bob) = alice_and_bob(&dir);
    note(&mut bob, "local note", START).unwrap();
    let batch = sealed(&mut bob);
    full(&mut bob, &batch[0]);
    let status = crate::thread::show::status(&mut bob, START).unwrap();
    assert!(status.contains("waiting for space"), "{status}");
    assert!(status.contains("1 entry is not in the log"), "{status}");
    bob.receipts(&[paper.take(&batch[0])]).unwrap();
    assert!(
        !crate::thread::show::status(&mut bob, START)
            .unwrap()
            .contains("waiting for space")
    );
}
