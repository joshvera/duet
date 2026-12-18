use super::*;

#[tokio::test]
async fn handoff_lowers_rights_before_take_even_without_notifications() -> anyhow::Result<()> {
    use crate::handoff::Then;

    for (mode, then) in [
        (Mode::Auto, Then::ReadOnly),
        (Mode::Auto, Then::Stop),
        (Mode::ReadOnly, Then::Stop),
    ] {
        let (mut link, guest) = local_share(mode).await?;
        guest.mcp(br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"codex"}}}"#).await;
        // Keep the offer acknowledgement, then drop only the take notice.
        let Conn::Local { from_guests, .. } = &mut link.conn else {
            unreachable!()
        };
        while from_guests.try_recv().is_ok() {}
        link.conn
            .send(&HostMessage::GuestMode {
                guest: "g1".into(),
                mode: Some(Mode::Bypass),
            })
            .await?;
        let now = Instant::now();
        link.rights.grant("g1", Mode::Bypass, None, now);
        let (events, _rx) = mpsc::channel(1);
        let (kept, offered) = oneshot::channel();
        let offer = Event::Handoff(handoff::Ask::Offer {
            guest: None,
            package: Box::default(),
            then,
            kept,
        });
        link.on_event(
            offer,
            &events,
            &Sink::Inbox(Default::default()),
            &Supervisor::default(),
        )
        .await?;
        let ack = link.conn.recv().await.context("missing offer reply")?;
        link.on_relay(
            ack,
            &events,
            &Sink::Inbox(Default::default()),
            &Supervisor::default(),
            &Ledger::new(Cap::default()),
        )
        .await?;
        assert!(offered.await?);
        if let Conn::Local { from_guests, .. } = &mut link.conn {
            from_guests.close();
        }
        let info = guest.mcp(br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_info","arguments":{}}}"#).await.context("missing session info")?;
        let info: serde_json::Value = serde_json::from_str(&info)?;
        let session: serde_json::Value = serde_json::from_str(
            info["result"]["content"][0]["text"]
                .as_str()
                .context("missing session text")?,
        )?;
        assert_eq!(session["mode"], "read-only", "{then:?}: {session}");
        let before_take = (
            link.rights.mode_of(Some(&alex()), now),
            link.rights.mode_of(Some(&bo()), now),
        );
        let reply = guest.mcp(br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"take_handoff","arguments":{}}}"#).await.context("missing take result")?;
        let taken: serde_json::Value = serde_json::from_str(&reply)?;
        assert_eq!(taken["result"]["isError"], false, "{taken}");
        assert_eq!(
            before_take,
            (Mode::ReadOnly, Mode::ReadOnly),
            "package released with elevated rights for {then:?}"
        );
        assert_eq!(link.handoff.after, Some(then));
        assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::ReadOnly);
        assert_eq!(link.rights.mode_of(Some(&bo()), now), Mode::ReadOnly);
        link.on_event(
            Event::SetMode(Mode::Auto),
            &events,
            &Sink::Inbox(Default::default()),
            &Supervisor::default(),
        )
        .await?;
        assert_eq!(
            link.rights.share_mode(),
            Mode::ReadOnly,
            "lost take notice must keep raises blocked"
        );
    }
    Ok(())
}

pub(super) async fn local_share(
    mode: Mode,
) -> anyhow::Result<(Link, duet_relay::local::LocalGuest)> {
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
    let (hosted, _) = crate::e2e::prepare(session.clone(), &[], mode, None)?;
    let guest = session.invited(hosted.first().context("missing invite")?);
    let rights = hosted.rights();
    let link = test_link(
        Conn::Local {
            session,
            from_guests,
            hosted,
        },
        rights,
    )
    .await;
    Ok((link, guest))
}

#[tokio::test]
async fn handoff_refuses_a_mode_request_approved_after_the_offer() -> anyhow::Result<()> {
    let (mut link, guest) = local_share(Mode::Auto).await?;
    let (surface, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![surface]);
    let sink = Sink::Inbox(Default::default());
    let ledger = Ledger::new(Cap::default());
    let (tx, rx) = mpsc::channel(8);
    guest.mcp(br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"codex"}}}"#).await;
    let request = tokio::spawn(async move {
        guest.mcp(br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"request_mode","arguments":{"mode":"bypass"}}}"#).await
    });
    loop {
        let message = link.conn.recv().await.context("missing mode request")?;
        if matches!(message, RelayMessage::ModeRequest { .. }) {
            link.on_relay(message, &tx, &sink, &supervisor, &ledger)
                .await?;
            break;
        }
    }
    let question = questions.recv().await.context("no mode question")?;
    let (kept, _reply) = oneshot::channel();
    let offer = Event::Handoff(handoff::Ask::Offer {
        guest: None,
        package: Box::default(),
        then: crate::handoff::Then::ReadOnly,
        kept,
    });
    link.on_event(offer, &tx, &sink, &supervisor).await?;
    assert!(question.reply.send(Answer::Once).is_ok());
    let run = tokio::spawn(link.run(rx, tx.clone(), sink, supervisor, ledger));
    let reply = request.await?.context("no mode reply")?;
    crate::handoff::withdraw(&tx)
        .await
        .map_err(anyhow::Error::msg)?;
    tx.send(Event::Stop).await?;
    run.await??;
    let response: serde_json::Value = serde_json::from_str(&reply)?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(reply.contains("Not allowed"), "{reply}");
    let told: Vec<_> = std::iter::from_fn(|| notes.try_recv().ok())
        .map(|note| note.text)
        .collect();
    assert!(
        told.iter().any(|note| note.contains("/duet withdraw")),
        "{told:?}"
    );
    assert!(
        told.iter().any(|note| note.contains("approved")
            && note.contains("bypass")
            && note.contains("codex")),
        "{told:?}"
    );
    Ok(())
}

