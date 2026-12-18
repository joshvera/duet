use duet_protocol::{Input, wire::HostMessage};

use super::*;
use crate::{
    host::Answer,
    page::Page,
    surface::{Asked, Request as Asking},
};

#[test]
fn an_agent_cannot_open_the_code_without_the_person() -> anyhow::Result<()> {
    assert_eq!(agent_code_access(None), CodeAccess::Ask);
    assert_eq!(agent_code_access(Some(CodeAccess::Off)), CodeAccess::Off);
    assert_eq!(
        agent_code_access(Some(CodeAccess::On)),
        CodeAccess::Ask,
        "a prompt injection asking for on still asks the person"
    );
    let args: CreateArgs = serde_json::from_value(json!({ "code": "off" }))?;
    assert_eq!(args.code, Some(CodeAccess::Off));
    Ok(())
}

#[test]
fn opencode_1_shares_say_guests_cannot_send() {
    let text = approvals(Kind::Inbox, false, true, true);
    assert!(text.contains("guests can read what you post but not send"));
    assert!(approvals(Kind::Transcript, true, true, false).contains("as a duet question"));
}

#[tokio::test]
async fn the_host_page_cannot_approve_input_a_source_refuses() {
    let (page, mut out) = Page::new();
    page.set_open(true);
    let asked = Asked {
        who: "guest Bob (codex, g2)".into(),
        request: Asking::Input(Input::Prompt {
            text: "run the tests".into(),
        }),
    };
    let page: Arc<dyn Surface> = Arc::new(page);
    let refusing = supervisor(Vec::new(), Some(page.clone()), false);
    let refused = tokio::time::timeout(Duration::from_secs(1), refusing.ask(&asked)).await;
    assert!(matches!(refused, Ok(Answer::Unavailable)), "{refused:?}");
    assert!(out.try_recv().is_err(), "the page was asked");
    let taking = supervisor(Vec::new(), Some(page), true);
    drop(taking.ask(&asked));
    assert!(
        matches!(out.try_recv(), Ok(HostMessage::PageAsk { .. })),
        "the page is asked when the source takes input"
    );
}

#[test]
fn share_takes_a_transport() -> anyhow::Result<()> {
    let args: CreateArgs = serde_json::from_value(json!({ "via": "sheprd" }))?;
    assert_eq!(args.via, Some(Transport::Sheprd));
    let mut args: CreateArgs =
        serde_json::from_value(json!({"via":"tailnet","pair":"Alice","tailnet_node":"nPeer"}))?;
    assert!(args.preset()?.is_some());
    assert_eq!(args.via, Some(Transport::Tailnet));
    assert_eq!(
        args.tailnet_node,
        Some("nPeer".parse().map_err(anyhow::Error::msg)?)
    );
    assert!(
        serde_json::from_value::<CreateArgs>(json!({"via":"tailnet","tailnet_node":"alice"}))
            .is_err()
    );
    let args: CreateArgs = serde_json::from_value(json!({}))?;
    assert_eq!(args.via, None);
    assert!(!args.reviewer);
    let args: CreateArgs = serde_json::from_value(json!({ "reviewer": true }))?;
    assert!(args.reviewer);
    assert!(serde_json::from_value::<CreateArgs>(json!({ "via": "carrier pigeon" })).is_err());
    let recorded: CreateArgs = serde_json::from_value(json!({ "record": true }))?;
    assert_eq!(recorded.record, Some(true));
    assert!(recording_note(None).is_empty());
    assert!(
        recording_note(Some(std::path::Path::new("/r/x.cast"))).contains("Recording to /r/x.cast")
    );
    Ok(())
}

#[test]
fn other_tool_replies_tell_the_agent_about_waiting_messages() {
    assert_eq!(inbox_note("share_status", 0), None);
    assert_eq!(inbox_note("share_inbox", 2), None);
    assert_eq!(inbox_note("share_wait", 1), None);
    let one = inbox_note("share_status", 1).unwrap_or_default();
    assert!(one.starts_with("duet: 1 guest message the user approved waits in share_inbox"));
    let two = inbox_note("share_guests", 2).unwrap_or_default();
    assert!(two.starts_with("duet: 2 guest messages the user approved wait in share_inbox"));
}

#[test]
fn replies_count_unread_reviews_but_never_quote_them() {
    assert_eq!(reviews_note("share_status", 0), None);
    assert_eq!(reviews_note("share_reviews", 3), None);
    let one = reviews_note("share_guests", 1).unwrap_or_default();
    assert!(
        one.starts_with("duet: 1 new review note from a reviewer"),
        "{one}"
    );
}

#[test]
fn a_channel_server_never_agrees_to_the_stateless_revision() {
    let version = |requested: &str| {
        initialize(&json!({ "protocolVersion": requested }), DuetCommand::Slash)["protocolVersion"]
            .clone()
    };
    assert_eq!(version("2025-11-25"), "2025-11-25");
    assert_eq!(version("2025-06-18"), "2025-06-18");
    assert_eq!(version("2026-07-28"), "2025-11-25");
    assert_eq!(version("1999-01-01"), "2025-11-25");
    assert_eq!(
        initialize(&json!({}), DuetCommand::Slash)["protocolVersion"],
        "2025-11-25"
    );
    assert_eq!(
        initialize(&json!({}), DuetCommand::Slash)["capabilities"]["experimental"]
            [channel::CAPABILITY],
        json!({})
    );
}

#[test]
fn codex_is_told_to_type_its_skill() {
    let params = json!({ "clientInfo": { "name": "codex-mcp-client", "version": "0.171.0" } });
    let command = Client::from_initialize(&params).command;
    let instructions = initialize(&params, command)["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(instructions.contains("`$duet inbox`"), "{instructions}");
    assert!(!instructions.contains("/duet"), "{instructions}");
}
