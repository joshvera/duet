//! What the owner can still do while the server does not get on with it.

use std::{sync::atomic::AtomicUsize, time::Duration};

use axum::{
    Json, Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::HeaderValue,
    middleware::map_response,
    response::Response,
    routing::{get, post},
};
use duet_protocol::thread::{
    Hash,
    turn::Turn,
    wire::{AccessReply, BASE_PATH, ChallengeReply, VERSIONS_HEADER, Versions},
};

use super::{paper::Paper, *};
use crate::thread::show;

const BOB: MemberId = MemberId(2);

/// Say that there is one more entry, never send it, and go on talking.
async fn talk(mut socket: WebSocket, said: Arc<AtomicUsize>) {
    let Some(Ok(Message::Text(hello))) = socket.recv().await else {
        panic!("no hello");
    };
    let ClientMessage::Hello { seq, log } = serde_json::from_str(&hello).unwrap() else {
        panic!("{hello}");
    };
    let mut message = ServerMessage::Welcome {
        seq: seq + 1,
        log,
        record: None,
        used: 0,
    };
    loop {
        let text = serde_json::to_string(&message).unwrap();
        if socket.send(Message::text(text)).await.is_err() {
            return;
        }
        said.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(20)).await;
        message = ServerMessage::Turn {
            turn: Turn::default(),
        };
    }
}

/// A server that lets everyone in and only talks. How often it did, too.
async fn talker() -> (Remote, Arc<AtomicUsize>) {
    let said = Arc::new(AtomicUsize::new(0));
    let count = said.clone();
    let connect = move |upgrade: WebSocketUpgrade| {
        let count = count.clone();
        async move { upgrade.on_upgrade(|socket| talk(socket, count)) }
    };
    let challenge = || async {
        Json(ChallengeReply {
            nonce: Hash([7; 32]),
        })
    };
    let access = || async {
        Json(AccessReply {
            token: "token".into(),
            expires_in: 60,
        })
    };
    let version = |mut response: Response| async {
        let ours = HeaderValue::from_str(&Versions::OURS.to_string()).unwrap();
        response.headers_mut().insert(VERSIONS_HEADER, ours);
        response
    };
    let thread = Router::new()
        .route("/{thread}/challenge", post(challenge))
        .route("/{thread}/access", post(access))
        .route("/{thread}/connect", get(connect));
    let app = Router::new()
        .nest(BASE_PATH, thread)
        .layer(map_response(version));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let name = listener.local_addr().unwrap().to_string();
    tokio::spawn(axum::serve(listener, app).into_future());
    (Remote::new(name.parse().unwrap()), said)
}

/// `duet thread remove` syncs before it asks. A server must not be able to
/// put the question off for ever: until the removal is queued, this machine
/// goes on sharing.
#[tokio::test]
async fn a_server_that_keeps_talking_does_not_keep_a_removal_from_being_queued() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    paper.with_bob(&mut alice, &dir.0.join("bob"));
    let (remote, said) = talker().await;
    let clock = clock(&Arc::new(AtomicU64::new(START)));
    let limit = Duration::from_secs(1);
    let syncing = flows::bring_up_to_date_within(limit, &mut alice, &remote, &clock);
    let Ok(synced) = tokio::time::timeout(limit * 8, syncing).await else {
        panic!("the server still keeps it from the question");
    };
    let why = format!("{:#}", synced.unwrap_err());
    assert!(why.contains("did not finish within 1 s"), "{why}");
    assert!(said.load(Ordering::Relaxed) > 5, "it did talk");

    note(&mut alice, "after", START).unwrap();
    alice.remove(BOB, START).unwrap();
    assert!(alice.held().unwrap().is_some());
    assert_eq!(alice.seal(&|| START).unwrap(), 0, "it holds back");
    paper.sync(&mut alice);
    assert!(!paper.has(BOB));
    assert_eq!(notes(&alice), ["after"]);
}

/// Everything of this machine's that changes the thread is given up at once,
/// so all of it is named.
#[test]
fn giving_up_names_everything_that_it_drops() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    paper.with_bob(&mut alice, &dir.0.join("bob"));
    let (carol, _, _) = alice.invite_member("Carol", START).unwrap();
    paper.sync(&mut alice);
    assert!(alice.unlogged().unwrap().is_none(), "nothing waits");

    // All of this while she is offline.
    let (dora, _, _) = alice.invite_member("Dora", START).unwrap();
    alice.close(START).unwrap();
    alice.remove(carol, START).unwrap();
    let asked = alice.unlogged().unwrap().unwrap();
    alice.remove(BOB, START).unwrap();
    let error = alice.give_up(&asked).unwrap_err().to_string();
    assert!(error.contains("nothing was given up"), "{error}");
    assert!(alice.held().unwrap().is_some());

    let waiting = alice.unlogged().unwrap().unwrap();
    assert_eq!(
        show::unlogged(&alice.names().unwrap(), &waiting),
        "  - removing m2 (Bob)
  - cancelling the invite for m3 (Carol)
  - the new invite for m4 (Dora), which you would have to make again
  - closing the thread, which then stays open"
    );
    alice.give_up(&waiting).unwrap();
    assert!(alice.outgoing(START).unwrap().is_empty());
    assert_eq!(alice.unsent().unwrap(), 0);
    paper.sync(&mut alice);
    assert!(paper.has(BOB) && !paper.state.is_closed());
    let invited: Vec<MemberId> = paper.state.invited().collect();
    assert_eq!(invited, [carol]);
    assert_ne!(dora, carol);
}

/// A key change after a join is not lost: the next sync makes it again.
#[test]
fn a_key_change_that_is_given_up_is_made_again() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (_, link, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &link);
    paper.collect(&mut bob);
    paper.show(&mut alice);
    alice.owner_duties(START).unwrap();
    let waiting = give_up(&mut alice);
    let only_the_key = Unlogged {
        key: true,
        ..Unlogged::default()
    };
    assert_eq!(waiting, only_the_key);
    paper.sync(&mut alice);
    assert_eq!(paper.state.current_key().unwrap().number, 2);
}
