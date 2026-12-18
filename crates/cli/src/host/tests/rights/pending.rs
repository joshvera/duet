use super::*;

#[tokio::test]
async fn stop_on_take_precedes_queued_raises_even_with_a_full_queue() -> anyhow::Result<()> {
    stop_on_take(true).await
}

#[tokio::test]
async fn stop_on_take_needs_no_queued_stop_or_spare_capacity() -> anyhow::Result<()> {
    stop_on_take(false).await
}

async fn stop_on_take(queue_stop: bool) -> anyhow::Result<()> {
    let (mut link, _guest) = offers::local_share(Mode::ReadOnly).await?;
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

#[tokio::test]
async fn an_offer_blocks_relay_input_still_waiting_for_approval() -> anyhow::Result<()> {
    pending_input(true).await
}

#[tokio::test]
async fn read_only_blocks_relay_input_still_waiting_for_approval() -> anyhow::Result<()> {
    pending_input(false).await
}

async fn pending_input(offer: bool) -> anyhow::Result<()> {
    let mut link = relay_guest_link(Mode::Ask).await?;
    let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, mut rx) = mpsc::channel(8);
    let inbox = crate::inbox::Inbox::default();
    let sink = Sink::Inbox(inbox.clone());
    let input = RelayMessage::Input {
        request_id: 3,
        input: prompt("continue"),
        guest: Some(alex()),
    };
    link.on_relay(input, &tx, &sink, &supervisor, &Ledger::new(Cap::default()))
        .await?;
    let question = questions.recv().await.context("missing input question")?;
    if offer {
        let (kept, _reply) = oneshot::channel();
        link.on_handoff(
            handoff::Ask::Offer {
                guest: None,
                package: Box::default(),
                then: Default::default(),
                kept,
            },
            &tx,
            &supervisor,
        )
        .await?;
    } else {
        link.on_event(Event::SetMode(Mode::ReadOnly), &tx, &sink, &supervisor)
            .await?;
    }
    assert!(question.reply.send(Answer::Once).is_ok());
    assert_eq!(outcome(&mut rx).await, Some(Outcome::Denied));
    assert!(inbox.take().is_empty());
    assert!(
        std::iter::from_fn(|| notes.try_recv().ok())
            .any(|note| note.text.contains("guest rights changed"))
    );
    Ok(())
}

#[tokio::test]
async fn a_display_acknowledgement_cannot_replace_newly_required_approval() -> anyhow::Result<()> {
    let mut link = relay_guest_link(Mode::Auto).await?;
    let (surface, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![surface]);
    let (tx, mut rx) = mpsc::channel(8);
    let inbox = crate::inbox::Inbox::default();
    let sink = Sink::Inbox(inbox.clone());
    let input = RelayMessage::Input {
        request_id: 3,
        input: prompt("continue"),
        guest: Some(alex()),
    };
    link.on_relay(input, &tx, &sink, &supervisor, &Ledger::new(Cap::default()))
        .await?;
    let shown = tokio::time::timeout(Duration::from_secs(2), notes.recv())
        .await?
        .context("nothing shown")?
        .shown
        .context("no acknowledgement requested")?;
    link.on_event(Event::SetMode(Mode::Ask), &tx, &sink, &supervisor)
        .await?;
    assert!(shown.send(true).is_ok());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), outcome(&mut rx)).await?,
        Some(Outcome::Denied)
    );
    assert!(questions.try_recv().is_err());
    assert!(inbox.take().is_empty());
    Ok(())
}

