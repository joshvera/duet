use super::*;

#[tokio::test]
async fn pairing_rejects_conflicts_and_asks_before_recording() -> Result {
    let relay = relay().await?;
    let mut host = HostAgent::start(&relay).await?;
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
    for word in ["Alice", "Sheprd", "2h", "Recording", "private"] {
        assert!(warning.contains(word), "{warning}");
    }
    assert_eq!(host.call("share_status", json!({})).await?.0, "Not shared.");
    Ok(())
}

#[tokio::test]
async fn pairing_cannot_fall_back_to_an_unrecorded_share() -> Result {
    let output = duet()
        .args(["pair", "Alice", "--", "codex"])
        .env("XDG_DATA_HOME", "/dev/null")
        .env("DUET_SHEPRD_RELAYS", "http://127.0.0.1:1")
        .output()
        .await?;
    let err = String::from_utf8(output.stderr)?;
    assert!(!output.status.success());
    assert!(
        err.contains("Recording on") && err.contains("could not start recording"),
        "{err}"
    );
    Ok(())
}
