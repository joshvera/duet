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
