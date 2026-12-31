//! Who is out with a removal, and who stays: whoever joins after it was
//! queued goes, since with a leaked link that can be the one who is removed.

use duet_protocol::thread::{
    entry::Envelope,
    public::Public,
    state::Member,
    wire::{Outcome, Receipt},
};

use super::{
    paper::{Paper, hash_of, refuse},
    *,
};
use crate::thread::{crypto::Invite, link::Link, replica::Outgoing, show};

const BOB: MemberId = MemberId(2);

/// Alice, Bob, and an invite for Carol that is still open.
fn start(dir: &Dir) -> (Paper, Replica, MemberId, Link) {
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    paper.with_bob(&mut alice, &dir.0.join("bob"));
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    (paper, alice, carol, link)
}

fn reopen(replica: Replica) -> Replica {
    let (dir, thread) = (replica.dir(), replica.thread());
    drop(replica);
    Replica::open(&dir, thread).unwrap()
}

/// The two lists of the removal that waits to be sent.
fn lists(alice: &mut Replica) -> (Vec<MemberId>, Vec<MemberId>) {
    let sent = alice.outgoing(START).unwrap();
    assert_eq!(sent.len(), 1);
    match Envelope::parse(&sent[0].entry.0).unwrap().header.public {
        Public::MemberRemoved {
            cancelled, removed, ..
        } => (cancelled, removed),
        other => panic!("not a removal: {other:?}"),
    }
}

fn joins(paper: &mut Paper, dir: &Dir, name: &str, link: &Link) -> Replica {
    let mut replica = paper.join(&dir.0.join(name), link);
    paper.collect(&mut replica);
    replica
}

#[test]
fn whoever_joins_after_a_removal_was_queued_is_out_too() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    note(&mut alice, "after", START).unwrap();
    alice.remove(BOB, START).unwrap();
    assert_eq!(lists(&mut alice), (vec![carol], vec![BOB]));
    let mut alice = reopen(alice);
    let mut carols = joins(&mut paper, &dir, "carol", &link);
    let receipts = paper.collect(&mut alice);
    assert!(matches!(receipts[0].outcome, Outcome::Refused { .. }));
    paper.show(&mut alice);
    let mut alice = reopen(alice);
    assert_eq!(alice.seal(&|| START).unwrap(), 0, "Bob is not out yet");
    assert!(alice.owner_duties(START).unwrap(), "without asking first");
    assert_eq!(lists(&mut alice), (vec![], vec![BOB, carol]));
    assert!(alice.dropped().unwrap().is_empty(), "not before it is so");
    paper.sync(&mut alice);
    assert!(!paper.has(carol) && !paper.has(BOB));
    assert_eq!(notes(&alice), ["after"]);
    paper.show(&mut carols);
    assert!(notes(&carols).is_empty());
    assert!(note(&mut carols, "still here", START).is_err());

    // The owner is told once, also after a restart, and can invite her again.
    let mut alice = reopen(alice);
    assert_eq!(alice.dropped().unwrap(), [carol]);
    let told = show::dropped(&alice.names().unwrap(), carol);
    assert!(
        told.starts_with("m3 (Carol) joined while a removal, ")
            && told.ends_with("they need a new invite."),
        "{told}"
    );
    alice.dropped_told(carol).unwrap();
    assert!(alice.dropped().unwrap().is_empty());
    let (again, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    joins(&mut paper, &dir, "again", &link);
    paper.sync(&mut alice);
    assert!(paper.has(again));
}

#[test]
fn whoever_was_there_when_a_removal_was_queued_stays() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    joins(&mut paper, &dir, "carol", &link);
    paper.sync(&mut alice);
    let (dora, link, _) = alice.invite_member("Dora", START).unwrap();
    paper.sync(&mut alice);
    alice.remove(BOB, START).unwrap();
    let mut alice = reopen(alice);
    // Somebody else is late. That must not take Carol along, nor may she
    // make room for them.
    joins(&mut paper, &dir, "dora", &link);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    let mut alice = reopen(alice);
    alice.owner_duties(START).unwrap();
    assert_eq!(lists(&mut alice), (vec![], vec![BOB, dora]));
    paper.sync(&mut alice);
    assert!(paper.has(carol) && !paper.has(dora));
    assert_eq!(alice.dropped().unwrap(), [dora]);
}