#[tokio::test]
async fn approval_uses_the_live_invite_grant_on_both_transports() -> anyhow::Result<()> {
    for tailnet in [false, true] {
        let (mut link, _connection) = local_pair_via(tailnet).await?;
        let id = link.rights.identity(&alex().id).context("missing invite")?;
        link.rights
            .grant(&alex().id, Mode::Ask, None, crate::clock::now())
            .context("grant")?;
        let (surface, mut questions, _notes, _live) = crate::surface::tests::live_channel();
        let supervisor = Supervisor::new(vec![surface]);
        let (tx, mut rx) = mpsc::channel(8);
        let inbox = crate::inbox::Inbox::default();
        let sink = Sink::Inbox(inbox.clone());
        let ledger = Ledger::new(Cap::default());
        for (request_id, expected) in [(1, Outcome::Done), (2, Outcome::Denied)] {
            let input = RelayMessage::Input {
                request_id,
                input: prompt("continue"),
                guest: Some(alex()),
            };
            link.on_relay(input, &tx, &sink, &supervisor, &ledger)
                .await?;
            let question = tokio::time::timeout(Duration::from_secs(2), questions.recv())
                .await?
                .context("missing input question")?;
            if expected == Outcome::Denied {
                assert!(link.rights.clear(&id));
            }
            assert!(question.reply.send(Answer::Once).is_ok());
            assert_eq!(outcome(&mut rx).await, Some(expected));
        }
        assert_eq!(inbox.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn approval_survives_disconnect_only_while_the_invite_allows_it() -> anyhow::Result<()> {
    for clear in [false, true] {
        let (mut link, connection) = local_pair().await?;
        let id = link.rights.identity(&alex().id).context("missing invite")?;
        link.rights
            .grant(&alex().id, Mode::Ask, None, crate::clock::now())
            .context("grant")?;
        let (local, mut questions, _notes, _live) = crate::surface::tests::live_channel();
        let supervisor = Supervisor::new(vec![local]);
        let (tx, mut rx) = mpsc::channel(8);
        let inbox = crate::inbox::Inbox::default();
        link.on_relay(
            RelayMessage::Input {
                request_id: 1,
                input: prompt("continue"),
                guest: Some(alex()),
            },
            &tx,
            &Sink::Inbox(inbox.clone()),
            &supervisor,
            &Ledger::new(Cap::default()),
        )
        .await?;
        let question = tokio::time::timeout(Duration::from_secs(2), questions.recv())
            .await?
            .context("missing input question")?;
        drop(connection);
        assert!(link.rights.invite(&alex().id).is_none());
        if clear {
            assert!(link.rights.clear(&id));
        }
        assert!(question.reply.send(Answer::Once).is_ok());
        let expected = if clear {
            Outcome::Denied
        } else {
            Outcome::Done
        };
        assert_eq!(outcome(&mut rx).await, Some(expected));
        assert_eq!(inbox.len(), usize::from(!clear));
    }
    Ok(())
}

#[tokio::test]
async fn pairing_redial_preserves_pending_input_approval() -> anyhow::Result<()> {
    let (mut link, _initial) = local_pair_via(true).await?;
    let Conn::Local { session, .. } = &link.conn else {
        bail!("expected local session");
    };
    let session = session.clone();
    let invite = link.rights.invite("g1").context("missing invite")?;
    let node = "nA".parse().map_err(anyhow::Error::msg)?;
    let connect = || session.invited(invite.on_node(&node, "laptop"));
    const INIT: &[u8] = br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#;
    session.replace_connection(&invite);
    let original = connect();
    original.mcp(INIT).await;
    let old = link.rights.invite("g2").context("missing first dial")?;
    link.rights
        .grant("g2", Mode::Ask, None, Instant::now())
        .context("grant")?;
    let (local, mut questions, _notes, _live) = crate::surface::tests::live_channel();
    let (tx, mut rx) = mpsc::channel(8);
    let inbox = crate::inbox::Inbox::default();
    link.on_relay(
        RelayMessage::Input {
            request_id: 1,
            input: prompt("continue"),
            guest: Some(bo()),
        },
        &tx,
        &Sink::Inbox(inbox.clone()),
        &Supervisor::new(vec![local]),
        &Ledger::new(Cap::default()),
    )
    .await?;
    let question = tokio::time::timeout(Duration::from_secs(2), questions.recv())
        .await?
        .context("missing question")?;
    session.replace_connection(&old);
    let replacement = connect();
    replacement.mcp(INIT).await;
    assert_eq!(
        link.rights.invite("g3").context("missing redial")?.id,
        old.id
    );
    assert!(question.reply.send(Answer::Once).is_ok());
    assert_eq!(outcome(&mut rx).await, Some(Outcome::Done));
    assert_eq!(inbox.len(), 1);
    Ok(())
}
