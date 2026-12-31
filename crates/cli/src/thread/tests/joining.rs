//! What an admission token is good for, and a joiner that is cut off at any
//! step.

use duet_protocol::thread::{
    entry::Envelope,
    wire::{Outcome, ProblemCode},
};

use super::{paper::Paper, *};
use crate::thread::{crypto::MemberKeys, replica::Outgoing};

fn admission(link: &Link) -> SecretString {
    let invite = Invite::new(link.thread, link.secret.clone());
    hex::encode(invite.admission_token().unwrap().expose()).into()
}

/// Bob's machine up to the moment before it sends anything.
async fn prepared(world: &World, link: &Link) -> (Replica, Outgoing) {
    let (remote, token) = (world.remote(), admission(link));
    let log = remote.join_log(link.thread, &token).await.unwrap();
    let dir = world.home("bob").dir(link.thread);
    let mut bob = Replica::join(&dir, link, &log, world.time()).unwrap();
    let entry = bob.outgoing(world.time()).unwrap().remove(0);
    (bob, entry)
}

#[tokio::test]
async fn an_admission_token_shows_no_body_no_record_and_no_later_entry() {
    let world = World::new().await;
    let mut alice = world.create().await;
    note(&mut alice, "hidden until joined", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let link = world.invite(&mut alice, "Bob").await;
    let remote = world.remote();
    let token = admission(&link);
    let log = remote.join_log(link.thread, &token).await.unwrap();
    assert_eq!(log.len(), 3);
    for entry in &log {
        let entry = Envelope::parse(&entry.0).unwrap();
        assert!(entry.sealed().is_empty());
        assert!(entry.lacks_body());
    }
    note(&mut alice, "later", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let again = remote.join_log(link.thread, &token).await.unwrap();
    assert_eq!(again, log, "nothing that came after its first use");

    // It is neither an access token nor good for another entry.
    let state = alice.state();
    let refused = remote
        .connect(link.thread, &token, 0, state.log_hash(0).unwrap())
        .await;
    let Err(refused) = refused else {
        panic!("connected with an admission token");
    };
    assert_eq!(refused.code(), Some(ProblemCode::Unauthorized));
    let other = Blob(Envelope::parse(&log[1].0).unwrap().bytes());
    let receipt = remote.join(link.thread, &token, other).await.unwrap();
    assert!(matches!(receipt.outcome, Outcome::Refused { .. }));
}

#[tokio::test]
async fn the_record_goes_to_the_member_who_joined_and_to_nobody_else() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let (bob, entry) = prepared(&world, &link).await;
    let remote = world.remote();
    let thread = link.thread;
    let token = admission(&link);
    let receipt = remote.join(thread, &token, entry.entry).await.unwrap();
    assert!(matches!(receipt.outcome, Outcome::Stored { .. }));

    let record = async |member: u16, keys: MemberKeys| {
        let member = MemberId(member);
        let access = remote.access(thread, member, &keys.signing).await.unwrap();
        let start = State::new(thread).head();
        let mut socket = remote.connect(thread, &access, 0, start).await.unwrap();
        match socket.receive().await.unwrap() {
            ServerMessage::Welcome { record, .. } => record,
            other => panic!("{other:?}"),
        }
    };
    assert!(record(1, alice.my_keys().unwrap()).await.is_none());
    assert!(record(2, bob.my_keys().unwrap()).await.is_some());
    let stranger = MemberKeys::random().unwrap();
    let refused = remote.access(thread, MemberId(2), &stranger.signing).await;
    let code = refused.err().and_then(|error| error.code());
    assert_eq!(code, Some(ProblemCode::Unauthorized));
    // Once it is on Bob's disk, the server has none.
    let keys = bob.my_keys().unwrap();
    let mut bob = bob;
    world.sync(&mut bob).await.unwrap();
    assert!(record(2, keys).await.is_none());
    assert!(bob.invite().unwrap().is_none());
}

#[tokio::test]
async fn a_wrong_server_name_is_refused_with_the_invite_still_unused() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let port = world
        .name
        .to_string()
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    let wrong = Link {
        server: format!("localhost:{port}").parse().unwrap(),
        thread: link.thread,
        root: link.root,
        secret: link.secret.clone(),
    };
    let error = world.join("bob", &wrong).await.err().unwrap();
    assert!(format!("{error:#}").contains("--name"), "{error:#}");
    assert!(world.join("bob", &link).await.is_ok());
}