/// The first removal can only be signed once a key change is in the log.
/// What counts is when it was asked for.
#[test]
fn a_removal_that_could_not_be_signed_yet_was_queued_all_the_same() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    joins(&mut paper, &dir, "carol", &link);
    paper.show(&mut alice);
    let key = |alice: &Replica| alice.state().current_key().unwrap().number;
    let old = key(&alice);
    let (dora, link, _) = {
        paper.sync(&mut alice);
        assert_eq!(key(&alice), old + 1);
        alice.invite_member("Dora", START).unwrap()
    };
    paper.sync(&mut alice);
    let (eve, eves, _) = alice.invite_member("Eve", START).unwrap();
    paper.sync(&mut alice);
    joins(&mut paper, &dir, "dora", &link);
    paper.show(&mut alice);
    assert!(alice.owner_duties(START).unwrap(), "a key for Dora");
    alice.remove(BOB, START).unwrap();
    let sent = alice.outgoing(START).unwrap();
    let first = Envelope::parse(&sent[0].entry.0).unwrap().header.public;
    assert!(matches!(first, Public::KeyChanged(_)), "one at a time");
    joins(&mut paper, &dir, "eve", &eves);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    let mut alice = reopen(alice);
    alice.owner_duties(START).unwrap();
    assert_eq!(lists(&mut alice).1, [BOB, eve]);
    paper.sync(&mut alice);
    assert!(paper.has(carol) && paper.has(dora) && !paper.has(eve));
}

#[test]
fn whoever_uses_an_invite_after_it_was_cancelled_is_out_again() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    note(&mut alice, "after", START).unwrap();
    alice.remove(carol, START).unwrap();
    assert_eq!(lists(&mut alice), (vec![carol], vec![]));
    let mut carols = joins(&mut paper, &dir, "carol", &link);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    let mut alice = reopen(alice);
    assert_eq!(alice.seal(&|| START).unwrap(), 0, "the link is in use");
    alice.owner_duties(START).unwrap();
    assert_eq!(lists(&mut alice), (vec![], vec![carol]));
    paper.sync(&mut alice);
    assert!(paper.has(BOB) && !paper.has(carol));
    assert!(alice.held().unwrap().is_none());
    assert_eq!(notes(&alice), ["after"]);
    paper.show(&mut carols);
    assert!(notes(&carols).is_empty());
    assert_eq!(alice.dropped().unwrap(), [carol]);
}

/// Holding back is not enough: the owner's machine goes on trying, whatever
/// is refused and whatever else changes the key, until the invite and whoever
/// used it are gone.
#[test]
fn a_cancellation_is_tried_again_until_whoever_used_the_invite_is_gone() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, bobs, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    joins(&mut paper, &dir, "bob", &bobs);
    paper.show(&mut alice);
    // A key for Bob, which the server only says that it refused.
    alice.owner_duties(START).unwrap();
    let change = refused(&mut alice);
    alice.remove(carol, START).unwrap();
    note(&mut alice, "after", START).unwrap();

    // Refused, and tried again after a restart, without anyone asking.
    let again = |mut alice: Replica, wanted: (Vec<MemberId>, Vec<MemberId>)| {
        for _ in 0..3 {
            assert_eq!(lists(&mut alice), wanted);
            refused(&mut alice);
            alice = reopen(alice);
            assert_eq!(alice.seal(&|| START).unwrap(), 0, "it holds back");
            assert!(alice.owner_duties(START).unwrap(), "and tries again");
        }
        alice
    };
    let mut alice = again(alice, (vec![carol], vec![]));

    // Another new key is in the log, with the invite still open.
    paper.take(&change);
    paper.show(&mut alice);
    assert_eq!(alice.state().current_key().unwrap().number, 2);
    alice.owner_duties(START).unwrap();
    let mut alice = again(alice, (vec![carol], vec![]));

    // Now somebody uses it. The invite is gone, and they are not.
    joins(&mut paper, &dir, "carol", &link);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    assert_eq!(alice.state().invited().count(), 0);
    alice.owner_duties(START).unwrap();
    let mut alice = again(alice, (vec![], vec![carol]));
    paper.sync(&mut alice);
    assert!(paper.has(BOB) && !paper.has(carol));
    assert!(alice.held().unwrap().is_none());
    assert_eq!(notes(&alice), ["after"]);
    assert!(!alice.owner_duties(START).unwrap(), "that is the end of it");
}

