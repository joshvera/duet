//! What a server allows, and what it refuses to say.

use duet_protocol::thread::wire::{ProblemCode, SERVER_HEADER, VERSIONS_HEADER, Versions};

use super::*;
use crate::thread::remote::RemoteError;

const ALICE: MemberId = MemberId(1);
const BOB: MemberId = MemberId(2);

fn small() -> Limits {
    Limits {
        requests_per_minute: 100_000,
        ..Limits::default()
    }
}

fn notes_by(forge: &Forge, member: MemberId, count: usize) -> ClientMessage {
    ClientMessage::Append {
        entries: (0..count).map(|_| Blob(forge.note(member))).collect(),
    }
}

/// How many were stored, and why the first other one was not.
fn outcome(receipts: &[Receipt]) -> (usize, Option<ProblemCode>) {
    let stored = |receipt: &&Receipt| matches!(receipt.outcome, Outcome::Stored { .. });
    let refused = receipts.iter().find_map(|receipt| match &receipt.outcome {
        Outcome::Refused { problem } => Some(problem.code),
        _ => None,
    });
    (receipts.iter().filter(stored).count(), refused)
}

fn pair() -> Forge {
    let mut forge = Forge::new(START + 30 * DAY);
    let bob = forge.invite();
    forge.join(bob);
    forge
}

fn code<T>(answer: Result<T, RemoteError>) -> Option<ProblemCode> {
    answer.err().and_then(|error| error.code())
}

#[tokio::test]
async fn a_full_thread_can_still_be_secured() {
    let world = World::with(Limits {
        // Three for the log below and two notes, and twice what is kept back.
        thread_entries: 9,
        reserve_entries: 2,
        ..small()
    })
    .await;
    let mut forge = pair();
    let mut sockets = world.upload(&forge).await;
    let mut entries = vec![Blob(forge.note(BOB)), Blob(forge.note(BOB))];
    let first = entries.clone();
    entries.push(Blob(forge.note(BOB)));
    let message = ClientMessage::Append { entries };
    let receipts = append(&mut sockets[1], &message).await;
    assert_eq!(outcome(&receipts), (2, Some(ProblemCode::Full)));
    for entry in &first {
        forge.push(&entry.0);
    }
    // Bob uses up what is kept for redactions, and the owner has its own.
    for seq in [4, 5] {
        let redaction = forge.plain(BOB, forge.redaction(seq));
        let message = ClientMessage::Append {
            entries: vec![Blob(redaction)],
        };
        let receipts = append(&mut sockets[1], &message).await;
        assert_eq!(outcome(&receipts), (1, None));
    }
    let message = ClientMessage::Append {
        entries: vec![Blob(forge.plain(ALICE, forge.removal(&[], &[2])))],
    };
    let receipts = append(&mut sockets[0], &message).await;
    assert_eq!(outcome(&receipts), (1, None));
}

#[tokio::test]
async fn a_member_has_a_share_and_a_rate() {
    let world = World::with(Limits {
        member_bytes: 2_000,
        ..small()
    })
    .await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let receipts = append(&mut sockets[1], &notes_by(&forge, BOB, 10)).await;
    let (stored, why) = outcome(&receipts);
    assert!((1..10).contains(&stored));
    assert_eq!(why, Some(ProblemCode::Full));
    let receipts = append(&mut sockets[0], &notes_by(&forge, ALICE, 2)).await;
    assert_eq!(outcome(&receipts).0, 2, "Alice has her own");

    let world = World::with(Limits {
        appends_per_minute: 1,
        append_burst: 3,
        ..small()
    })
    .await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let receipts = append(&mut sockets[1], &notes_by(&forge, BOB, 5)).await;
    assert_eq!(outcome(&receipts), (3, Some(ProblemCode::TooFast)));
    let Outcome::Refused { problem } = &receipts[4].outcome else {
        panic!("{receipts:?}");
    };
    assert!(problem.retry_after.is_some());
}

#[tokio::test]
async fn a_batch_over_its_limit_ends_the_connection() {
    let world = World::new().await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let bob = &mut sockets[1];
    bob.send(&notes_by(&forge, BOB, 101)).await.unwrap();
    let ended = loop {
        match bob.receive().await {
            Ok(ServerMessage::Goodbye { problem }) => break problem.code,
            Ok(ServerMessage::Receipts { .. }) | Err(_) => panic!("no last word"),
            Ok(_) => {},
        }
    };
    assert_eq!(ended, ProblemCode::BadRequest);
}

