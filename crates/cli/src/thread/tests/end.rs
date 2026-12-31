//! The end of a thread, by a clock that the test moves, and with a server
//! that carries on regardless.

use duet_protocol::thread::{
    MemberId,
    limits::{MAX_END_AHEAD_SECS, MAX_LIFE_SECS},
    turn::{Claim, ClaimAnswer, ClaimId, ClaimKind, SessionId},
};

use super::{entries::follow, paper::Paper, *};

const END: u64 = START + 30 * DAY;

fn claim(id: u8) -> Claim {
    Claim {
        claim: ClaimId([id; 16]),
        session: SessionId([1; 16]),
        seen: 0,
        continues: 0,
        kind: ClaimKind::Typed,
        soon: false,
    }
}

#[test]
fn nothing_is_sealed_or_sent_at_the_end() {
    let dir = Dir::new();
    let (_, mut alice) = Paper::with_alice(&dir.0);
    note(&mut alice, "one", END - 1).unwrap();
    note(&mut alice, "two", END - 1).unwrap();
    let ticks = std::cell::Cell::new(END - 1);
    // The clock is read before each entry, not once for all of them.
    let sealed = alice.seal(&|| ticks.replace(END)).unwrap();
    assert_eq!(sealed, 1);
    assert_eq!(alice.outgoing(END - 1).unwrap().len(), 1);
    assert!(alice.outgoing(END).unwrap().is_empty());
    assert!(note(&mut alice, "three", END).is_err());
    assert!(alice.invite_member("Bob", END).is_err());
    assert!(alice.redact(1, END).is_err());
    assert!(alice.close(END).is_err());
    assert!(!alice.owner_duties(END).unwrap());
    assert_eq!(
        alice.label().unwrap().as_deref(),
        Some("parser"),
        "readable"
    );
}

/// The server's clock is far behind, so only the clients keep the end.
#[tokio::test]
async fn a_client_keeps_the_end_with_a_server_that_does_not() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    let ours = Arc::new(AtomicU64::new(END - 1));
    let clock = clock(&ours);
    let remote = world.remote();

    let mut session = Session::open(&mut bob, &remote, &clock).await.unwrap();
    let answer = session.claim(claim(1)).await.unwrap();
    assert!(matches!(answer, ClaimAnswer::Granted { .. }));
    note(session.replica, "in time", END - 1).unwrap();
    session.settle().await.unwrap();
    note(session.replica, "too late", END - 1).unwrap();
    note(&mut alice, "unseen", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    ours.store(END, Ordering::Relaxed);
    let seq = session.replica.state().seq();
    assert!(session.step().await.is_err());
    assert!(session.claim(claim(2)).await.is_err());
    assert_eq!(session.replica.state().seq(), seq, "nothing is taken in");
    drop(session);
    let error = Session::open(&mut bob, &remote, &clock).await.err();
    assert!(error.unwrap().to_string().contains("ended"));
    assert_eq!(notes(&bob), ["in time"]);

    let home = world.home("carol");
    let error = flows::join(&home, &link, &clock).await.err().unwrap();
    assert!(format!("{error:#}").contains("ended"), "{error:#}");
    ours.store(END - 1, Ordering::Relaxed);
    assert!(flows::join(&home, &link, &clock).await.is_ok());
}

#[tokio::test]
async fn the_server_refuses_and_deletes_a_thread_at_its_end() {
    let world = World::with(Limits {
        idle_secs: 60 * DAY,
        requests_per_minute: 100_000,
        ..Limits::default()
    })
    .await;
    let (_alice, mut bob) = world.pair().await;
    world.wait(END - 1 - START);
    note(&mut bob, "in time", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    // Bob's clock is slow, and the server's is not.
    let slow = Arc::new(AtomicU64::new(END - 1));
    world.wait(1);
    let opened = Session::open(&mut bob, &world.remote(), &clock(&slow)).await;
    assert!(opened.is_err());
}

#[tokio::test]
async fn a_server_creates_no_thread_with_an_end_that_is_over_or_too_far() {
    let world = World::new().await;
    let remote = world.remote();
    let now = world.time();
    for (end, fine) in [
        (0, false),
        (now, false),
        (now + 1, true),
        (now + MAX_END_AHEAD_SECS, true),
        (now + MAX_END_AHEAD_SECS + 1, false),
        (now + 60 * DAY, false),
        (u64::MAX, false),
    ] {
        let created = Blob(Forge::new(end).log[0].clone());
        let answer = remote.create(&world.token, created).await;
        assert_eq!(answer.is_ok(), fine, "{end}");
    }
}

#[test]
fn a_client_stops_thirty_days_after_it_stored_the_first_entry() {
    let dir = Dir::new();
    for end in [START + 60 * DAY, u64::MAX] {
        let forge = Forge::new(end);
        let mut replica = follow(&dir, &forge, end);
        let last = START + MAX_LIFE_SECS;
        note(&mut replica, "x", last - 1).unwrap();
        assert!(note(&mut replica, "x", last).is_err(), "{end}");
    }
    let replica = follow(&dir, &Forge::new(0), 0);
    assert!(replica.meta().unwrap().blocked(1).is_some());
}

#[test]
fn an_entry_that_arrives_after_the_end_is_still_valid() {
    let dir = Dir::new();
    let mut forge = Forge::new(START + 1);
    forge.push(&forge.note(MemberId::OWNER));
    let replica = follow(&dir, &forge, START + 1);
    assert_eq!(replica.state().seq(), 2);
    assert_eq!(replica.meta().unwrap().halted, None);
}