/// Bob's join calls for a new key, and so does Carol's. While her invite is
/// being cancelled, neither may bring a plain key change: it would be wrapped
/// for her. A cancellation has a key for Bob, and none for her.
#[test]
fn no_key_change_gives_a_key_to_whoever_used_a_cancelled_invite() {
    for change_is_on_its_way in [false, true] {
        let dir = Dir::new();
        let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
        let (_, bobs, _) = alice.invite_member("Bob", START).unwrap();
        paper.sync(&mut alice);
        let (carol, link, _) = alice.invite_member("Carol", START).unwrap();
        paper.sync(&mut alice);
        joins(&mut paper, &dir, "bob", &bobs);
        paper.show(&mut alice);
        if change_is_on_its_way {
            // From before the cancellation, so it has no key for Carol.
            assert!(alice.owner_duties(START).unwrap());
        }
        alice.remove(carol, START).unwrap();
        joins(&mut paper, &dir, "carol", &link);
        let first = refused(&mut alice);
        let (is_plain, readers) = key_change(&first);
        assert_eq!(is_plain, change_is_on_its_way);
        assert_eq!(readers, [MemberId::OWNER, BOB]);
        paper.show(&mut alice);
        assert!(alice.state().key_is_older_than_a_join());

        for _ in 0..3 {
            alice = reopen(alice);
            assert!(alice.owner_duties(START).unwrap());
            let sent = refused(&mut alice);
            assert_eq!(key_change(&sent), (false, vec![MemberId::OWNER, BOB]));
        }
        paper.sync(&mut alice);
        assert!(paper.has(BOB) && !paper.has(carol));
        assert!(alice.held().unwrap().is_none());
        assert!(!alice.state().key_is_older_than_a_join());
    }
}

/// Whether an entry only changes the key, and whom it gives the new one.
fn key_change(sent: &Outgoing) -> (bool, Vec<MemberId>) {
    let (is_plain, change) = match Envelope::parse(&sent.entry.0).unwrap().header.public {
        Public::KeyChanged(change) => (true, change),
        Public::MemberRemoved { change, .. } => (false, change),
        other => panic!("no key change: {other:?}"),
    };
    let readers = change.wraps.iter().map(|wrap| wrap.member).collect();
    (is_plain, readers)
}

/// Tell `alice` that the one entry she sends was refused, and return it.
fn refused(alice: &mut Replica) -> Outgoing {
    let mut sent = alice.outgoing(START).unwrap();
    assert_eq!(sent.len(), 1);
    let sent = sent.remove(0);
    let receipt = Receipt {
        entry: hash_of(&sent),
        outcome: refuse("no"),
    };
    alice.receipts(&[receipt]).unwrap();
    sent
}

/// What a link opens for whoever also has the server's data, with no join
/// that anyone could see: all that is written under the key in its record.
#[test]
fn a_link_opens_what_is_written_under_its_own_key_until_it_is_cancelled() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    let record = paper.records.iter().find(|r| r.member == carol).unwrap();
    let key = Invite::new(link.thread, link.secret.clone())
        .open_record(record)
        .unwrap();
    let last = |paper: &Paper| Envelope::parse(paper.log.last().unwrap()).unwrap();
    note(&mut alice, "after the invite", START).unwrap();
    paper.sync(&mut alice);
    let text = key.open_body(&last(&paper)).unwrap();
    assert!(String::from_utf8_lossy(&text).contains("after the invite"));

    alice.remove(carol, START).unwrap();
    note(&mut alice, "after the cancellation", START).unwrap();
    paper.sync(&mut alice);
    assert_eq!(
        notes(&alice),
        ["after the invite", "after the cancellation"]
    );
    assert!(key.open_body(&last(&paper)).is_none());
}