#[tokio::test]
async fn members_connections_threads_and_tokens_are_limited() {
    let world = World::with(Limits {
        members: 2,
        connections_per_member: 2,
        token_threads: 1,
        ..small()
    })
    .await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let secret = Secret::random().unwrap();
    let message = ClientMessage::Invite {
        entry: Blob(forge.member_added(MemberId(3), &secret)),
        record: Blob(world.record(&forge, MemberId(3)).encode()),
    };
    let receipts = append(&mut sockets[0], &message).await;
    assert_eq!(outcome(&receipts), (0, Some(ProblemCode::Full)));

    let remote = world.remote();
    let thread = forge.thread();
    let start = forge.state.log_hash(0).unwrap();
    let signing = forge.signing(BOB);
    let token = remote.access(thread, BOB, signing).await.unwrap();
    let second = remote.connect(thread, &token, 0, start).await.unwrap();
    let third = remote.connect(thread, &token, 0, start).await;
    assert_eq!(code(third), Some(ProblemCode::Full));
    second.close().await;
    let mut tries = 0;
    while remote.connect(thread, &token, 0, start).await.is_err() {
        tries += 1;
        assert!(tries < 50, "a closed connection frees its place");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let created = |forge: &Forge| Blob(forge.log[0].clone());
    let other = Forge::new(START + DAY);
    let answer = remote.create(&world.token, created(&other)).await;
    assert_eq!(code(answer), Some(ProblemCode::Full));
    let again = remote.create(&world.token, created(&forge)).await.unwrap();
    assert_eq!(again.outcome, Outcome::Duplicate { seq: 1 });
    let nobody: SecretString = "0".repeat(64).into();
    let answer = remote.create(&nobody, created(&other)).await;
    assert_eq!(code(answer), Some(ProblemCode::Unauthorized));
    let name = "bob".parse().unwrap();
    let file = duet_relay::thread::new_creation_token(&world.dir.0.join("server"), &name);
    let token = std::fs::read_to_string(file.unwrap()).unwrap();
    let token: SecretString = token.trim().to_owned().into();
    assert!(
        remote.create(&token, created(&other)).await.is_ok(),
        "his own quota"
    );
}

#[tokio::test]
async fn a_token_and_a_server_have_only_so_much_room() {
    // Enough for the log and one or two notes, not for ten.
    let created = |forge: &Forge| Blob(forge.log[0].clone());
    let log: usize = pair().log.iter().map(Vec::len).sum();
    let room = log as u64 + 600;
    let of_token = Limits {
        token_bytes: room,
        ..small()
    };
    let of_server = Limits {
        server_bytes: room,
        server_reserve_bytes: 0,
        ..small()
    };
    for limits in [of_token, of_server] {
        let world = World::with(limits).await;
        let forge = pair();
        let mut sockets = world.upload(&forge).await;
        let receipts = append(&mut sockets[1], &notes_by(&forge, BOB, 10)).await;
        let (stored, why) = outcome(&receipts);
        assert!((1..10).contains(&stored), "{stored}");
        assert_eq!(why, Some(ProblemCode::Full));
        let other = created(&Forge::new(START + DAY));
        let answer = world.remote().create(&world.token, other).await;
        assert_eq!(code(answer), Some(ProblemCode::Full));
    }
    let world = World::with(Limits {
        threads: 1,
        ..small()
    })
    .await;
    let remote = world.remote();
    let first = created(&Forge::new(START + DAY));
    assert!(remote.create(&world.token, first).await.is_ok());
    let second = created(&Forge::new(START + DAY));
    let answer = remote.create(&world.token, second).await;
    assert_eq!(code(answer), Some(ProblemCode::Full));
}

#[tokio::test]
async fn too_many_requests_from_one_address_have_to_wait() {
    let world = World::with(Limits {
        requests_per_minute: 5,
        ..Limits::default()
    })
    .await;
    let remote = world.remote();
    let thread = ThreadId([1; 16]);
    let key = Secret::new(&[1; 32]);
    let mut last = None;
    for _ in 0..10 {
        last = code(remote.access(thread, BOB, &key).await);
    }
    assert_eq!(last, Some(ProblemCode::TooFast));
}

#[tokio::test]
async fn a_challenge_works_once_for_its_member_and_not_after_a_minute() {
    use duet_protocol::thread::{
        challenge,
        wire::{AccessReply, AccessRequest, ChallengeReply},
    };
    let world = World::new().await;
    let forge = pair();
    let _sockets = world.upload(&forge).await;
    let http = reqwest::Client::new();
    let thread = forge.thread();
    let post = async |path: &str, body: serde_json::Value| {
        let url = format!("{}/threads/{thread}/{path}", world.name.http_base());
        let request = http
            .post(url)
            .header(VERSIONS_HEADER, Versions::OURS.to_string())
            .header(SERVER_HEADER, world.name.to_string());
        request.json(&body).send().await.unwrap()
    };
    let nonce = async || {
        let asked = post("challenge", serde_json::json!({"member": BOB})).await;
        asked.json::<ChallengeReply>().await.unwrap().nonce
    };
    let answer = |member, server: &ServerName, nonce: duet_protocol::thread::Hash| {
        let signed = challenge(thread, member, server, &nonce.0);
        let signature = crate::thread::crypto::sign(forge.signing(BOB), &signed).unwrap();
        let request = AccessRequest {
            member,
            server: server.clone(),
            nonce,
            signature: Blob(signature.to_vec()),
        };
        serde_json::to_value(request).unwrap()
    };
    let first = nonce().await;
    let good = answer(BOB, &world.name, first);
    let reply = post("access", good.clone()).await;
    assert!(reply.json::<AccessReply>().await.is_ok());
    assert_eq!(post("access", good).await.status(), 401, "used up");
    let other: ServerName = "threads.example".parse().unwrap();
    let elsewhere = answer(BOB, &other, nonce().await);
    assert_eq!(post("access", elsewhere).await.status(), 421);
    let alice = answer(ALICE, &world.name, nonce().await);
    assert_eq!(post("access", alice).await.status(), 401);
    let old = answer(BOB, &world.name, nonce().await);
    world.wait(60);
    assert_eq!(post("access", old).await.status(), 401);
}

#[tokio::test]
async fn requests_without_a_version_or_from_a_web_page_are_refused() {
    let world = World::new().await;
    let http = reqwest::Client::new();
    let url = format!(
        "{}/threads/{}/connect",
        world.name.http_base(),
        "ab".repeat(16)
    );
    let request = || http.get(&url).header(SERVER_HEADER, world.name.to_string());
    let status = request().send().await.unwrap().status();
    assert_eq!(status, 426, "no version");
    let newer = request().header(VERSIONS_HEADER, "2-3");
    let answer = newer.send().await.unwrap();
    assert_eq!(answer.status(), 426);
    assert!(answer.headers().contains_key(VERSIONS_HEADER));
    let page = request()
        .header(VERSIONS_HEADER, Versions::OURS.to_string())
        .header("origin", "https://example.com");
    assert_eq!(page.send().await.unwrap().status(), 400);
}

#[tokio::test]
async fn a_removed_member_gets_nothing_more() {
    let world = World::new().await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let remote = world.remote();
    let (thread, start) = (forge.thread(), forge.state.log_hash(0).unwrap());
    let signing = forge.signing(BOB);
    let token = remote.access(thread, BOB, signing).await.unwrap();
    let message = ClientMessage::Append {
        entries: vec![Blob(forge.plain(ALICE, forge.removal(&[], &[2])))],
    };
    append(&mut sockets[0], &message).await;
    let refused = remote.connect(thread, &token, 0, start).await;
    assert_eq!(
        code(refused),
        Some(ProblemCode::Unauthorized),
        "an old token"
    );
    let refused = remote.access(thread, BOB, signing).await;
    assert_eq!(code(refused), Some(ProblemCode::Unauthorized));
}

#[tokio::test]
async fn only_the_owner_deletes_the_servers_copy() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let (remote, clock) = (world.remote(), world.clock());
    let mut session = Session::open(&mut bob, &remote, &clock).await.unwrap();
    assert!(session.delete_thread().await.is_err());
    drop(session);
    let mut session = Session::open(&mut alice, &remote, &clock).await.unwrap();
    session.delete_thread().await.unwrap();
    drop(session);
    assert!(world.sync(&mut bob).await.is_err());
    assert_eq!(bob.meta().unwrap().halted, None);
}

