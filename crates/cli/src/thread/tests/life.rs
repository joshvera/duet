//! A thread from its creation to its end.

use duet_protocol::thread::MemberId;

use super::*;

#[tokio::test]
async fn two_machines_share_notes_and_agree_on_the_log() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    note(&mut alice, "from alice", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    note(&mut bob, "from bob", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    world.sync(&mut alice).await.unwrap();
    assert_eq!(notes(&alice), ["from alice", "from bob"]);
    assert_eq!(notes(&bob), notes(&alice));
    assert_eq!(alice.state().head(), bob.state().head());
    assert_eq!(
        bob.names().unwrap().get(&MemberId(2)).map(String::as_str),
        Some("Bob")
    );
    assert_eq!(bob.label().unwrap().as_deref(), Some("parser"));
    // The key changed after Bob joined, in case the invite had leaked.
    assert_eq!(alice.state().current_key().unwrap().number, 2);
    assert!(bob.invite().unwrap().is_none(), "the link is forgotten");
}

#[tokio::test]
async fn members_go_on_writing_when_the_owner_is_gone_for_good() {
    let world = World::new().await;
    let (alice, mut bob) = world.pair().await;
    let thread = alice.thread();
    drop(alice);
    world.home("alice").delete(thread).unwrap();
    assert!(!world.home("alice").dir(thread).exists());
    note(&mut bob, "still here", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    assert_eq!(bob.unsent().unwrap(), 0);
    assert_eq!(notes(&bob), ["still here"]);
    // Nobody can take the owner's place.
    assert!(bob.invite_member("Carol", world.time()).is_err());
    assert!(bob.remove(MemberId::OWNER, world.time()).is_err());
    assert!(bob.close(world.time()).is_err());
}

#[tokio::test]
async fn cancelling_an_invite_leaves_the_other_members_with_the_new_key() {
    let world = World::new().await;
    let (mut alice, mut bob) = world.pair().await;
    let carols = world.invite(&mut alice, "Carol").await;
    alice.remove(MemberId(3), world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    note(&mut alice, "after", world.time()).unwrap();
    world.sync(&mut alice).await.unwrap();
    world.sync(&mut bob).await.unwrap();
    assert_eq!(notes(&bob), ["after"]);
    note(&mut bob, "and back", world.time()).unwrap();
    world.sync(&mut bob).await.unwrap();
    world.sync(&mut alice).await.unwrap();
    assert_eq!(notes(&alice), ["after", "and back"]);
    assert!(world.join("carol", &carols).await.is_err());
}
