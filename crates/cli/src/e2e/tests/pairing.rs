//! The actual pair preset, host link and two sibling Sheprd tunnels.
use super::*;
use crate::{
    Cli, Command,
    host::{self as hosting, Answer, Event},
    page::Page,
    recording::Store,
    sink::Sink,
    surface::{Supervisor, tests::live_channel},
    usage::Ledger,
};
use clap::Parser;
use duet_protocol::wire::HostMessage;
use std::sync::Arc;
use tokio::{io::DuplexStream, sync::mpsc};

async fn rpc(io: &mut BufReader<DuplexStream>, request: &str) -> anyhow::Result<Value> {
    io.get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await?;
    Ok(serde_json::from_slice(
        &read_line(io).await?.context("no MCP reply")?,
    )?)
}

async fn info(io: &mut BufReader<DuplexStream>) -> anyhow::Result<Value> {
    let reply = rpc(
        io,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_info"}}"#,
    )
    .await?;
    Ok(serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .context("no session info")?,
    )?)
}

#[test]
fn pair_selects_one_named_invite_without_an_admission_limit() -> anyhow::Result<()> {
    let Command::Pair(args) =
        Cli::try_parse_from(["duet", "pair", "Alice", "--", "codex"])?.command
    else {
        anyhow::bail!("expected pair");
    };
    let args = args.share()?;
    assert!(matches!(&args.via, hosting::Via::Sheprd(_)));
    assert_eq!(args.ttl, Duration::from_secs(7200));
    assert_eq!(args.mode, Mode::ReadOnly);
    assert_eq!(args.offer.code, duet_protocol::code::CodeAccess::Ask);
    assert_eq!(args.offer.admit, None);
    assert!(args.record && !args.offer.reviewers);
    assert_eq!(args.offer.pair.as_deref(), Some("Alice"));
    Ok(())
}

async fn pairing(answer: Option<Answer>) -> anyhow::Result<()> {
    let endpoint = relay().await?;
    let Command::Pair(args) = Cli::try_parse_from([
        "duet",
        "pair",
        "Alice",
        "--sheprd-relay",
        &endpoint,
        "--",
        "codex",
    ])?
    .command
    else {
        anyhow::bail!("expected pair")
    };
    let args = args.share()?;
    let dir = crate::approve::private_dir()?;
    let mut link = hosting::open(
        &args.via,
        args.mode,
        args.ttl,
        TermSize { cols: 80, rows: 24 },
        "codex",
        View::Screen,
        args.offer,
        Some(Store::at(dir.clone())),
    )
    .await?;
    link.pair = args.pair;
    let invite = crate::e2e::Invite::parse(&link.join_link)?;
    let rights = link.rights.clone();
    assert_eq!(rights.rules().describe(), "none");
    let (surface, mut questions, mut notes, live) = live_channel();
    live.store(answer.is_some(), std::sync::atomic::Ordering::Relaxed);
    // Even an open companion may never receive this question.
    let (page, mut messages) = Page::new();
    page.set_open(true);
    let supervisor = Supervisor::new(vec![surface]).with_companion(Some(Arc::new(page.clone())));
    let (tx, rx) = mpsc::channel(16);
    let (pty, _typed) = std::sync::mpsc::channel();
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Pty(pty),
        supervisor,
        Ledger::new(args.cap),
    ));
    let (a, b) = tokio::try_join!(dial(&invite), dial(&invite))?;
    let (mut first, mut second) = (BufReader::new(a.io), BufReader::new(b.io));
    const INIT: &str =
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"test"}}}"#;
    let (one, two) = tokio::try_join!(rpc(&mut first, INIT), rpc(&mut second, INIT))?;
    assert!(one.get("result").is_some() && two.get("result").is_some());
    let mut guest = first;
    let before = info(&mut guest).await?;
    assert_eq!(before["mode"], "read-only");
    assert_eq!(before["recorded"], true);
    if answer.is_none() {
        assert!(questions.try_recv().is_err());
        live.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    {
        let q = questions.recv().await.context("missing grant")?;
        assert!(
            q.text.contains("all holders")
                && q.text.contains("Confirm with Alice out of band")
                && q.text.contains("auto"),
            "{}",
            q.text
        );
        assert!(q.reply.send(answer.unwrap_or(Answer::Once)).is_ok());
    }
    let accepted = answer != Some(Answer::Deny);
    let outcome = if accepted {
        "now has mode auto"
    } else {
        "remains read-only"
    };
    while !notes
        .recv()
        .await
        .context("missing decision")?
        .text
        .contains(outcome)
    {}
    assert_eq!(rights.share_mode(), Mode::ReadOnly);
    assert_eq!(
        info(&mut guest).await?["mode"],
        if accepted { "auto" } else { "read-only" }
    );
    assert!(questions.try_recv().is_err());
    while let Ok(message) = messages.try_recv() {
        assert!(!matches!(message, HostMessage::PageAsk { .. }));
    }
    page.set_open(false);
    if accepted {
        for request in [
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_keys","arguments":{"keys":["enter"]}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"send_prompt","arguments":{"text":"/permissions"}}}"#,
        ] {
            let deny = async {
                let question = questions
                    .recv()
                    .await
                    .context("critical input did not ask")?;
                assert!(question.reply.send(Answer::Deny).is_ok());
                anyhow::Ok(())
            };
            let (reply, ()) = tokio::try_join!(rpc(&mut guest, request), deny)?;
            assert_eq!(reply["result"]["isError"], true);
        }
    }
    assert_eq!(
        info(&mut second).await?["mode"],
        if accepted { "auto" } else { "read-only" }
    );
    drop((guest, second, a.keep, b.keep));
    while !notes
        .recv()
        .await
        .context("missing departure")?
        .text
        .contains(" left")
    {}
    let third = dial(&invite).await?;
    let mut rejoined = BufReader::new(third.io);
    assert!(rpc(&mut rejoined, INIT).await?.get("result").is_some());
    assert_eq!(
        info(&mut rejoined).await?["mode"],
        if accepted { "auto" } else { "read-only" }
    );
    assert!(questions.try_recv().is_err());
    tx.send(Event::Stop).await?;
    task.await??;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn pairing_only_grants_auto_after_a_local_yes() -> anyhow::Result<()> {
    for answer in [None, Some(Answer::Deny), Some(Answer::Once)] {
        tokio::time::timeout(Duration::from_secs(10), pairing(answer)).await??;
    }
    Ok(())
}
