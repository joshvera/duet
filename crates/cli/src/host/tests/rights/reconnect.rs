use super::*;
use crate::usage::{self, Measures, Meter, Spent};

const INIT: &[u8] = br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#;

async fn call(
    guest: &duet_relay::local::LocalGuest,
    name: &str,
) -> anyhow::Result<serde_json::Value> {
    let request = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":{"text":"hello"}}});
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        guest.mcp(request.to_string().as_bytes()),
    )
    .await?
    .context("no reply")?;
    Ok(serde_json::from_str::<serde_json::Value>(&reply)?["result"].clone())
}

#[tokio::test]
async fn cost_cap_survives_redial() -> anyhow::Result<()> {
    let (mut link, first) = local_pair().await?;
    link.pair = None;
    let rights = link.rights.clone();
    let invite = rights.invite("g1").context("invite")?;
    let Conn::Local { session, .. } = &link.conn else {
        bail!("expected local")
    };
    let next = session.invited(invite);
    let ledger = Ledger::new(Cap::default());
    ledger.set_measures(Measures::TOKENS_AND_COST);
    let yes = Arc::new(AskOnly(Answer::Once, std::sync::Mutex::default()));
    let supervisor = Supervisor::new(vec![yes]);
    let (tx, rx) = mpsc::channel(8);
    let (typed, keys) = std::sync::mpsc::channel();
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Pty(typed),
        supervisor.clone(),
        ledger.clone(),
    ));
    tx.send(Event::SetMode(Mode::Ask)).await?;
    let share = crate::rights::tools::Share {
        events: &tx,
        rights: &rights,
        supervisor: &supervisor,
    };
    usage::tool::set_cap(
        &share,
        &ledger,
        &serde_json::json!({"guest":"g1","max_cost_usd":1}),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let sent = call(&first, "send_prompt").await?;
    assert_eq!(sent["isError"], false, "{sent}");
    let mut meter = Meter::new(&ledger);
    meter.prompt(&String::from_utf8(keys.try_iter().flatten().collect())?);
    meter.spend(
        None,
        Spent {
            cost_micros: Some(1_000_000),
            ..Default::default()
        },
    );
    drop(first);
    next.mcp(INIT).await;
    let refused = call(&next, "send_prompt").await?;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(refused.to_string().contains("cap"), "{refused}");
    assert!(keys.try_recv().is_err());
    tx.send(Event::Stop).await?;
    task.await??;
    Ok(())
}

#[tokio::test]
async fn room_mute_survives_redial_and_can_be_lifted() -> anyhow::Result<()> {
    let (mut link, first) = local_pair().await?;
    link.pair = None;
    let invite = link.rights.invite("g1").context("invite")?;
    let Conn::Local { session, .. } = &link.conn else {
        bail!("expected local")
    };
    let next = session.invited(invite);
    let room = link.room.clone();
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(crate::inbox::Inbox::default()),
        Supervisor::default(),
        Ledger::new(Cap::default()),
    ));
    crate::room::tool(
        "share_room_mute",
        &tx,
        &room,
        &serde_json::json!({"guest":"g1"}),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    drop(first);
    next.mcp(INIT).await;
    let blocked = call(&next, "room_post").await?;
    assert_eq!(blocked["isError"], true, "{blocked}");
    assert!(blocked.to_string().contains("muted"));
    crate::room::tool(
        "share_room_mute",
        &tx,
        &room,
        &serde_json::json!({"guest":"g2","muted":false}),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    assert_eq!(call(&next, "room_post").await?["isError"], false);
    tx.send(Event::Stop).await?;
    task.await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn missing_code_identity_resolves_the_pending_read() -> anyhow::Result<()> {
    let (mut link, guest) = local_pair().await?;
    link.conn
        .send(&HostMessage::SetCode {
            code: duet_protocol::code::CodeAccess::Ask,
        })
        .await?;
    let read = guest.mcp(br#"{"jsonrpc":"2.0","method":"tools/call","id":2,"params":{"name":"list_files","arguments":{}}}"#);
    tokio::pin!(read);
    assert!(futures_util::poll!(&mut read).is_pending());
    let message = loop {
        let msg = link.conn.recv().await.context("missing code call")?;
        if matches!(msg, RelayMessage::Code { .. }) {
            break msg;
        }
    };
    link.conn
        .send(&HostMessage::Kick { guest: "g1".into() })
        .await?;
    assert!(link.rights.identity("g1").is_none());
    let (tx, _rx) = mpsc::channel(8);
    link.on_relay(
        message,
        &tx,
        &Sink::Inbox(crate::inbox::Inbox::default()),
        &Supervisor::default(),
        &Ledger::new(Cap::default()),
    )
    .await?;
    let result = tokio::time::timeout(Duration::from_secs(1), read).await;
    assert!(result.is_ok(), "the relay still waits for a code result");
    let reply = result?.context("missing reply")?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply)?["result"]["isError"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn sheprd_kick_reports_invite_revocation_only() -> anyhow::Result<()> {
    let (mut link, _guest) = local_pair().await?;
    link.pair = None;
    let rights = link.rights.clone();
    let invite = rights.invite("g1").context("invite")?;
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(crate::inbox::Inbox::default()),
        Supervisor::default(),
        Ledger::new(Cap::default()),
    ));
    let result = guests::kick(&tx, &rights, "g1")
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(!invite.live());
    assert!(result.contains("all holders"));
    assert!(!result.contains("share_lock"));
    tx.send(Event::Stop).await?;
    task.await??;
    Ok(())
}
