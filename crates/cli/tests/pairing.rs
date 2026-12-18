mod common;
#[path = "common/sheprd.rs"]
mod sheprd;

use common::{host_agent::HostAgent, *};
use serde_json::json;

#[tokio::test]
async fn pairing_rejects_conflicts_and_asks_before_recording() -> Result {
    let mut command = duet();
    command.env("COLUMNS", "66").env("XDG_RUNTIME_DIR", "/tmp");
    let mut host = HostAgent::start_with("http://127.0.0.1:1", command).await?;
    host.initialize(true).await?;
    let tools = host.rpc("tools/list", json!({})).await?;
    let share = tools["result"]["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["name"] == "share"))
        .ok_or("missing share")?;
    assert_eq!(share["inputSchema"]["properties"]["pair"]["type"], "string");
    for args in [
        json!({"pair":"Alice","record":false}),
        json!({"pair":"Alice","via":"relay"}),
        json!({"pair":"Alice","ttl_minutes":30}),
        json!({"pair":"Alice","mode":"auto"}),
        json!({"pair":"Alice","reviewer":true}),
    ] {
        let (text, failed) = host.call("share", args).await?;
        assert!(failed && text.contains("pair requires"), "{text}");
    }
    assert!(host.asked.is_empty());
    let (text, failed) = host.call("share", json!({"pair":"Alice"})).await?;
    assert!(failed && text.contains("local approval"), "{text}");
    let warning = host.asked.pop_front().ok_or("no consent question")?;
    assert!(warning.starts_with("duet pair wants duet to"), "{warning}");
    for word in ["Alice", "Sheprd", "2h", "Recording", "private"] {
        assert!(warning.contains(word), "{warning}");
    }
    assert_eq!(host.call("share_status", json!({})).await?.0, "Not shared.");
    Ok(())
}

#[tokio::test]
async fn pairing_requires_a_terminal_before_recording() -> Result {
    let output = duet()
        .args(["pair", "Alice", "--", "codex"])
        .env("XDG_DATA_HOME", "/dev/null")
        .env("DUET_SHEPRD_RELAYS", "http://127.0.0.1:1")
        .output()
        .await?;
    let err = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(
        err.contains("duet pair needs a terminal to ask before recording"),
        "{err}"
    );
    Ok(())
}

#[tokio::test]
async fn pairing_cannot_fall_back_to_an_unrecorded_share() -> Result {
    let mut command = duet();
    command
        .env("COLUMNS", "66")
        .env("XDG_RUNTIME_DIR", "/tmp")
        .env("XDG_DATA_HOME", "/dev/null")
        .env("DUET_SHEPRD_RELAYS", "http://127.0.0.1:1");
    let mut host = HostAgent::start_with("http://127.0.0.1:1", command).await?;
    host.initialize(true).await?;
    host.answer = json!({"action":"accept","content":{"allow":true}});
    let (text, failed) = host.call("share", json!({"pair":"Alice"})).await?;
    assert!(
        failed && text.contains("could not start recording"),
        "{text}"
    );
    assert_eq!(host.call("share_status", json!({})).await?.0, "Not shared.");
    Ok(())
}

#[tokio::test]
async fn dialog_only_pairing_shows_the_invite_only_after_consent() -> Result {
    let endpoint = sheprd::relay().await?;
    let mut nonce = [0_u8; 6];
    getrandom::fill(&mut nonce)?;
    let data = std::env::temp_dir().join(format!("duet-pair-{}", hex::encode(nonce)));
    std::fs::create_dir(&data)?;
    let mut command = duet();
    command
        .env("DUET_SHEPRD_RELAYS", &endpoint)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_RUNTIME_DIR", &data)
        .env("COLUMNS", "66");
    let mut host = HostAgent::start_with(&endpoint, command).await?;
    host.initialize(true).await?;
    host.answer = json!({"action":"accept","content":{"allow":true}});
    let (reply, failed) = host.call("share", json!({"pair":"Alice"})).await?;
    assert!(!failed, "{reply}");
    let consent = host.asked.pop_front().ok_or("missing consent")?;
    assert!(consent.contains("Recording") && !consent.contains("guest-link.txt"));
    let dialog = host
        .asked
        .pop_front()
        .ok_or("missing path")?
        .replace('\n', "");
    assert!(dialog.contains("i1") && dialog.contains("Alice"));
    let start = dialog
        .find(data.to_str().ok_or("invalid test path")?)
        .ok_or("missing directory")?;
    let path = &dialog[start..];
    assert!(path.ends_with("/guest-link.txt") && std::path::Path::new(path).is_file());
    assert!(host.asked.is_empty());
    let (status, _) = host.call("share_status", json!({})).await?;
    for text in [reply, status].iter().chain(&host.notes) {
        assert!(!text.contains("guest-link.txt") && !text.contains("duet+sheprd://"));
    }
    host.call("share_stop", json!({})).await?;
    std::fs::remove_dir_all(data)?;
    Ok(())
}

#[tokio::test]
async fn oversized_invite_path_refuses_before_consent() -> Result {
    let mut command = duet();
    command
        .env("XDG_RUNTIME_DIR", format!("/tmp/{}", "a".repeat(240)))
        .env("COLUMNS", "66");
    let mut host = HostAgent::start_with("http://127.0.0.1:1", command).await?;
    host.initialize(true).await?;
    let (text, failed) = host.call("share", json!({"pair":"Alice"})).await?;
    assert!(failed && text.contains("No local display"), "{text}");
    assert!(host.asked.is_empty());
    assert_eq!(host.call("share_status", json!({})).await?.0, "Not shared.");
    Ok(())
}
