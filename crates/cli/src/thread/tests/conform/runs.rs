//! The runs. Each is checked against the model as a whole.

use duet_protocol::thread::turn::LEASE_SECS;

use super::{Kind::*, *};

const fn granted(turn: u64) -> ClaimAnswer {
    ClaimAnswer::Granted { turn }
}

#[tokio::test]
async fn a_takeover() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("takeover", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    bob.hear().await;
    bob.prompt().await;
    // Bob's agent goes on, and Alice's ends. Its release comes too late to
    // take the turn from Bob.
    assert!(bob.heed().await.is_none());
    let release = alice.heed().await.unwrap();
    alice.send(release).await;
    let release = bob.finish();
    bob.send(release).await;
    alice.hear().await;
    assert_eq!(alice.session.turn.holder, None);
    run.conforms(&["take_claim", "hear_grant", "obey", "take_release"]);
}

#[tokio::test]
async fn two_claims_at_once() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("two_claims_at_once", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    let (first, second) = (alice.submit(Typed), bob.submit(Typed));
    let (one, two) = tokio::join!(alice.claim(first), bob.claim(second));
    let (winner, loser) = match (one, two) {
        (ClaimAnswer::Granted { turn: 1 }, ClaimAnswer::Moved) => (&mut alice, &mut bob),
        (ClaimAnswer::Moved, ClaimAnswer::Granted { turn: 1 }) => (&mut bob, &mut alice),
        both => panic!("{both:?}"),
    };
    winner.begin(1);
    // Both people typed, so the other one asks again and takes over.
    assert_eq!(loser.ask_again().await, granted(2));
    loser.begin(2);
    assert!(winner.heed().await.is_some());
    run.conforms(&["take_claim", "ask_again", "obey"]);
}

#[tokio::test]
async fn a_retried_claim() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("retried_claim", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    let claim = alice.submit(Typed);
    // The first answer is lost.
    alice.send(ClientMessage::Claim(claim)).await;
    assert_eq!(alice.claim(claim).await, granted(1));
    alice.begin(1);
    bob.hear().await;
    bob.prompt().await;
    // A late one gets the same answer and takes nothing back, also if it had
    // seen the turn it would take.
    for seen in [0, 2] {
        let again = Claim { seen, ..claim };
        alice.send(ClientMessage::Claim(again)).await;
    }
    assert!(alice.heed().await.is_some());
    assert_eq!(alice.session.turn.holder, Some(bob.me));
    run.conforms(&["take_claim", "obey"]);
}

#[tokio::test]
async fn a_withdrawn_claim() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("withdrawn_claim", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    // Alice's claim gets lost on the way, and her hook waits no longer.
    let late = alice.submit(Typed);
    let withdrawal = alice.go_without();
    alice.start();
    alice.send(withdrawal).await;
    assert_eq!(alice.claim(late).await, ClaimAnswer::Over);
    // Bob's withdrawal is the one that comes too late, so he has a turn.
    let claim = bob.submit(Typed);
    let withdrawal = bob.go_without();
    bob.start();
    bob.send(ClientMessage::Claim(claim)).await;
    bob.send(withdrawal).await;
    assert!(bob.heed().await.is_none(), "it is his own turn");
    bob.begin(1);
    assert!(alice.heed().await.is_some(), "she worked without a turn");
    run.conforms(&["go_without", "take_withdraw", "take_claim", "obey"]);
}