#[tokio::test]
async fn a_link_with_another_root_does_not_join() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let wrong = Link {
        root: duet_protocol::thread::Hash([7; 32]),
        server: link.server.clone(),
        thread: link.thread,
        secret: link.secret.clone(),
    };
    let error = world.join("bob", &wrong).await.err().unwrap();
    assert!(format!("{error:#}").contains("not the thread"), "{error:#}");
    assert!(!world.home("bob").dir(link.thread).exists());
}

#[tokio::test]
async fn a_joiner_carries_on_without_the_link_after_a_crash_at_any_step() {
    let world = World::new().await;
    let mut alice = world.create().await;
    note(&mut alice, "hello", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let remote = world.remote();
    for sent in [false, true] {
        let link = world.invite(&mut alice, "Bob").await;
        let (bob, entry) = prepared(&world, &link).await;
        if sent {
            // The server took it, and the receipt was lost.
            let token = admission(&link);
            let bytes = entry.entry.clone();
            remote.join(link.thread, &token, bytes).await.unwrap();
        }
        drop(bob);
        let mut bob = world.home("bob").replica(link.thread).unwrap();
        let same = bob.outgoing(world.time()).unwrap().remove(0);
        assert_eq!(same.entry, entry.entry, "never new keys");
        world.sync(&mut bob).await.unwrap();
        assert_eq!(notes(&bob), ["hello"]);
        assert!(bob.invite().unwrap().is_none());
        drop(bob);
        world.home("bob").delete(link.thread).unwrap();
        world.sync(&mut alice).await.unwrap();
    }
}

#[tokio::test]
async fn an_invite_that_someone_else_used_says_so() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let (mut bob, _) = prepared(&world, &link).await;
    world.join("mallory", &link).await.unwrap();
    let error = world.sync(&mut bob).await.unwrap_err();
    assert!(format!("{error:#}").contains("already used"), "{error:#}");
    let error = world.join("carol", &link).await.err().unwrap();
    assert!(format!("{error:#}").contains("already used"), "{error:#}");
}

#[tokio::test]
async fn an_invite_runs_out_after_a_day() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let early = world.invite(&mut alice, "Bob").await;
    let late = world.invite(&mut alice, "Carol").await;
    world.wait(DAY - 1);
    world.join("bob", &early).await.unwrap();
    world.wait(1);
    assert!(world.join("carol", &late).await.is_err());
}

