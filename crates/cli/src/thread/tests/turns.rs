//! Turns over the network: claims at once, takeovers, leases, removals.

use duet_protocol::thread::turn::{
    Claim, ClaimAnswer, ClaimId, ClaimKind, Holder, LEASE_SECS, SessionId, Turn,
};

use super::*;

const ALICE: MemberId = MemberId(1);
const BOB: MemberId = MemberId(2);

fn claim(id: u8, session: u8, seen: u64) -> Claim {
    Claim {
        claim: ClaimId([id; 16]),
        session: SessionId([session; 16]),
        seen,
        continues: 0,
        kind: ClaimKind::Typed,
        soon: false,
    }
}

async fn pair(world: &World) -> (Forge, Vec<Socket>) {
    let mut forge = Forge::new(START + 30 * DAY);
    let bob = forge.invite();
    forge.join(bob);
    let sockets = world.upload(&forge).await;
    (forge, sockets)
}

/// Send, and wait for the answer that `find` knows.
async fn ask<T>(
    socket: &mut Socket,
    message: ClientMessage,
    find: impl Fn(ServerMessage) -> Option<T>,
) -> T {
    socket.send(&message).await.unwrap();
    wait(socket, find).await
}

async fn wait<T>(socket: &mut Socket, find: impl Fn(ServerMessage) -> Option<T>) -> T {
    let found = async {
        loop {
            if let Some(found) = find(socket.receive().await.unwrap()) {
                return found;
            }
        }
    };
    let patience = std::time::Duration::from_secs(20);
    tokio::time::timeout(patience, found).await.unwrap()
}

fn answered(message: ServerMessage) -> Option<ClaimAnswer> {
    match message {
        ServerMessage::Claimed { answer, .. } => Some(answer),
        _ => None,
    }
}