#[tokio::test]
async fn handoff_take_queued_before_replacement_does_not_unlock_it() -> anyhow::Result<()> {
    use crate::handoff::Then;
    let (mut link, _guest) = local_share(Mode::Auto).await?;
    let (tx, mut rx) = mpsc::channel(8);
    let sink = Sink::Inbox(Default::default());
    let supervisor = Supervisor::default();
    let ledger = Ledger::new(Cap::default());
    for then in [Then::ReadOnly, Then::Stop] {
        let (kept, reply) = oneshot::channel();
        let offer = Event::Handoff(handoff::Ask::Offer {
            guest: None,
            package: Box::default(),
            then,
            kept,
        });
        link.on_event(offer, &tx, &sink, &supervisor).await?;
        if then == Then::Stop {
            let earlier = RelayMessage::HandoffTaken { guest: bo() };
            link.on_relay(earlier, &tx, &sink, &supervisor, &ledger)
                .await?;
        }
        let ack = link.conn.recv().await.context("missing offer reply")?;
        link.on_relay(ack, &tx, &sink, &supervisor, &ledger).await?;
        assert!(reply.await?);
    }
    assert!(rx.try_recv().is_err(), "previous take stopped the share");
    tx.try_send(Event::CycleMode)?;
    tx.try_send(Event::Stop)?;
    link.serve(&mut rx, &tx, &sink, &supervisor, &ledger)
        .await?;
    assert!(rx.is_empty(), "previous take stopped the share early");
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    assert_eq!(link.handoff.after, Some(Then::Stop));
    Ok(())
}

#[tokio::test]
async fn handoff_blocks_raises_until_withdrawn() -> anyhow::Result<()> {
    let (mut link, guest) = local_share(Mode::Auto).await?;
    let (events, _rx) = mpsc::channel(8);
    let sink = Sink::Inbox(Default::default());
    let supervisor = Supervisor::default();
    let (kept, reply) = oneshot::channel();
    let offer = Event::Handoff(handoff::Ask::Offer {
        guest: None,
        package: Box::default(),
        then: crate::handoff::Then::ReadOnly,
        kept,
    });
    link.on_event(offer, &events, &sink, &supervisor).await?;
    let ledger = Ledger::new(Cap::default());
    let ack = link.conn.recv().await.context("missing offer reply")?;
    link.on_relay(ack, &events, &sink, &supervisor, &ledger)
        .await?;
    assert!(reply.await?);
    let Conn::Local { hosted, .. } = &link.conn else {
        unreachable!()
    };
    let invite = hosted.first().context("missing invite")?;
    let (answer, result) = oneshot::channel();
    for event in [
        Event::CycleMode,
        Event::SetMode(Mode::Bypass),
        Event::GuestMode(
            Grant {
                invite: Some(invite),
                guest: "g1".into(),
                who: "Alex".into(),
                mode: Some(Mode::Auto),
                lasting: None,
            },
            Some(answer),
        ),
    ] {
        link.on_event(event, &events, &sink, &supervisor).await?;
        assert_eq!(
            link.rights.share_mode(),
            Mode::ReadOnly,
            "offer still takeable"
        );
        assert_eq!(
            link.rights.mode_of(Some(&alex()), Instant::now()),
            Mode::ReadOnly
        );
    }
    assert_eq!(result.await?, Err(crate::handoff::RAISE_REFUSED.into()));
    // A retry supersedes the first withdrawal. Its reply must not unlock us.
    let (first, _old) = oneshot::channel();
    link.on_event(
        Event::Handoff(handoff::Ask::Withdraw(first)),
        &events,
        &sink,
        &supervisor,
    )
    .await?;
    let (reply, withdrawn) = oneshot::channel();
    link.on_event(
        Event::Handoff(handoff::Ask::Withdraw(reply)),
        &events,
        &sink,
        &supervisor,
    )
    .await?;
    let stale = link
        .conn
        .recv()
        .await
        .context("missing first withdrawal reply")?;
    link.on_relay(stale, &events, &sink, &supervisor, &ledger)
        .await?;
    // Even a successful send says nothing about support on an older relay.
    link.on_event(Event::SetMode(Mode::Auto), &events, &sink, &supervisor)
        .await?;
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    let ack = link.conn.recv().await.context("missing withdrawal reply")?;
    link.on_relay(ack, &events, &sink, &supervisor, &ledger)
        .await?;
    withdrawn.await?;
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    guest.mcp(br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"codex"}}}"#).await;
    let reply = guest.mcp(br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"take_handoff","arguments":{}}}"#).await.context("missing take result")?;
    let taken: serde_json::Value = serde_json::from_str(&reply)?;
    assert_eq!(taken["result"]["isError"], true, "{taken}");
    link.on_event(Event::SetMode(Mode::Auto), &events, &sink, &supervisor)
        .await?;
    assert_eq!(link.rights.share_mode(), Mode::Auto);
    Ok(())
}