#[tokio::test]
async fn late_and_repeated_releases() {
    let world = World::new().await;
    let (mut alices, _) = world.pair().await;
    let run = Run::new("late_releases", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    alice.prompt().await;
    let first = alice.finish();
    // Her next prompt is faster than the end of the one before.
    alice.hear().await;
    alice.prompt().await;
    let held = alice.recorder.lock().unwrap().turn;
    assert_eq!((held.number, held.holder), (1, Some(alice.me)));
    alice.send(first.clone()).await;
    alice.send(first.clone()).await;
    assert_eq!(alice.recorder.lock().unwrap().turn, held);
    let second = alice.finish();
    alice.send(second.clone()).await;
    alice.send(second).await;
    alice.send(first).await;
    alice.hear().await;
    assert_eq!(alice.session.turn.holder, None);
    run.conforms(&["finish", "take_claim", "take_release"]);
}

#[tokio::test]
async fn a_claim_after_its_release() {
    let world = World::new().await;
    let (mut alices, _) = world.pair().await;
    let run = Run::new("claim_after_release", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let claim = alice.submit(Typed);
    // Neither the claim nor its withdrawal arrives before all is done.
    let withdrawal = alice.go_without();
    alice.start();
    let release = alice.finish();
    alice.send(release).await;
    alice.send(withdrawal).await;
    assert_eq!(alice.claim(claim).await, ClaimAnswer::Over);
    assert_eq!(alice.recorder.lock().unwrap().turn.number, 0);
    run.conforms(&["go_without", "finish", "take_release"]);
}

#[tokio::test]
async fn a_renewal_after_the_end() {
    let world = World::new().await;
    let (mut alices, _) = world.pair().await;
    let run = Run::new("renewal_after_the_end", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    alice.prompt().await;
    let renewal = alice.renewal();
    assert!(alice.renew(renewal).await);
    let late = alice.renewal();
    let release = alice.finish();
    alice.send(release).await;
    assert!(!alice.renew(late).await);
    run.conforms(&["send_renew", "take_renew", "take_release"]);
}

#[tokio::test]
async fn a_message_that_was_meant_for_an_earlier_turn() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("message_for_an_earlier_turn", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    bob.hear().await;
    bob.prompt().await;
    // Alice adds to what her agent does. It is about to be stopped.
    alice.hear().await;
    let claim = alice.submit(Typed);
    assert_eq!((claim.seen, claim.continues), (2, 1));
    assert_eq!(alice.claim(claim).await, ClaimAnswer::Moved);
    let withdrawal = alice.go_without();
    alice.send(withdrawal).await;
    let release = alice.heed().await.unwrap();
    alice.send(release).await;
    assert!(bob.heed().await.is_none());
    run.conforms(&["take_claim", "go_without", "take_withdraw", "obey"]);
}

#[tokio::test]
async fn what_nobody_typed_takes_over_nothing() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("nobody_typed", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    bob.hear().await;
    for kind in [Auto, Queued] {
        let claim = bob.submit(kind);
        assert_eq!(bob.claim(claim).await, ClaimAnswer::Held);
        let withdrawal = bob.go_without();
        bob.send(withdrawal).await;
        // It runs beside Alice's turn, and what was queued comes after it.
        bob.start();
        let release = bob.finish();
        bob.send(release).await;
    }
    let release = alice.finish();
    alice.send(release).await;
    bob.hear().await;
    let claim = bob.submit(Auto);
    assert_eq!(bob.claim(claim).await, granted(2));
    run.conforms(&["submit", "go_without", "take_claim"]);
}

#[tokio::test]
async fn a_stop() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("stop", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    // Bob's agent works beside it, without a turn.
    bob.hear().await;
    bob.submit(Typed);
    let withdrawal = bob.go_without();
    bob.send(withdrawal).await;
    bob.start();
    assert!(bob.stop().await);
    let late = alice.renewal();
    assert!(!alice.renew(late).await);
    for seat in [&mut alice, &mut bob] {
        let release = seat.heed().await.unwrap();
        seat.send(release).await;
    }
    // The same stop again ends nothing newer.
    alice.prompt().await;
    bob.send(ClientMessage::Stop { turn: 1 }).await;
    assert!(alice.heed().await.is_none());
    assert_eq!(alice.session.turn.number, 3);
    run.conforms(&["ask_stop", "take_stop", "take_renew", "obey"]);
}

#[tokio::test]
async fn an_expired_lease() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("expired_lease", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    world.wait(LEASE_SECS + 1);
    // Nobody claimed since, so she has it again.
    let renewal = alice.renewal();
    assert!(alice.renew(renewal).await);
    world.wait(LEASE_SECS + 1);
    bob.hear().await;
    while bob.session.turn.holder.is_some() {
        bob.step().await;
    }
    // It is free, so also what nobody typed may have it.
    let claim = bob.submit(Auto);
    assert_eq!(bob.claim(claim).await, granted(2));
    bob.begin(2);
    let late = alice.renewal();
    assert!(!alice.renew(late).await);
    assert!(alice.heed().await.is_some());
    run.conforms(&["expire", "take_renew", "take_claim", "obey"]);
}

#[tokio::test]
async fn a_server_that_starts_again() {
    let mut world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("restart", alices.thread());
    let (claim, withdrawn, me);
    {
        let mut alice = run.seat(&world, "alice", &mut alices).await;
        let mut bob = run.seat(&world, "bob", &mut bobs).await;
        claim = alice.prompt().await;
        bob.hear().await;
        withdrawn = bob.submit(Typed);
        let withdrawal = bob.go_without();
        bob.send(withdrawal).await;
        me = alice.me;
    }
    world.restart().await;
    let mut session = Session::open(&mut alices, &world.remote(), &world.clock())
        .await
        .unwrap();
    assert_eq!(session.claim(claim).await.unwrap(), granted(1));
    while session.turn.holder != Some(me) {
        session.step().await.unwrap();
    }
    let mut other = Session::open(&mut bobs, &world.remote(), &world.clock())
        .await
        .unwrap();
    assert_eq!(other.claim(withdrawn).await.unwrap(), ClaimAnswer::Over);
    // One that ran out before stays out, until its agent reports in.
    world.wait(LEASE_SECS + 1);
    while session.turn.holder.is_some() {
        session.step().await.unwrap();
    }
    session.close().await;
    other.close().await;
    world.restart().await;
    let mut session = Session::open(&mut alices, &world.remote(), &world.clock())
        .await
        .unwrap();
    assert_eq!(session.claim(claim).await.unwrap(), granted(1));
    run.conforms(&["take_claim", "take_withdraw", "expire"]);
}

/// A turn that was finished stays so: a renewal from before that, which
/// arrives after the server started again, does not bring it back.
#[tokio::test]
async fn a_finished_turn_stays_finished_when_the_server_starts_again() {
    let mut world = World::new().await;
    let (mut alices, _) = world.pair().await;
    let run = Run::new("restart_finished", alices.thread());
    let late;
    {
        let mut alice = run.seat(&world, "alice", &mut alices).await;
        alice.prompt().await;
        late = alice.renewal();
        let release = alice.finish();
        alice.send(release).await;
    }
    world.restart().await;
    let mut session = Session::open(&mut alices, &world.remote(), &world.clock())
        .await
        .unwrap();
    session.send(&late).await.unwrap();
    let held = loop {
        if let Step::Renewed(1, held) = session.step().await.unwrap() {
            break held;
        }
    };
    assert!(!held);
    run.conforms(&["take_release", "take_renew"]);
}

/// The check can fail: the same run with one thing in it changed is none of
/// the model's.
#[tokio::test]
async fn a_run_that_breaks_a_rule_is_rejected() {
    let world = World::new().await;
    let (mut alices, mut bobs) = world.pair().await;
    let run = Run::new("rejected", alices.thread());
    let mut alice = run.seat(&world, "alice", &mut alices).await;
    let mut bob = run.seat(&world, "bob", &mut bobs).await;
    alice.prompt().await;
    bob.hear().await;
    bob.prompt().await;
    run.conforms(&["take_claim"]);
    let lines = run.recorder.lock().unwrap().trace.lines();
    let check = |lines: &[String]| {
        spock_trace::check_str(MODEL, Some("recorded"), &lines.join("\n")).map(|_| ())
    };
    assert!(check(&lines).is_ok());
    // Bob's claim never saw Alice's turn.
    let blind: Vec<String> = lines
        .iter()
        .map(|line| line.replace(r#""seen":1"#, r#""seen":0"#))
        .collect();
    assert_ne!(blind, lines);
    assert!(check(&blind).is_err());
    // The last step went missing before another.
    let mut gap = lines;
    gap.remove(1);
    assert!(check(&gap).is_err());
}
