use super::*;
use duet_protocol::identity::{Ceiling, InviteId};

const INIT: &[u8] = br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#;

async fn wait_for_note(notes: &mut mpsc::Receiver<Note>, text: &str) -> anyhow::Result<()> {
    while let Some(note) = notes.recv().await {
        if note.text.contains(text) {
            return Ok(());
        }
    }
    bail!("missing note containing {text}")
}

#[tokio::test]
async fn pairing_reasks_after_stale_yes_but_deny_is_final() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (link, _first) = local_pair().await?;
        let rights = link.rights.clone();
        let invite = rights.invite("g1").context("missing invite")?;
        let Conn::Local { session, .. } = &link.conn else {
            bail!("expected local session")
        };
        let session = session.clone();
        let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(link.run(
            rx,
            tx.clone(),
            Sink::Inbox(crate::inbox::Inbox::default()),
            Supervisor::new(vec![local]),
            Ledger::new(Cap::default()),
        ));
        let question = questions.recv().await.context("missing initial question")?;
        session.revoke(&invite);
        assert!(question.reply.send(Answer::Once).is_ok());
        wait_for_note(&mut notes, "invite unavailable").await?;

        wait_for_note(&mut notes, "ask again").await?;
        let other = session.invited(rights.register(InviteId(2), Ceiling(Mode::Auto)));
        other.mcp(INIT).await;
        wait_for_note(&mut notes, "joined").await?;
        assert!(questions.try_recv().is_err(), "asked for another invite");

        // Simulate a fresh live binding for the same invite id.
        let replacement = rights.register(invite.id, Ceiling(Mode::Auto));
        let next = session.invited(replacement.clone());
        next.mcp(INIT).await;
        wait_for_note(&mut notes, "joined").await?;
        assert_eq!(
            rights.mode_of(
                Some(&Guest {
                    id: "g3".into(),
                    ..alex()
                }),
                crate::clock::now()
            ),
            Mode::ReadOnly
        );
        let retry = questions.try_recv().context("stale yes consumed pairing")?;
        assert!(retry.reply.send(Answer::Deny).is_ok());
        wait_for_note(&mut notes, "not approved").await?;
        let last = session.invited(replacement);
        last.mcp(INIT).await;
        wait_for_note(&mut notes, "joined").await?;
        assert!(questions.try_recv().is_err(), "denial must be final");
        tx.send(Event::Stop).await?;
        task.await?
    })
    .await?
}

#[tokio::test]
async fn pairing_survives_refused_manual_grant() -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    let (local, mut questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, _rx) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    link.on_relay(
        RelayMessage::GuestChanged {
            guest: alex(),
            change: GuestChange::Joined,
        },
        &tx,
        &sink,
        &supervisor,
        &Ledger::new(Cap::default()),
    )
    .await?;
    let question = questions.try_recv()?;
    let grant = Grant::requested(alex(), link.rights.invite("g1"), Mode::Bypass);
    let (reply, result) = oneshot::channel();
    link.on_event(
        Event::GuestMode(grant, Some(reply)),
        &tx,
        &sink,
        &supervisor,
    )
    .await?;
    assert!(
        result
            .await?
            .is_err_and(|reason| reason.contains("above invite ceiling"))
    );
    assert!(
        question.reply.send(Answer::Once).is_ok(),
        "refusal withdrew pairing"
    );
    Ok(())
}

#[tokio::test]
async fn pairing_rechecks_late_yes_before_leave_arrives() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), missing_leave(true)).await?
}

#[tokio::test]
async fn pairing_replaces_orphaned_question_on_join() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), missing_leave(false)).await?
}

async fn missing_leave(answer_first: bool) -> anyhow::Result<()> {
    let (mut link, first) = local_pair().await?;
    let rights = link.rights.clone();
    let invite = rights.invite("g1").context("missing invite")?;
    let Conn::Local { session, .. } = &link.conn else {
        bail!("expected local session")
    };
    let session = session.clone();
    let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, rx) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let ledger = Ledger::new(Cap::default());
    while let Some(message) = link.conn.recv().await {
        if matches!(
            message,
            RelayMessage::GuestChanged {
                change: GuestChange::Joined,
                ..
            }
        ) {
            link.on_relay(message, &tx, &sink, &supervisor, &ledger)
                .await?;
            break;
        }
    }
    let stale = questions.try_recv()?;
    wait_for_note(&mut notes, "joined").await?;
    drop(first);
    // The relay can lose this notification when its queue is full.
    while let Some(message) = link.conn.recv().await {
        if matches!(
            message,
            RelayMessage::GuestChanged {
                change: GuestChange::Left,
                ..
            }
        ) {
            break;
        }
    }
    let task = tokio::spawn(link.run(rx, tx.clone(), sink, supervisor, ledger));
    if answer_first {
        assert!(stale.reply.send(Answer::Once).is_ok());
        let result = notes.recv().await.context("missing grant outcome")?;
        assert!(
            result.text.contains("invite unavailable"),
            "{}",
            result.text
        );
    }
    let next = session.invited(invite);
    next.mcp(INIT).await;
    wait_for_note(&mut notes, "joined").await?;
    assert_eq!(
        rights.mode_of(Some(&bo()), crate::clock::now()),
        Mode::ReadOnly
    );
    let fresh = questions
        .try_recv()
        .context("disconnected guest blocked retry")?;
    assert!(fresh.reply.send(Answer::Once).is_ok());
    wait_for_note(&mut notes, "now has mode auto").await?;
    assert_eq!(rights.mode_of(Some(&bo()), crate::clock::now()), Mode::Auto);
    tx.send(Event::Stop).await?;
    task.await?
}

