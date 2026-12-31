//! What is erased is gone from the raw files, on the server and on every
//! machine: SQLite leaves deleted content in free pages and in its log.

use duet_protocol::thread::{entry::Envelope, wire::Outcome};

use super::*;
use crate::thread::replica::BodyState;

/// The files under `dir` that contain `bytes`.
fn holding(dir: &std::path::Path, bytes: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(holding(&path, bytes));
        } else if std::fs::read(&path)
            .unwrap()
            .windows(bytes.len())
            .any(|window| window == bytes)
        {
            found.push(path);
        }
    }
    found
}

/// The server erases some things only after it has answered.
async fn until_gone(dir: &std::path::Path, bytes: &[u8]) {
    for _ in 0..100 {
        if holding(dir, bytes).is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("still in {:?}", holding(dir, bytes));
}

/// The sealed body at `seq`, as the server gives it out.
async fn sealed(world: &World, replica: &Replica, seq: u64) -> Vec<u8> {
    let remote = world.remote();
    let me = replica.meta().unwrap().me;
    let signing = replica.my_keys().unwrap().signing;
    let thread = replica.thread();
    let access = remote.access(thread, me, &signing).await.unwrap();
    let start = State::new(thread).head();
    let mut socket = remote.connect(thread, &access, 0, start).await.unwrap();
    loop {
        if let ServerMessage::Entries { entries } = socket.receive().await.unwrap()
            && let Some(entry) = entries.iter().find(|entry| entry.seq == seq)
        {
            return Envelope::parse(&entry.entry.0).unwrap().sealed().to_vec();
        }
    }
}

#[tokio::test]
async fn a_redacted_body_is_gone_from_every_raw_file() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let text = "the-text-that-has-to-go";
    note(&mut bob, text, world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    world.sync(&mut alice).await.unwrap();
    let seq = bob.state().seq();
    let body = sealed(&world, &bob, seq).await;
    assert_eq!(
        body.len(),
        text.len() + 40 + r#"{"kind":"note","text":""}"#.len()
    );
    let all = world.dir.0.clone();
    assert!(
        !holding(&all, text.as_bytes()).is_empty(),
        "the search works"
    );
    assert!(!holding(&all.join("server"), &body).is_empty());
    assert!(holding(&all.join("server"), text.as_bytes()).is_empty());

    let remote = world.remote();
    let clock = world.clock();
    // Bob redacts his own, and Alice's machine erases it when it syncs.
    let mut session = Session::open(&mut bob, &remote, &clock).await.unwrap();
    session.redact(seq, world.time()).await.unwrap();
    session.close().await;
    world.sync(&mut alice).await.unwrap();
    let (nonce, rest) = body.split_at(24);
    for gone in [text.as_bytes(), &body, nonce, &rest[..24]] {
        assert_eq!(holding(&all, gone), Vec::<PathBuf>::new());
    }
    for replica in [&alice, &bob] {
        let shown = replica.entries(seq - 1, 1).unwrap();
        assert_eq!((shown[0].body, &shown[0].text), (BodyState::Erased, &None));
    }
    assert!(sealed(&world, &alice, seq).await.is_empty());
    assert_eq!(alice.state().head(), bob.state().head(), "the log goes on");
}

#[tokio::test]
async fn an_entry_sent_again_after_its_redaction_leaves_no_body_behind() {
    let world = World::new().await;
    let forge = Forge::new(START + 30 * DAY);
    let mut sockets = world.upload(&forge).await;
    let noted = forge.note(MemberId::OWNER);
    let mut forge = forge;
    let send = |bytes: &[u8]| ClientMessage::Append {
        entries: vec![Blob(bytes.to_vec())],
    };
    append(&mut sockets[0], &send(&noted)).await;
    forge.push(&noted);
    let redaction = forge.plain(MemberId::OWNER, forge.redaction(2));
    append(&mut sockets[0], &send(&redaction)).await;
    let body = Envelope::parse(&noted).unwrap().sealed().to_vec();
    let server = world.dir.0.join("server");
    assert!(holding(&server, &body).is_empty());
    for again in [noted.clone(), entries::other_s(&noted)] {
        let receipts = append(&mut sockets[0], &send(&again)).await;
        assert_eq!(receipts[0].outcome, Outcome::Duplicate { seq: 2 });
        assert!(holding(&server, &body).is_empty());
    }
}

#[tokio::test]
async fn a_used_invite_leaves_no_record_and_no_secret_behind() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let server = world.dir.0.join("server");
    // The record is found by the hash of its token.
    let invite = Invite::new(link.thread, link.secret.clone());
    let token = invite.admission_token().unwrap();
    let hash = duet_protocol::thread::invite_token_hash(token.expose()).0;
    assert!(!holding(&server, &hash).is_empty(), "the search works");
    let _bob = world.join("bob", &link).await.unwrap();
    until_gone(&server, &hash).await;
    let secret = link.secret.expose();
    assert_eq!(holding(&world.dir.0, secret), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_cancelled_or_expired_invite_leaves_no_record_behind() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let server = world.dir.0.join("server");
    let hash = |link: &Link| {
        let invite = Invite::new(link.thread, link.secret.clone());
        let token = invite.admission_token().unwrap();
        duet_protocol::thread::invite_token_hash(token.expose()).0
    };
    let link = world.invite(&mut alice, "Bob").await;
    alice.remove(MemberId(2), world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    assert_eq!(holding(&server, &hash(&link)), Vec::<PathBuf>::new());
    assert!(world.join("bob", &link).await.is_err());

    let link = world.invite(&mut alice, "Bob").await;
    assert!(!holding(&server, &hash(&link)).is_empty());
    world.wait(DAY);
    until_gone(&server, &hash(&link)).await;
}

#[tokio::test]
async fn a_reader_in_the_way_only_delays_the_erasure() {
    let world = World::new().await;
    let (mut alice, _bob) = world.pair().await;
    let text = "the-text-that-has-to-go";
    note(&mut alice, text, world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let seq = alice.state().seq();
    let file = alice.dir().join("thread.db");
    let reader = rusqlite::Connection::open(&file).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let count = "SELECT count(*) FROM entries";
    let _: i64 = reader.query_row(count, [], |row| row.get(0)).unwrap();
    let remote = world.remote();
    let mut session = Session::open(&mut alice, &remote, &world.clock())
        .await
        .unwrap();
    session.redact(seq, world.time()).await.unwrap();
    session.close().await;
    let dir = alice.dir();
    assert!(
        !holding(&dir, text.as_bytes()).is_empty(),
        "it is in the way"
    );
    drop(reader);
    let thread = alice.thread();
    drop(alice);
    // Whoever opens the copy next finishes the job.
    let alice = Replica::open(&dir, thread).unwrap();
    assert_eq!(holding(&dir, text.as_bytes()), Vec::<PathBuf>::new());
    drop(alice);
}

#[tokio::test]
async fn copies_are_private_to_their_person() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new().await;
    let (alice, _bob) = world.pair().await;
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for dir in [alice.dir(), world.dir.0.join("server")] {
        assert_eq!(mode(&dir), 0o700);
        for file in std::fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            assert_eq!(mode(&path), 0o600, "{}", path.display());
        }
    }
}

#[test]
fn an_older_checkpoint_cannot_clear_a_newer_erasure() {
    use duet_relay::thread::sqlite::truncate_log;

    let dir = Dir::new();
    let (mut paper, mut alice) = paper::Paper::with_alice(&dir.0.join("alice"));
    let mut bob = paper.with_bob(&mut alice, &dir.0.join("bob"));
    bob.skip_busy_wait().unwrap();
    let path = bob.dir();
    let thread = bob.thread();
    let other = Replica::open(&path, thread).unwrap();
    let reader = rusqlite::Connection::open(path.join("thread.db")).unwrap();
    let mut erase = |text: &str| {
        note(&mut alice, text, START).unwrap();
        paper.sync(&mut alice);
        paper.show(&mut bob);
        reader
            .execute_batch("BEGIN; SELECT * FROM entries")
            .unwrap();
        alice.redact(alice.state().seq(), START).unwrap();
        paper.sync(&mut alice);
        paper.show(&mut bob);
        assert!(notes(&bob).is_empty());
        reader.execute_batch("COMMIT").unwrap();
        assert!(!holding(&path, text.as_bytes()).is_empty());
    };

    erase("first text waiting for cleanup");
    let second = "second text waiting for cleanup";
    other
        .clean_with(|conn| {
            assert!(truncate_log(conn)?);
            // Before this process records success, another can finish the
            // first cleanup and commit a second deletion behind a reader.
            erase(second);
            Ok(true)
        })
        .unwrap();
    assert!(!holding(&path, second.as_bytes()).is_empty());
    let _reopened = Replica::open(&path, thread).unwrap();
    assert!(
        holding(&path, second.as_bytes()).is_empty(),
        "newer erasure was forgotten"
    );
}

#[test]
fn an_old_writer_cannot_reuse_a_cleanup_generation() {
    let dir = Dir::new();
    let (_, alice) = paper::Paper::with_alice(&dir.0.join("alice"));
    let old = rusqlite::Connection::open(alice.dir().join("thread.db")).unwrap();
    old.execute("UPDATE thread SET unclean = 1", []).unwrap();
    alice
        .clean_with(|conn| {
            assert!(duet_relay::thread::sqlite::truncate_log(conn)?);
            old.execute("UPDATE thread SET unclean = 0", [])?;
            old.execute("UPDATE thread SET unclean = 1", [])?;
            Ok(true)
        })
        .unwrap();
    let due = || {
        old.query_row("SELECT unclean > 0 FROM thread", [], |row| {
            row.get::<_, bool>(0)
        })
        .unwrap()
    };
    assert!(due(), "old writer lost its newer erasure");
    old.execute("UPDATE thread SET unclean = 0", []).unwrap();
    assert!(due(), "a stale legacy checkpoint cleared the marker");
    let _again = Replica::open(&alice.dir(), alice.thread()).unwrap();
    assert!(!due());
}
