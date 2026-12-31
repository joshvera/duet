//! `duet thread append`, as a script sees it.

use super::*;
use crate::thread::{append::Script, secrets::Secrets};

async fn run(world: &World, replica: &mut Replica, input: &str) -> (bool, Vec<serde_json::Value>) {
    let (remote, secrets, clock) = (world.remote(), Secrets::new().unwrap(), world.clock());
    let mut script = Script {
        replica,
        remote: &remote,
        clock: &clock,
        secrets: &secrets,
        source: "script:ci".into(),
    };
    let mut out = Vec::new();
    let all = script.run(input.as_bytes(), &mut out).await.unwrap();
    let out = String::from_utf8(out).unwrap();
    let answers = out.lines().map(|line| serde_json::from_str(line).unwrap());
    (all, answers.collect())
}

fn record(n: u64, text: &str) -> String {
    serde_json::json!({"v": 1, "n": n, "entry": {"kind": "note", "text": text}}).to_string() + "\n"
}

#[tokio::test]
async fn each_record_is_answered_and_a_repeated_one_is_stored_once() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let input = [record(1, "one"), record(2, "two")].concat();
    let (all, answers) = run(&world, &mut alice, &input).await;
    assert!(all);
    assert_eq!(
        answers[0],
        serde_json::json!({"n":1,"seq":2,"status":"stored"})
    );
    assert_eq!(answers[1]["seq"], 3);
    let input = [record(2, "two"), record(3, "three")].concat();
    let (all, answers) = run(&world, &mut alice, &input).await;
    assert!(all);
    assert_eq!(
        answers[0],
        serde_json::json!({"n":2,"seq":3,"status":"duplicate"})
    );
    assert_eq!(answers[1]["status"], "stored");
    assert_eq!(notes(&alice), ["one", "two", "three"]);
}

#[tokio::test]
async fn what_is_not_a_note_in_order_is_refused_without_quoting_it() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let input = [
        "SAUCE\n".to_owned(),
        record(5, "SAUCE"),
        r#"{"v":2,"n":1,"entry":{"kind":"note","text":"SAUCE"}}"#.to_owned() + "\n",
        r#"{"v":1,"n":1,"entry":{"kind":"reply","text":"SAUCE"}}"#.to_owned() + "\n",
        record(1, "PASSWORD=hunter22"),
    ]
    .concat();
    let (all, answers) = run(&world, &mut alice, &input).await;
    assert!(!all);
    for answer in &answers[..4] {
        assert_eq!(answer["status"], "refused", "{answer}");
        assert!(!answer.to_string().contains("SAUCE"), "{answer}");
    }
    assert_eq!(answers[4]["status"], "stored");
    assert_eq!(notes(&alice), ["PASSWORD=[redacted: value]"]);
}

#[tokio::test]
async fn more_than_a_batch_goes_through() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let input: String = (1..=230).map(|n| record(n, &format!("note {n}"))).collect();
    let (all, answers) = run(&world, &mut alice, &input).await;
    assert!(all);
    assert_eq!(answers.len(), 230);
    assert_eq!(notes(&alice).len(), 230);
}

#[tokio::test]
async fn offline_records_wait_and_go_out_later() {
    let world = World::new().await;
    let mut alice = world.create().await;
    let gone = Remote::new("127.0.0.1:1".parse().unwrap());
    let (secrets, clock) = (Secrets::new().unwrap(), world.clock());
    let mut script = Script {
        replica: &mut alice,
        remote: &gone,
        clock: &clock,
        secrets: &secrets,
        source: "script:ci".into(),
    };
    let mut out = Vec::new();
    let input = record(1, "one");
    assert!(!script.run(input.as_bytes(), &mut out).await.unwrap());
    let answer: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(answer["status"], "waiting");
    world.sync(&mut alice).await.unwrap();
    let (all, answers) = run(&world, &mut alice, &input).await;
    assert!(all);
    assert_eq!(answers[0]["status"], "duplicate");
    assert_eq!(notes(&alice), ["one"]);
}
