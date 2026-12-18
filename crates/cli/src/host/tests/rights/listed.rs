//! A guest the relay dropped without the host hearing it leave (its
//! notice lost to a full queue) is forgotten at the next guest list, so
//! ids never pile up until later guests share one count.

use super::*;

fn status(guest: Guest) -> GuestStatus {
    GuestStatus {
        guest,
        joined_secs: 1,
        idle_secs: 1,
    }
}

#[tokio::test]
async fn guests_missing_from_a_list_are_forgotten() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::Auto).await?;
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let ledger = Ledger::new(Cap::default());
    let now = Instant::now();
    link.rights.request(Some(&alex()), now).ok();
    link.rights.request(Some(&bo()), now).ok();
    let (reply, listed) = oneshot::channel();
    link.on_event(Event::ListGuests(reply), &events_tx, &sink, &supervisor)
        .await?;
    // Joined after the list was asked: not on it, and still counted.
    let late = Guest {
        id: "g3".into(),
        ..bo()
    };
    link.rights.request(Some(&late), now).ok();
    let guests = RelayMessage::Guests {
        guests: vec![status(bo())],
    };
    link.on_relay(guests, &events_tx, &sink, &supervisor, &ledger)
        .await?;
    assert_eq!(listed.await?.len(), 1);
    assert_eq!(link.rights.counted(), ["g2", "g3"]);
    Ok(())
}