#[tokio::test]
async fn replacing_a_pairing_connection_cannot_restore_a_pre_offer_grant() -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    let Conn::Local { session, .. } = &link.conn else {
        bail!("expected local session")
    };
    let session = session.clone();
    let invite = link.rights.invite("g1").context("missing pairing invite")?;
    let node = "nA".parse().map_err(anyhow::Error::msg)?;
    let (tx, _rx) = mpsc::channel(8);
    let supervisor = Supervisor::default();
    link.apply_grant(
        Grant::requested(alex(), Some(invite.clone()), Mode::Auto),
        None,
        &tx,
        &supervisor,
    )
    .await?;
    assert_eq!(
        link.rights.mode_of(Some(&alex()), Instant::now()),
        Mode::Auto
    );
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
    session.replace_connection(&invite);
    let replacement = session.invited(invite.on_node(&node, "laptop"));
    replacement
        .mcp(br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#)
        .await;
    assert!(link.rights.invite("g2").is_some());
    assert_eq!(
        link.rights.mode_of(Some(&bo()), Instant::now()),
        Mode::ReadOnly
    );
    Ok(())
}

#[tokio::test]
async fn pairing_yes_during_an_offer_leaves_the_invite_read_only() -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    let rights = link.rights.clone();
    let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, rx) = mpsc::channel(8);
    // The guest's join is queued. The standing question will open after the offer.
    let (kept, reply) = oneshot::channel();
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
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(Default::default()),
        supervisor,
        Ledger::new(Cap::default()),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(reply.await?);
        let question = questions.recv().await.context("no pairing question")?;
        assert!(question.reply.send(Answer::Once).is_ok());
        while !notes
            .recv()
            .await
            .context("missing refusal")?
            .text
            .contains(crate::handoff::RAISE_REFUSED)
        {}
        assert_eq!(
            rights.mode_of(Some(&alex()), Instant::now()),
            Mode::ReadOnly
        );
        tx.send(Event::Stop).await?;
        task.await?
    })
    .await?
}

#[tokio::test]
async fn stop_on_take_precedes_queued_raises_even_with_a_full_queue() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::ReadOnly).await?;
    let (tx, mut rx) = mpsc::channel(2);
    let supervisor = Supervisor::default();
    let sink = Sink::Inbox(Default::default());
    let ledger = Ledger::new(Cap::default());
    link.handoff.after = Some(crate::handoff::Then::Stop);
    tx.try_send(Event::SetMode(Mode::Auto))?;
    tx.try_send(Event::Stop)?;
    link.on_relay(
        RelayMessage::HandoffTaken { guest: alex() },
        &tx,
        &sink,
        &supervisor,
        &ledger,
    )
    .await?;
    link.serve(&mut rx, &tx, &sink, &supervisor, &ledger)
        .await?;
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    Ok(())
}

#[tokio::test]
async fn an_offer_blocks_relay_input_still_waiting_for_approval() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::Ask).await?;
    let (local, mut questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, mut rx) = mpsc::channel(8);
    let inbox = crate::inbox::Inbox::default();
    let input = RelayMessage::Input {
        request_id: 3,
        input: prompt("continue"),
        guest: Some(alex()),
    };
    link.on_relay(
        input,
        &tx,
        &Sink::Inbox(inbox.clone()),
        &supervisor,
        &Ledger::new(Cap::default()),
    )
    .await?;
    let question = questions.recv().await.context("missing input question")?;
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
    assert!(question.reply.send(Answer::Once).is_ok());
    assert_eq!(outcome(&mut rx).await, Some(Outcome::Denied));
    assert!(inbox.take().is_empty());
    Ok(())
}