/// Giving the removal up keeps the late guest, and the next one is a new one.
#[test]
fn a_removal_that_was_given_up_drops_nobody() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    alice.remove(BOB, START).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    give_up(&mut alice);
    paper.sync(&mut alice);
    assert!(paper.has(BOB) && paper.has(carol));
    alice.remove(BOB, START).unwrap();
    assert_eq!(lists(&mut alice), (vec![], vec![BOB]), "she is there now");
    paper.sync(&mut alice);
    assert!(paper.has(carol));
    assert!(alice.dropped().unwrap().is_empty());
}

/// Whom the owner removes by name is not offered a new invite.
#[test]
fn a_late_guest_who_is_removed_by_name_is_no_news() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    alice.remove(BOB, START).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    paper.collect(&mut alice);
    paper.show(&mut alice);
    alice.remove(carol, START).unwrap();
    paper.sync(&mut alice);
    assert!(!paper.has(carol) && !paper.has(BOB));
    assert!(alice.dropped().unwrap().is_empty());
}

/// What `duet thread remove` does first. Carol joined while Alice's machine was
/// off, and nobody else is to blame for that.
#[tokio::test]
async fn whoever_joined_while_the_owner_was_away_stays_if_the_owner_syncs_first() {
    let mut world = World::new().await;
    let (mut alice, _bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    let mut carol = world.join("carol", &link).await.unwrap();
    let is_there = |replica: &Replica| {
        let carol = replica.state().member(MemberId(3));
        matches!(carol, Some(Member::Keyed { .. }))
    };
    assert!(!is_there(&alice));
    let remote = world.remote();
    flows::bring_up_to_date(&mut alice, &remote, &world.clock())
        .await
        .unwrap();
    assert!(is_there(&alice));
    alice.remove(BOB, world.time()).unwrap();
    note(&mut alice, "after", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    assert!(is_there(&alice) && alice.dropped().unwrap().is_empty());
    world.sync(&mut carol).await.unwrap();
    assert_eq!(notes(&carol), ["after"]);

    // With no server to ask, that fails, and the removal is queued anyway.
    world.serving.abort();
    let _ = (&mut world.serving).await;
    let synced = flows::bring_up_to_date(&mut alice, &remote, &world.clock()).await;
    assert!(synced.is_err());
    alice.remove(MemberId(3), world.time()).unwrap();
    assert!(alice.held().unwrap().is_some());
}

/// The same through a real server: Alice asks while she is offline, and Carol
/// joins before Alice's machine connects.
#[tokio::test]
async fn a_late_guest_is_out_with_the_next_sync() {
    let mut world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    alice.remove(BOB, world.time()).unwrap();
    let mut carol = world.join("carol", &link).await.unwrap();
    world.restart().await;
    let mut alice = reopen(alice);
    note(&mut alice, "after", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    assert!(alice.held().unwrap().is_none());
    assert_eq!(notes(&alice), ["after"]);
    let out = |id| matches!(alice.state().member(id), Some(Member::Removed));
    assert!(out(BOB) && out(MemberId(3)));
    assert_eq!(alice.dropped().unwrap(), [MemberId(3)]);
    for replica in [&mut bob, &mut carol] {
        assert!(
            world.sync(replica).await.is_err(),
            "the server refuses them"
        );
        assert!(notes(replica).is_empty());
    }
}

/// The same for an invite that is cancelled while Alice is offline. One sync
/// is enough: the first try is refused, and the next one takes the guest out.
#[tokio::test]
async fn whoever_used_a_cancelled_invite_is_out_with_the_next_sync() {
    let mut world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    alice.remove(MemberId(3), world.time()).unwrap();
    let mut carol = world.join("carol", &link).await.unwrap();
    world.restart().await;
    let mut alice = reopen(alice);
    note(&mut alice, "after", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    assert!(alice.held().unwrap().is_none());
    let state = alice.state();
    assert!(matches!(state.member(MemberId(3)), Some(Member::Removed)));
    assert!(matches!(state.member(BOB), Some(Member::Keyed { .. })));
    assert_eq!(alice.dropped().unwrap(), [MemberId(3)]);
    assert!(world.sync(&mut carol).await.is_err());
    assert!(notes(&carol).is_empty());
    world.sync(&mut bob).await.unwrap();
    assert_eq!(notes(&bob), ["after"]);
}

#[test]
fn give_up_between_duties_and_seal_still_requires_the_new_key() {
    let dir = Dir::new();
    let (mut paper, mut alice, _, link) = start(&dir);
    alice.remove(BOB, START).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    paper.show(&mut alice);
    note(&mut alice, "held", START).unwrap();
    let mut other = Replica::open(&alice.dir(), alice.thread()).unwrap();
    let asked = other.unlogged().unwrap().unwrap();
    alice.owner_duties(START).unwrap();
    other.give_up(&asked).unwrap();
    assert!(alice.state().key_is_older_than_a_join());
    assert_eq!(
        alice.seal(&|| START).unwrap(),
        0,
        "the join still needs a key"
    );
    paper.sync(&mut alice);
    assert!(!alice.state().key_is_older_than_a_join());
    assert!(paper.has(BOB));
    assert_eq!(notes(&alice), ["held"]);
}

#[test]
fn a_join_seen_before_sending_close_gets_its_key_first() {
    let dir = Dir::new();
    let (mut paper, mut alice, _, link) = start(&dir);
    let close = alice.close(START).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    assert!(
        alice
            .outgoing_for(START, paper.state.seq(), true)
            .unwrap()
            .is_empty()
    );
    paper.show(&mut alice);
    let mut alice = reopen(alice);
    assert!(alice.state().key_is_older_than_a_join());
    assert!(alice.owner_duties(START).unwrap());
    paper.sync(&mut alice);
    assert!(
        !alice.state().key_is_older_than_a_join(),
        "close preempted the change"
    );
    assert!(!alice.state().is_closed());
    assert!(alice.refusal(&close).unwrap().is_some());
    alice.close(START).unwrap();
    paper.sync(&mut alice);
    assert!(alice.state().is_closed());
}

#[test]
fn a_join_displaces_close_but_keeps_a_later_removal() {
    let dir = Dir::new();
    let (mut paper, mut alice, carol, link) = start(&dir);
    alice.close(START).unwrap();
    alice.remove(BOB, START).unwrap();
    let mut sender = Replica::open(&alice.dir(), alice.thread()).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    paper.show(&mut alice);
    // No duties between the other handle learning the join and this send.
    assert!(sender.outgoing(START).unwrap().is_empty());
    paper.sync(&mut sender);
    assert!(!paper.has(BOB) && !paper.has(carol));
    assert!(!sender.state().is_closed());
    assert!(!sender.state().key_is_older_than_a_join());
    assert!(sender.held().unwrap().is_none());
}

#[test]
fn a_displaced_close_in_flight_can_still_be_logged() {
    let dir = Dir::new();
    let (mut paper, mut alice, _, link) = start(&dir);
    let close = alice.close(START).unwrap();
    let sent = alice.outgoing(START).unwrap();
    joins(&mut paper, &dir, "carol", &link);
    let mut other = Replica::open(&alice.dir(), alice.thread()).unwrap();
    paper.show(&mut other);
    let receipt = paper.take(&sent[0]);
    let message = alice.refusal(&close).unwrap().unwrap();
    assert!(message.contains("may still"), "{message}");
    alice.receipts(&[receipt]).unwrap();
    paper.sync(&mut alice);
    assert!(alice.state().is_closed());
}