#[tokio::test]
async fn an_idle_thread_is_deleted_after_a_week() {
    let world = World::new().await;
    let (mut alice, _bob) = world.pair().await;
    world.wait(7 * DAY);
    world.sync(&mut alice).await.unwrap();
    world.wait(1);
    let mut tries = 0;
    while world.sync(&mut alice).await.is_ok() {
        tries += 1;
        assert!(tries < 50);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[test]
fn a_machine_keeps_a_gibibyte_of_threads_at_most() {
    let dir = Dir::new();
    let home = Home::at(dir.0.join("home"));
    let thread = ThreadId([1; 16]);
    std::fs::create_dir_all(home.dir(thread)).unwrap();
    std::fs::write(home.dir(thread).join("thread.db"), vec![0; 1_000]).unwrap();
    assert_eq!(home.room_in(2_000).unwrap(), None);
    assert!(home.room_in(1_200).unwrap().is_some(), "warned at 80%");
    assert!(home.room_in(1_000).is_err());
}

#[tokio::test]
async fn an_access_token_lasts_a_day_and_a_member_has_sixteen() {
    let world = World::new().await;
    let forge = pair();
    let _sockets = world.upload(&forge).await;
    let remote = world.remote();
    let (thread, start) = (forge.thread(), forge.state.log_hash(0).unwrap());
    let token = async || {
        let signing = forge.signing(BOB);
        remote.access(thread, BOB, signing).await.unwrap()
    };
    let works = async |token: &SecretString| {
        let connected = remote.connect(thread, token, 0, start).await;
        let works = connected.is_ok();
        if let Ok(socket) = connected {
            socket.close().await;
        } else {
            assert_eq!(code(connected), Some(ProblemCode::Unauthorized));
        }
        works
    };
    let first = token().await;
    world.wait(DAY - 1);
    assert!(works(&first).await);
    world.wait(1);
    assert!(!works(&first).await, "a day is over");

    let oldest = token().await;
    let second = token().await;
    for _ in 0..14 {
        token().await;
    }
    assert!(works(&oldest).await);
    token().await;
    assert!(!works(&oldest).await, "the seventeenth ends the first");
    assert!(works(&second).await);
}

#[tokio::test]
async fn nobody_hands_in_an_entry_of_someone_else() {
    let world = World::new().await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let alices = notes_by(&forge, MemberId(1), 1);
    let receipts = append(&mut sockets[1], &alices).await;
    let refused = (0, Some(ProblemCode::Unauthorized));
    assert_eq!(outcome(&receipts), refused);
    let receipts = append(&mut sockets[0], &alices).await;
    assert_eq!(outcome(&receipts), (1, None), "it was a good one");
}

/// A real failure of the database, in the middle of a thread's life.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_leaves_nothing_behind_in_memory() {
    let world = World::new().await;
    let forge = pair();
    let mut sockets = world.upload(&forge).await;
    let mut bobs = sockets.pop().unwrap();
    let mut alices = sockets.pop().unwrap();
    let file = std::fs::read_dir(world.dir.0.join("server"))
        .unwrap()
        .map(|file| file.unwrap().path())
        .find(|path| path.extension().is_some_and(|end| end == "db"))
        .unwrap();
    let other = rusqlite::Connection::open(&file).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let lost = forge.note(MemberId(1));
    let lost = ClientMessage::Append {
        entries: vec![Blob(lost)],
    };
    alices.send(&lost).await.unwrap();
    let said = loop {
        match alices.receive().await.unwrap() {
            ServerMessage::Goodbye { problem } => break problem.code,
            ServerMessage::Receipts { receipts, .. } => panic!("{receipts:?}"),
            _ => {},
        }
    };
    assert_eq!(said, ProblemCode::Server);
    other.execute_batch("ROLLBACK").unwrap();
    // Bob's connection lives on, and his entry takes the lost one's place.
    let here = forge.log.len() as u64;
    let receipts = append(&mut bobs, &notes_by(&forge, MemberId(2), 1)).await;
    let stored = |seq| Outcome::Stored { seq };
    assert_eq!(receipts[0].outcome, stored(here + 1));
    let mut alices = world.connect_at(&forge, MemberId(1), here).await;
    let receipts = append(&mut alices, &lost).await;
    assert_eq!(receipts[0].outcome, stored(here + 2));
    let heard = async {
        loop {
            if let ServerMessage::Entries { entries } = bobs.receive().await.unwrap()
                && entries.iter().any(|entry| entry.seq == here + 2)
            {
                return;
            }
        }
    };
    let patience = std::time::Duration::from_secs(10);
    tokio::time::timeout(patience, heard).await.unwrap();
}

#[tokio::test]
async fn messages_about_the_turn_have_to_wait_past_their_limit() {
    let world = World::with(Limits {
        requests_per_minute: 100_000,
        turns_per_minute: 60,
        turn_burst: 3,
        ..Limits::default()
    })
    .await;
    let mut sockets = world.upload(&pair()).await;
    let begun = std::time::Instant::now();
    for _ in 0..5 {
        let stop = ClientMessage::Stop { turn: 999 };
        sockets[1].send(&stop).await.unwrap();
    }
    let mut answered = 0;
    while answered < 5 {
        if let ServerMessage::Stopped { .. } = sockets[1].receive().await.unwrap() {
            answered += 1;
        }
    }
    // Three at once, and one more each second. None is lost.
    assert!(begun.elapsed() > std::time::Duration::from_secs(1));
}

#[tokio::test]
async fn a_full_member_can_redact_and_send_the_waiting_note() {
    let world = World::with(Limits {
        member_bytes: 3_000,
        ..small()
    })
    .await;
    let (mut alice, mut bob) = world.pair().await;
    note(&mut bob, &"a".repeat(1_800), START).unwrap();
    world.sync(&mut bob).await.unwrap();
    let seq = bob.state().seq();
    let waiting = "b".repeat(1_500);
    note(&mut bob, &waiting, START).unwrap();
    for _ in 0..4 {
        world.sync(&mut bob).await.unwrap();
        assert_eq!(bob.unsent().unwrap(), 1);
    }
    let mut session = Session::open(&mut bob, &world.remote(), &world.clock())
        .await
        .unwrap();
    session.redact(seq, START).await.unwrap();
    session.close().await;
    note(&mut bob, "after", START).unwrap();
    world.sync(&mut bob).await.unwrap();
    world.sync(&mut alice).await.unwrap();
    assert_eq!(notes(&alice), [waiting, "after".into()]);
    assert_eq!(bob.unsent().unwrap(), 0);
}

#[tokio::test]
async fn close_leaves_an_over_quota_note_here_even_after_interruption() {
    let world = World::with(Limits {
        member_bytes: 3_000,
        ..small()
    })
    .await;
    for interrupted in [false, true] {
        let mut alice = world.create().await;
        note(&mut alice, &"x".repeat(4_000), START).unwrap();
        world.sync(&mut alice).await.unwrap();
        let pending = alice.pending_text().unwrap();
        assert_eq!(pending.len(), 1);
        if interrupted {
            alice.close_confirmed(START, &pending).unwrap();
        }
        let mut session = Session::open(&mut alice, &world.remote(), &world.clock())
            .await
            .unwrap();
        session.close_thread(START, &pending).await.unwrap();
        session.close().await;
        assert!(alice.state().is_closed());
        assert!(notes(&alice).is_empty());
    }
}

#[tokio::test]
async fn closing_does_not_send_ready_notes_during_catch_up() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    note(&mut alice, "ready to send", START).unwrap();
    assert_eq!(alice.seal(&|| START).unwrap(), 1);
    note(&mut alice, "still unsealed", START).unwrap();
    let agreed = alice.pending_text().unwrap();
    // Force a catch-up step before the close can be queued.
    note(&mut bob, "already logged", START).unwrap();
    world.sync(&mut bob).await.unwrap();
    let mut session = Session::open(&mut alice, &world.remote(), &world.clock())
        .await
        .unwrap();
    session.close_thread(START, &agreed).await.unwrap();
    session.close().await;
    world.sync(&mut bob).await.unwrap();
    assert!(bob.state().is_closed());
    assert_eq!(notes(&bob), ["already logged"]);
    assert_eq!(alice.pending_text().unwrap(), agreed);
}