#[tokio::test]
async fn withdrawal_reasks_pairing_without_a_reconnect() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), resume_pairing(true)).await?
}

#[tokio::test]
async fn refused_offer_reasks_pairing_without_a_reconnect() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), resume_pairing(false)).await?
}

async fn resume_pairing(withdraw: bool) -> anyhow::Result<()> {
    let (link, _connection) = local_pair().await?;
    let rights = link.rights.clone();
    let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(link.run(
        rx,
        tx.clone(),
        Sink::Inbox(Default::default()),
        Supervisor::new(vec![local]),
        Ledger::new(Cap::default()),
    ));
    let original = questions.recv().await.context("missing initial question")?;
    let (kept, result) = oneshot::channel();
    let mut package = Box::<duet_protocol::handoff::Package>::default();
    if !withdraw {
        package.note = "n".repeat(10_000);
    }
    tx.send(Event::Handoff(handoff::Ask::Offer {
        guest: None,
        package,
        then: Default::default(),
        kept,
    }))
    .await?;
    assert_eq!(result.await?, withdraw);
    assert!(original.reply.is_closed());
    if withdraw {
        assert!(questions.try_recv().is_err());
        let (reply, withdrawn) = oneshot::channel();
        tx.send(Event::Handoff(handoff::Ask::Withdraw(reply)))
            .await?;
        withdrawn.await?;
    }
    assert_eq!(
        rights.mode_of(Some(&alex()), Instant::now()),
        Mode::ReadOnly
    );
    let fresh = questions
        .try_recv()
        .context("offer ended without reasking pairing")?;
    assert!(fresh.reply.send(Answer::Once).is_ok());
    wait_for_note(&mut notes, "now has mode auto").await?;
    assert_eq!(rights.mode_of(Some(&alex()), Instant::now()), Mode::Auto);
    tx.send(Event::Stop).await?;
    task.await?
}

#[tokio::test]
async fn withdrawal_after_stop_on_take_does_not_reask_pairing() -> anyhow::Result<()> {
    paused_question(Paused::Taken).await
}

#[tokio::test]
async fn withdrawal_after_guest_leaves_does_not_reask_pairing() -> anyhow::Result<()> {
    paused_question(Paused::Left).await
}

#[tokio::test]
async fn refusing_a_replacement_does_not_reask_while_the_first_offer_is_kept() -> anyhow::Result<()>
{
    paused_question(Paused::Kept).await
}

enum Paused {
    Taken,
    Left,
    Kept,
}

async fn paused_question(case: Paused) -> anyhow::Result<()> {
    let (mut link, connection) = local_pair().await?;
    let (local, mut questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, _rx) = mpsc::channel(8);
    link.ask_pairing(&alex(), &supervisor);
    let original = questions.try_recv()?;
    let offer = |package, kept| handoff::Ask::Offer {
        guest: None,
        package,
        then: crate::handoff::Then::Stop,
        kept,
    };
    let (kept, result) = oneshot::channel();
    link.on_handoff(offer(Box::default(), kept), &tx, &supervisor)
        .await?;
    link.handoff_offered(true, &supervisor).await;
    assert!(result.await?);
    assert!(original.reply.is_closed());
    match case {
        Paused::Taken => link.took(alex(), &tx, &supervisor).await?,
        Paused::Left => drop(connection),
        Paused::Kept => {
            // A local refusal never reaches the relay, so the first offer stands.
            let mut package = Box::<duet_protocol::handoff::Package>::default();
            package.note.clone_from(&link.join_link);
            let (kept, result) = oneshot::channel();
            link.on_handoff(offer(package, kept), &tx, &supervisor)
                .await?;
            assert!(!result.await?);
            assert!(questions.try_recv().is_err(), "earlier offer still active");
        },
    }
    let (reply, withdrawn) = oneshot::channel();
    link.on_handoff(handoff::Ask::Withdraw(reply), &tx, &supervisor)
        .await?;
    link.withdrawn(1, &supervisor).await;
    withdrawn.await?;
    assert_eq!(
        questions.try_recv().is_ok(),
        matches!(case, Paused::Kept),
        "unexpected pairing question state after withdrawal"
    );
    Ok(())
}
