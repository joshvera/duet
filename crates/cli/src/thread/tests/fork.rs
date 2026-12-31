//! A dishonest server that shows two members two histories, each valid. The
//! format cannot prevent it, so these tests hold on to what it costs and to
//! what shows it.

use duet_protocol::thread::{MemberId, limits::BATCH_ENTRIES, state::Timing};

use super::{paper::Paper, *};
use crate::thread::{replica::Halt, show};

/// Alice, Bob and Carol, all up to date.
fn three(dir: &Dir) -> (Paper, Replica, Replica, Replica) {
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let mut bob = paper.with_bob(&mut alice, &dir.0.join("bob"));
    let (_, link, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    let mut carol = paper.join(&dir.0.join("carol"), &link);
    paper.hand_over(&mut carol);
    for replica in [&mut alice, &mut bob, &mut carol] {
        paper.sync(replica);
    }
    (paper, alice, bob, carol)
}

#[test]
fn a_removal_can_be_hidden_for_good_and_only_the_log_hash_shows_it() {
    let dir = Dir::new();
    let (mut honest, mut alice, mut bob, mut carol) = three(&dir);
    let mut forked = honest.clone();
    alice.remove(MemberId(3), START).unwrap();
    honest.sync(&mut alice);
    let removed_at = alice.new_removals().unwrap()[0];
    assert!(!honest.has(MemberId(3)));

    // Bob gets a receipt for every entry and sees each in the log, so his
    // machine keeps every duty and seals batch after batch.
    let texts: Vec<String> = (0..3 * BATCH_ENTRIES)
        .map(|n| format!("note {n}"))
        .collect();
    for text in &texts {
        note(&mut bob, text, START).unwrap();
    }
    forked.sync(&mut bob);
    assert_eq!(bob.unsent().unwrap(), 0, "more than one batch");
    note(&mut carol, "from Carol", START).unwrap();
    forked.sync(&mut carol);
    let read = notes(&carol);
    assert_eq!(read[..texts.len()], texts, "Carol reads all of it");
    forked.show(&mut bob);
    assert_eq!(notes(&bob).last().unwrap(), "from Carol", "and is believed");
    let last = bob.entries(bob.state().seq() - 1, 1).unwrap().remove(0);
    assert_eq!(last.timing, Timing::default(), "nothing marks it");
    assert_eq!(bob.warning().unwrap(), None);

    // Only this tells: the same place, and another hash.
    let hash = |replica: &Replica| replica.state().log_hash(removed_at).unwrap();
    assert_ne!(hash(&alice), hash(&bob));
    let (owners, _) = bob.newest_of_owner().unwrap().unwrap();
    assert!(owners < removed_at, "nothing newer of the owner's is there");

    // The server can never join the two again.
    let next = honest.after(removed_at - 1);
    let applied = bob.apply(&next).unwrap();
    assert_eq!(applied.halted, Some(Halt::TwoHistories { seq: removed_at }));
}

/// The same with a real server, that goes on from two copies of its disk, and
/// what `duet thread` shows each person.
#[tokio::test]
async fn what_people_are_shown_when_a_removal_is_hidden() {
    let mut world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    let mut carol = world.join("carol", &link).await.unwrap();
    for replica in [&mut alice, &mut bob, &mut carol] {
        world.sync(replica).await.unwrap();
    }
    let before = alice.state().seq();
    world.copy_disk("fork").await;

    alice.remove(MemberId(3), world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let removed_at = alice.new_removals().unwrap()[0];
    let notice = show::removal(&alice, removed_at).unwrap();
    note(&mut alice, "without Carol", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();

    world.serve("fork").await;
    world.wait(3 * DAY);
    for text in ["one", "two"] {
        note(&mut bob, text, world.time()).unwrap();
        world.sync(&mut bob).await.unwrap();
        world.sync(&mut carol).await.unwrap();
    }
    note(&mut carol, "and three", world.time()).unwrap();
    world.sync(&mut carol).await.unwrap();
    world.sync(&mut bob).await.unwrap();
    assert_eq!(notes(&carol), ["one", "two", "and three"]);

    // Bob is shown a thread in which all is well, and Carol is in it. All
    // there is to see is that Alice has been silent.
    let now = world.time();
    let bobs = show::status(&mut bob, now).unwrap();
    let shown: Vec<&str> = bobs.lines().collect();
    let (seq, head) = (bob.state().seq(), bob.state().head());
    assert_eq!(shown[1], format!("entry {seq}, log hash {head}"));
    assert_eq!(
        shown[2],
        format!("the owner's newest entry here is {before}, 3 days ago")
    );
    assert_eq!(shown.len(), 6, "nothing after the three members: {bobs}");
    assert!(shown[5].starts_with("  m3 (Carol): fingerprint "), "{bobs}");
    let last = bob.entries(seq - 1, 1).unwrap().remove(0);
    let line = show::entry(&last, &bob.names().unwrap(), now);
    assert!(line.contains("and three") && !line.contains('!'), "{line}");

    // At the removal itself, `status --at` prints another hash than the
    // owner's client told her. One entry earlier it would print the same.
    assert!(notice.contains(&format!("--at {removed_at}\n")), "{notice}");
    let hers = show::log_hash(&alice, removed_at).unwrap().to_string();
    let his = show::log_hash(&bob, removed_at).unwrap().to_string();
    assert!(notice.contains(&hers) && !notice.contains(&his), "{notice}");
    let earlier = removed_at - 1;
    assert_eq!(
        show::log_hash(&alice, earlier).unwrap(),
        show::log_hash(&bob, earlier).unwrap()
    );

    // Alice sees Bob silent, and his client stops once it meets her server.
    world.serve("server").await;
    world.sync(&mut alice).await.unwrap();
    assert_eq!(notes(&alice), ["without Carol"]);
    let stopped = world.sync(&mut bob).await.unwrap_err().to_string();
    assert!(
        stopped.contains("this server showed a second history"),
        "{stopped}"
    );
}

/// A server that hides the removal by showing nothing gives itself away.
#[tokio::test]
async fn a_teammate_without_the_entry_is_told_that_it_is_not_shown() {
    let world = World::new().await;
    let (mut alice, bob) = world.pair().await;
    alice.remove(MemberId(2), world.time()).unwrap();
    let held = show::status(&mut alice, world.time()).unwrap();
    assert!(
        held.contains("The removal of m2 (Bob) is not in the log yet"),
        "{held}"
    );
    world.sync(&mut alice).await.unwrap();
    let seq = alice.new_removals().unwrap()[0];
    let why = show::log_hash(&bob, seq).unwrap_err().to_string();
    assert!(why.contains("the server is not showing it here"), "{why}");
}

/// With one history a server can still keep a removal from everyone, the
/// owner included. That limits nobody but the owner, who is told.
#[test]
fn a_removal_that_nobody_is_shown_holds_back_only_the_owner() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob, mut carol) = three(&dir);
    alice.remove(MemberId(3), START).unwrap();
    note(&mut alice, "from Alice", START).unwrap();
    let count = 2 * BATCH_ENTRIES;
    for n in 0..count {
        note(&mut bob, &format!("note {n}"), START).unwrap();
    }
    paper.sync(&mut bob);
    paper.show(&mut carol);
    assert_eq!(notes(&carol).len(), count, "more than one batch");
    paper.show(&mut alice);
    assert_eq!(alice.seal(&|| START).unwrap(), 0);
    let told = show::status(&mut alice, START).unwrap();
    let waits = "The removal of m3 (Carol) is not in the log yet, so this machine shares nothing.";
    assert!(told.contains(waits), "{told}");
}

#[test]
fn the_owner_is_given_what_teammates_compare_after_a_removal() {
    let dir = Dir::new();
    let (mut paper, mut alice, mut bob, _) = three(&dir);
    alice.remove(MemberId(3), START).unwrap();
    assert!(alice.new_removals().unwrap().is_empty(), "not in the log");
    paper.sync(&mut alice);
    paper.sync(&mut bob);
    let seq = alice.new_removals().unwrap()[0];
    let told = show::removal(&alice, seq).unwrap();
    // As Bob's machine prints it: all 32 bytes.
    let hash = bob.state().log_hash(seq).unwrap().to_string();
    assert_eq!(hash.len(), 64);
    assert!(told.contains(&hash), "{told}");
    let command = format!("duet thread status {} --at {seq}", alice.thread());
    assert!(told.contains(&command), "{told}");
    assert!(told.contains("removed m3 (Carol)"), "{told}");
    // It waits on disk until a person was there to see it.
    let (path, thread) = (alice.dir(), alice.thread());
    drop(alice);
    let mut alice = Replica::open(&path, thread).unwrap();
    assert_eq!(alice.new_removals().unwrap(), [seq]);
    alice.removal_shown(seq).unwrap();
    assert!(alice.new_removals().unwrap().is_empty());
    assert!(bob.new_removals().unwrap().is_empty(), "the owner's only");
}

#[tokio::test]
async fn status_tells_how_old_the_owners_newest_entry_is() {
    let world = World::new().await;
    let (alice, mut bob) = world.pair().await;
    let (seq, at) = bob.newest_of_owner().unwrap().unwrap();
    assert_eq!((seq, at), (alice.state().seq(), world.time()));
    world.wait(3 * DAY);
    note(&mut bob, "still here", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    let told = show::owner_age(&bob, world.time()).unwrap().unwrap();
    let expected = format!("the owner's newest entry here is {seq}, 3 days ago");
    assert_eq!(told, expected);
}

/// The server's clock is its own word. An entry that it dates ahead would
/// look new for as long.
#[tokio::test]
async fn an_entry_did_not_arrive_later_than_it_was_fetched() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let now = world.time();
    // Fewer than the days after which a server deletes an idle thread.
    world.wait(5 * DAY);
    note(&mut alice, "dated ahead", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let slow = Arc::new(AtomicU64::new(now + DAY));
    let mut session = Session::open(&mut bob, &world.remote(), &clock(&slow))
        .await
        .unwrap();
    session.settle().await.unwrap();
    session.close().await;
    assert_eq!(notes(&bob), ["dated ahead"]);
    let (_, at) = bob.newest_of_owner().unwrap().unwrap();
    assert_eq!(at, now + DAY);
}
