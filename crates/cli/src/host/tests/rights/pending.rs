use super::*;

async fn local_link(mode: Mode) -> Link {
    let duet_relay::local::Opened {
        session,
        from_guests,
    } = duet_relay::local::open(
        mode,
        Duration::from_secs(60),
        TermSize { cols: 80, rows: 24 },
        "claude",
        View::Screen,
    );
    test_link(
        mode,
        Conn::Local {
            session,
            from_guests,
            _hosted: Default::default(),
        },
    )
    .await
}

#[tokio::test]
async fn stop_on_take_precedes_queued_raises_even_with_a_full_queue() -> anyhow::Result<()> {
    stop_on_take(true).await
}

#[tokio::test]
async fn stop_on_take_needs_no_queued_stop_or_spare_capacity() -> anyhow::Result<()> {
    stop_on_take(false).await
}

async fn stop_on_take(queue_stop: bool) -> anyhow::Result<()> {
    let mut link = local_link(Mode::ReadOnly).await;
    let (tx, mut rx) = mpsc::channel(if queue_stop { 2 } else { 1 });
    let supervisor = Supervisor::default();
    let sink = Sink::Inbox(Default::default());
    let ledger = Ledger::new(Cap::default());
    link.handoff.after = Some(crate::handoff::Then::Stop);
    tx.try_send(Event::SetMode(Mode::Auto))?;
    if queue_stop {
        tx.try_send(Event::Stop)?;
    }
    link.on_relay(
        RelayMessage::HandoffTaken { guest: alex() },
        &tx,
        &sink,
        &supervisor,
        &ledger,
    )
    .await?;
    tokio::time::timeout(
        Duration::from_secs(1),
        link.serve(&mut rx, &tx, &sink, &supervisor, &ledger),
    )
    .await
    .context("take did not stop the share")??;
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    assert!(matches!(rx.try_recv(), Ok(Event::SetMode(Mode::Auto))));
    Ok(())
}