async fn turn(socket: &mut Socket, number: u64) -> Turn {
    wait(socket, |message| match message {
        ServerMessage::Turn { turn } if turn.number >= number => Some(turn),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn of_two_claims_at_once_one_is_granted_and_everyone_hears_whose() {
    let world = World::new().await;
    let (forge, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    let (first, second) = (claim(1, 1, 0), claim(2, 2, 0));
    let (one, two) = tokio::join!(
        ask(&mut alice, ClientMessage::Claim(first), answered),
        ask(&mut bob, ClientMessage::Claim(second), answered),
    );
    let granted = |answer| matches!(answer, ClaimAnswer::Granted { turn: 1 });
    assert_ne!(granted(one), granted(two), "{one:?} {two:?}");
    assert!([one, two].contains(&ClaimAnswer::Moved));
    let holder = if granted(one) { ALICE } else { BOB };
    // Asking again gives the same answer, and does not take over twice.
    let same = match holder {
        ALICE => ask(&mut alice, ClientMessage::Claim(first), answered).await,
        _ => ask(&mut bob, ClientMessage::Claim(second), answered).await,
    };
    assert_eq!(same, ClaimAnswer::Granted { turn: 1 });
    // Whoever connects hears whose turn it is.
    let mut fresh = world.connect_at(&forge, BOB, 0).await;
    assert_eq!(turn(&mut fresh, 1).await.holder.unwrap().member, holder);
}

#[tokio::test]
async fn a_takeover_reaches_a_holder_who_was_offline() {
    let world = World::new().await;
    let (forge, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    let granted = ask(&mut alice, ClientMessage::Claim(claim(1, 1, 0)), answered).await;
    assert_eq!(granted, ClaimAnswer::Granted { turn: 1 });
    assert_eq!(turn(&mut bob, 1).await.holder.unwrap().member, ALICE);
    drop(alice);
    let granted = ask(&mut bob, ClientMessage::Claim(claim(2, 2, 1)), answered).await;
    assert_eq!(granted, ClaimAnswer::Granted { turn: 2 });
    // Alice comes back, and hears of it at once.
    let mut alice = world.connect_at(&forge, ALICE, 0).await;
    let now = turn(&mut alice, 0).await;
    let holder = Holder {
        member: BOB,
        session: SessionId([2; 16]),
    };
    assert_eq!((now.number, now.holder), (2, Some(holder)));
    let mine = Holder {
        member: ALICE,
        session: SessionId([1; 16]),
    };
    assert!(now.ends_work_of(mine, 1));
    assert!(now.ends_work_of(mine, 0), "also work without a turn");
    let renew = ClientMessage::Renew {
        session: SessionId([1; 16]),
        turn: 1,
    };
    let held = ask(&mut alice, renew, |message| match message {
        ServerMessage::Renewed { held, .. } => Some(held),
        _ => None,
    });
    assert!(!held.await);
}

#[tokio::test]
async fn a_lease_that_runs_out_frees_the_turn() {
    let world = World::new().await;
    let (_, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    ask(&mut alice, ClientMessage::Claim(claim(1, 1, 0)), answered).await;
    turn(&mut bob, 1).await;
    world.wait(LEASE_SECS + 1);
    let free = wait(&mut bob, |message| match message {
        ServerMessage::Turn { turn } => Some(turn),
        _ => None,
    });
    assert_eq!(free.await.holder, None);
}

#[tokio::test]
async fn a_claim_that_arrives_after_its_withdrawal_takes_over_nothing() {
    let world = World::new().await;
    let (_, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    let granted = ask(&mut alice, ClientMessage::Claim(claim(1, 1, 0)), answered).await;
    assert_eq!(granted, ClaimAnswer::Granted { turn: 1 });
    let withdraw = |id| ClientMessage::Withdraw {
        claim: ClaimId([id; 16]),
    };
    let over = ask(&mut bob, withdraw(2), answered).await;
    assert_eq!(over, ClaimAnswer::Over);
    let late = ask(&mut bob, ClientMessage::Claim(claim(2, 2, 1)), answered).await;
    assert_eq!(late, ClaimAnswer::Over);
    // Too late to withdraw: its adapter hears that it has a turn to finish.
    let had = ask(&mut alice, withdraw(1), answered).await;
    assert_eq!(had, ClaimAnswer::Granted { turn: 1 });
}

#[tokio::test]
async fn an_entry_of_a_turn_that_is_over_is_stored_as_late() {
    let world = World::new().await;
    let (forge, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    ask(&mut alice, ClientMessage::Claim(claim(1, 1, 0)), answered).await;
    ask(&mut bob, ClientMessage::Claim(claim(2, 2, 1)), answered).await;
    let mut header = forge.header(ALICE, Public::Content);
    header.turn = 1;
    let entry = Blob(forge.seal(header, b"{}"));
    let message = ClientMessage::Append {
        entries: vec![entry],
    };
    let receipts = append(&mut alice, &message).await;
    assert!(matches!(receipts[0].outcome, Outcome::Stored { .. }));
    let late = wait(&mut bob, |message| match message {
        ServerMessage::Entries { entries } => Some(entries[0].late),
        _ => None,
    });
    assert!(late.await);
}

#[tokio::test]
async fn a_removed_member_loses_the_turn_and_the_connection() {
    let world = World::new().await;
    let (forge, mut sockets) = pair(&world).await;
    let mut bob = sockets.pop().unwrap();
    let mut alice = sockets.pop().unwrap();
    ask(&mut bob, ClientMessage::Claim(claim(1, 2, 0)), answered).await;
    turn(&mut alice, 1).await;
    let message = ClientMessage::Append {
        entries: vec![Blob(forge.plain(ALICE, forge.removal(&[], &[2])))],
    };
    let receipts = append(&mut alice, &message).await;
    assert!(matches!(receipts[0].outcome, Outcome::Stored { .. }));
    let again = ClientMessage::Claim(claim(2, 2, 1));
    let _ = bob.send(&again).await;
    let ended = loop {
        match bob.receive().await {
            Ok(ServerMessage::Goodbye { .. }) | Err(_) => break true,
            Ok(ServerMessage::Claimed { .. } | ServerMessage::Entries { .. }) => break false,
            Ok(_) => {},
        }
    };
    assert!(ended);
    // Also after the server reads it all from its disk again.
    let mut alice = world.connect_at(&forge, ALICE, 0).await;
    assert_eq!(turn(&mut alice, 0).await.holder, None);
}