#[tokio::test]
async fn a_member_with_an_older_key_reads_up_to_the_change_and_waits() {
    let world = World::new().await;
    let mut alice = world.create().await;
    note(&mut alice, "before", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let bobs = world.invite(&mut alice, "Bob").await;
    let carols = world.invite(&mut alice, "Carol").await;
    let _bob = world.join("bob", &bobs).await.unwrap();
    // The key changes for Bob, and Carol's invite still has the old one.
    world.sync(&mut alice).await.unwrap();
    note(&mut alice, "after", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let mut carol = world.join("carol", &carols).await.unwrap();
    assert_eq!(notes(&carol), ["before"]);
    note(&mut carol, "from carol", world.time()).unwrap();
    world.sync(&mut carol).await.unwrap();
    assert_eq!(carol.unsent().unwrap(), 1, "it waits for the current key");
    world.sync(&mut alice).await.unwrap();
    world.sync(&mut carol).await.unwrap();
    assert_eq!(notes(&carol), ["before", "after", "from carol"]);
}

#[tokio::test]
async fn joining_is_done_only_with_the_key_on_disk_and_the_invite_forgotten() {
    let world = World::new().await;
    let mut alice = world.create().await;
    note(&mut alice, "hello", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    // Often, since it hung on which message came last.
    for n in 0..5 {
        let link = world.invite(&mut alice, "Bob").await;
        let bob = world.join(&format!("bob{n}"), &link).await.unwrap();
        assert_eq!(notes(&bob), ["hello"]);
        assert!(
            bob.invite().unwrap().is_none(),
            "the link is of no more use"
        );
        // One look at the log is enough for the owner to change the key.
        let clock = world.clock();
        let remote = world.remote();
        let mut session = Session::open(&mut alice, &remote, &clock).await.unwrap();
        session.catch_up().await.unwrap();
        session.close().await;
        assert!(!alice.state().key_is_older_than_a_join());
    }
}

/// Someone who has the link and the server can log a `member_key` of their
/// own. Comparing fingerprints is the only thing that finds it.
#[test]
fn someone_elses_keys_under_this_machines_id_stop_it() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let (me, link, _) = alice.invite_member("Bob", START).unwrap();
    paper.sync(&mut alice);
    let mut bob = paper.join(&dir.0.join("bob"), &link);
    let mut mallory = paper.join(&dir.0.join("mallory"), &link);
    paper.collect(&mut mallory);
    assert!(paper.has(me));
    let applied = paper.show(&mut bob);
    assert!(applied.halted.is_some(), "{applied:?}");
    assert!(note(&mut bob, "for the impostor", START).is_err());
    assert!(bob.outgoing(START).unwrap().is_empty());
    // Were it shown all the same, it would be the one of the keys made here.
    let shown = |replica: &Replica| {
        let members = flows::members(replica).unwrap();
        let mine = members.into_iter().find(|(id, _)| *id == me);
        mine.and_then(|(_, fingerprint)| fingerprint)
            .map(|fingerprint| fingerprint.to_string())
    };
    paper.show(&mut alice);
    assert!(shown(&alice).is_some());
    assert_ne!(shown(&bob), shown(&alice));
    // The one whose keys they are goes on.
    assert!(paper.show(&mut mallory).halted.is_none());
}

/// The server keeps the invite's record until the joiner says that it is on
/// disk, or until the key changes.
#[tokio::test]
async fn a_record_that_was_never_confirmed_goes_with_the_key_change() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let (_bob, entry) = prepared(&world, &link).await;
    let (remote, token) = (world.remote(), admission(&link));
    remote.join(link.thread, &token, entry.entry).await.unwrap();
    let invite = Invite::new(link.thread, link.secret.clone());
    let raw = invite.admission_token().unwrap();
    let hash = duet_protocol::thread::invite_token_hash(raw.expose()).0;
    let holds = || {
        let files = std::fs::read_dir(world.dir.0.join("server")).unwrap();
        files
            .map(|file| std::fs::read(file.unwrap().path()).unwrap())
            .any(|bytes| bytes.windows(hash.len()).any(|part| part == hash))
    };
    assert!(holds(), "the search works");
    world.sync(&mut alice).await.unwrap();
    assert_eq!(alice.state().current_key().unwrap().number, 2);
    assert!(!holds(), "a leaked link still opens it");
}

/// What waits was written after the removal that the server just told of.
#[tokio::test]
async fn text_from_offline_is_not_sealed_before_the_copy_has_caught_up() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let link = world.invite(&mut alice, "Carol").await;
    let mut carol = world.join("carol", &link).await.unwrap();
    for replica in [&mut alice, &mut bob, &mut carol] {
        world.sync(replica).await.unwrap();
    }
    alice.remove(MemberId(3), world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let removed_at = alice.state().seq();
    note(&mut bob, "after carol left", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    let shown = bob.entries(removed_at, 1).unwrap().remove(0);
    let newest = bob.state().current_key().unwrap().number;
    assert_eq!(shown.entry.header.key, newest, "Carol holds the other key");
    assert!(shown.timing.unseen_removals.is_empty());
}

#[tokio::test]
async fn the_owners_text_is_not_sealed_under_the_key_in_a_used_invite() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let link = world.invite(&mut alice, "Bob").await;
    let _bob = world.join("bob", &link).await.unwrap();
    note(&mut alice, "after bob joined", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    let shown = alice.entries(3, 10).unwrap();
    let note = shown.iter().find(|shown| shown.text.is_some()).unwrap();
    assert_eq!(note.entry.header.key, 2);
}