#[tokio::test]
async fn share_guests_and_share_audit_keep_tailnet_nodes_private() -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    link.pair = None;
    let Conn::Local {
        session, hosted, ..
    } = &link.conn
    else {
        bail!("expected local session")
    };
    let invite = hosted
        .first()
        .context("missing invite")?
        .on_node(&"nA".parse().map_err(anyhow::Error::msg)?, "private-laptop");
    let origin = invite.origin().context("missing node label")?.to_owned();
    let session = session.clone();
    let replacement = hosted
        .first()
        .context("missing invite")?
        .on_node(&"nA".parse().map_err(anyhow::Error::msg)?, "private-laptop");
    let guest = session.invited(invite.clone());
    guest.mcp(br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"clientInfo":{"name":"codex"}}}"#).await;
    guest
        .mcp(br#"{"jsonrpc":"2.0","method":"tools/call","id":2,"params":{"name":"session_info"}}"#)
        .await;

    let rights = link.rights.clone();
    let audit = link.audit.clone();
    let ledger = Ledger::new(Cap::default());
    ledger.set_measures(crate::usage::Measures::TOKENS_AND_COST);
    let (tx, rx) = mpsc::channel(8);
    let (local, _questions, mut notes, _live) = crate::surface::tests::live_channel();
    // A channel with no private display still receives every broadcast.
    let (public, _asked, mut broadcasts, live) = crate::surface::tests::live_channel();
    live.store(false, std::sync::atomic::Ordering::Relaxed);
    let supervisor = Supervisor::new(vec![local, public]);
    let dir = crate::approve::private_dir()?;
    let recorder = Recorder::create(
        &Store::at(dir.clone()),
        "test",
        View::Screen,
        TermSize { cols: 80, rows: 24 },
    )
    .await?;
    let path = recorder.path().to_owned();
    link.recorder = Some(recorder);
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(crate::inbox::Inbox::default()),
        supervisor.clone(),
        ledger.clone(),
    ));
    let list = guests::list(&tx).await.map_err(anyhow::Error::msg)?;
    let guests = crate::rights::tools::describe_list(&list, &rights, Some(&ledger));
    let share = crate::rights::tools::Share {
        events: &tx,
        rights: &rights,
        supervisor: &supervisor,
    };
    let mode = crate::rights::tools::guest_mode(
        &share,
        serde_json::from_value(serde_json::json!({"guest": "g2", "mode": "read-only"}))?,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let cap = crate::usage::tool::set_cap(
        &share,
        &ledger,
        &serde_json::json!({"guest": "g2", "max_tokens": 1000}),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    session.replace_connection(&invite);
    let next = session.invited(replacement);
    next.mcp(br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"clientInfo":{"name":"codex"}}}"#).await;
    let kicked = guests::kick(&tx, &rights, "g3")
        .await
        .map_err(anyhow::Error::msg)?;
    tx.send(Event::Stop).await?;
    task.await??;
    let notes: Vec<_> = std::iter::from_fn(|| notes.try_recv().ok()).collect();
    let public: Vec<_> = std::iter::from_fn(|| broadcasts.try_recv().ok()).collect();
    let recorded = std::fs::read_to_string(path)?;
    std::fs::remove_dir_all(dir)?;
    let tag = origin
        .split_whitespace()
        .nth(1)
        .context("missing node hash")?;
    let clean = |text: &str| !text.contains("private-laptop") && !text.contains(tag);
    for note in &public {
        assert!(clean(&note.text), "public note: {}", note.text);
    }
    assert!(clean(&recorded), "{recorded}");
    for event in [
        "joined",
        "replaced by a new pairing connection",
        "now has mode",
    ] {
        assert!(
            public
                .iter()
                .any(|n| n.text.contains("codex") && n.text.contains(event)),
            "{event}"
        );
        assert!(
            recorded
                .lines()
                .any(|line| line.contains("codex") && line.contains(event)),
            "{recorded}"
        );
    }
    let private: Vec<_> = notes
        .iter()
        .filter(|n| !clean(&n.text))
        .map(|n| (n.from_guest, n.text.clone()))
        .collect();
    assert_eq!(
        private,
        ["g2", "g3"].map(|id| (true, format!("{id} joined from {origin}")))
    );
    assert!(
        notes
            .iter()
            .filter(|n| clean(&n.text))
            .map(|n| &n.text)
            .eq(public.iter().map(|n| &n.text))
    );
    let report = audit.report();
    for text in [&guests, &report, &mode, &cap, &kicked] {
        assert!(clean(text), "{text}");
        assert!(text.contains("codex"), "{text}");
    }
    assert!(guests.contains("codex (codex, id g2)"), "{guests}");
    assert!(report.contains("session_info"), "{report}");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn private_join_survives_a_full_display() -> anyhow::Result<()> {
    recover_private_join(false).await
}

#[tokio::test(start_paused = true)]
async fn private_join_survives_a_full_relay_queue_and_late_display() -> anyhow::Result<()> {
    recover_private_join(true).await
}

async fn recover_private_join(late: bool) -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    link.pair = None;
    let Conn::Local {
        session,
        hosted,
        from_guests,
    } = &mut link.conn
    else {
        bail!("expected local session")
    };
    let invite = hosted
        .first()
        .context("missing invite")?
        .on_node(&"nA".parse().map_err(anyhow::Error::msg)?, "private-laptop");
    let origin = invite.origin().context("missing node")?.to_owned();
    let session = session.clone();
    let (local, _questions, mut notes, live) = crate::surface::tests::live_channel();
    if late {
        live.store(false, std::sync::atomic::Ordering::Relaxed);
        for _ in 0..from_guests.capacity() {
            session.apply(HostMessage::ListGuests);
        }
        assert_eq!(from_guests.capacity(), 0);
    } else {
        for _ in 0..notes.capacity() {
            local.show("busy");
        }
        assert_eq!(notes.capacity(), 0);
    }
    let guest = session.invited(invite.clone());
    let response = guest
        .mcp(br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#)
        .await;
    assert!(response.is_some());
    if late {
        session.replace_connection(&invite);
        while from_guests.try_recv().is_ok() {}
    }
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(crate::inbox::Inbox::default()),
        Supervisor::new(vec![local]),
        Ledger::new(Cap::default()),
    ));
    // The first list is a barrier while the private display is unavailable.
    let list = guests::list(&tx).await.map_err(anyhow::Error::msg)?;
    assert_eq!(list.iter().any(|s| s.guest.id == "g2"), !late);
    while let Ok(note) = notes.try_recv() {
        assert!(!note.text.contains("private-laptop"));
    }
    live.store(true, std::sync::atomic::Ordering::Relaxed);
    // An otherwise idle share must also catch up when the pane opens.
    let shown = tokio::time::timeout(Duration::from_secs(3), notes.recv()).await;
    guests::list(&tx).await.map_err(anyhow::Error::msg)?;
    tx.send(Event::Stop).await?;
    task.await??;
    let note = shown
        .context("missing private join")?
        .context("display closed")?;
    assert!(note.from_guest);
    assert_eq!(note.text, format!("g2 joined from {origin}"));
    assert!(std::iter::from_fn(|| notes.try_recv().ok()).all(|note| !note.text.contains(&origin)));
    Ok(())
}
