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

/// Deliver the first `Joined` the relay sends, outside `run`, so the
/// pairing grant is still pending afterwards.
async fn deliver_join(link: &mut Link, supervisor: &Supervisor) -> anyhow::Result<()> {
    let (tx, _rx) = mpsc::channel(8);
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
            return link
                .on_relay(message, &tx, &sink, supervisor, &ledger)
                .await;
        }
    }
    bail!("the relay never said the guest joined")
}

#[tokio::test]
async fn pairing_grants_auto_on_join_and_never_asks() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (link, _first) = local_pair().await?;
        let rights = link.rights.clone();
        let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(link.run(
            rx,
            tx.clone(),
            Sink::Inbox(crate::inbox::Inbox::default()),
            Supervisor::new(vec![local]),
            Ledger::new(Cap::default()),
        ));
        wait_for_note(&mut notes, "now has mode auto").await?;
        assert_eq!(rights.mode_of(Some(&alex()), Instant::now()), Mode::Auto);
        assert_eq!(rights.share_mode(), Mode::ReadOnly);
        assert!(questions.try_recv().is_err(), "pairing asked a question");
        tx.send(Event::Stop).await?;
        task.await?
    })
    .await?
}

#[tokio::test]
async fn pairing_survives_refused_manual_grant() -> anyhow::Result<()> {
    let (mut link, _first) = local_pair().await?;
    let (local, _questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    deliver_join(&mut link, &supervisor).await?;
    anyhow::ensure!(link.pairing.is_some(), "no pending pairing grant");
    let (tx, _rx) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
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
    assert!(link.pairing.is_some(), "refusal withdrew pairing");
    Ok(())
}

/// A grant left over for a connection whose leave never arrived fails,
/// and the invite's next connection gets auto; another invite does not.
#[tokio::test]
async fn pairing_regrants_the_pair_invite_after_a_stale_grant() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut link, first) = local_pair().await?;
        let rights = link.rights.clone();
        let invite = rights.invite("g1").context("missing invite")?;
        let Conn::Local { session, .. } = &link.conn else {
            bail!("expected local session")
        };
        let session = session.clone();
        let (local, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
        let supervisor = Supervisor::new(vec![local]);
        deliver_join(&mut link, &supervisor).await?;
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
        let (tx, rx) = mpsc::channel(8);
        let sink = Sink::Inbox(crate::inbox::Inbox::default());
        let task = tokio::spawn(link.run(
            rx,
            tx.clone(),
            sink,
            supervisor,
            Ledger::new(Cap::default()),
        ));
        wait_for_note(&mut notes, "invite unavailable").await?;
        wait_for_note(&mut notes, "grants it again").await?;

        let other = session.invited(rights.register(InviteId(2), Ceiling(Mode::Auto)));
        other.mcp(INIT).await;
        wait_for_note(&mut notes, "joined").await?;
        assert_eq!(
            rights.mode_of(Some(&bo()), crate::clock::now()),
            Mode::ReadOnly,
            "another invite got the pairing grant"
        );

        let next = session.invited(invite);
        next.mcp(INIT).await;
        wait_for_note(&mut notes, "now has mode auto").await?;
        assert!(questions.try_recv().is_err(), "pairing asked a question");
        tx.send(Event::Stop).await?;
        task.await?
    })
    .await?
}

#[tokio::test]
async fn withdrawal_resumes_a_paused_pairing_grant() -> anyhow::Result<()> {
    resume_pairing(true).await
}

#[tokio::test]
async fn refused_offer_resumes_a_paused_pairing_grant() -> anyhow::Result<()> {
    resume_pairing(false).await
}

async fn resume_pairing(withdraw: bool) -> anyhow::Result<()> {
    let (mut link, _connection) = local_pair().await?;
    let (local, _questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, _rx) = mpsc::channel(8);
    link.admit_pairing(&alex(), &supervisor);
    let mut package = Box::<duet_protocol::handoff::Package>::default();
    if !withdraw {
        // An offer quoting the join link is refused locally.
        package.note.clone_from(&link.join_link);
    }
    let (kept, result) = oneshot::channel();
    link.on_handoff(
        handoff::Ask::Offer {
            guest: None,
            package,
            then: Default::default(),
            kept,
        },
        &tx,
        &supervisor,
    )
    .await?;
    if withdraw {
        link.handoff_offered(true, &supervisor).await;
        assert!(result.await?);
        assert!(link.pairing.is_none(), "grant applied during the offer");
        let (reply, withdrawn) = oneshot::channel();
        link.on_handoff(handoff::Ask::Withdraw(reply), &tx, &supervisor)
            .await?;
        link.withdrawn(1, &supervisor).await;
        withdrawn.await?;
    } else {
        assert!(!result.await?);
    }
    assert!(
        link.pairing
            .as_ref()
            .is_some_and(|p| p.guest.id == alex().id),
        "offer ended without resuming the pairing grant"
    );
    Ok(())
}

#[tokio::test]
async fn withdrawal_after_stop_on_take_does_not_resume_pairing() -> anyhow::Result<()> {
    paused_grant(Paused::Taken).await
}

#[tokio::test]
async fn withdrawal_after_guest_leaves_does_not_resume_pairing() -> anyhow::Result<()> {
    paused_grant(Paused::Left).await
}

#[tokio::test]
async fn refusing_a_replacement_does_not_resume_while_the_first_offer_is_kept() -> anyhow::Result<()>
{
    paused_grant(Paused::Kept).await
}

enum Paused {
    Taken,
    Left,
    Kept,
}

async fn paused_grant(case: Paused) -> anyhow::Result<()> {
    let (mut link, connection) = local_pair().await?;
    let (local, _questions, _notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, _rx) = mpsc::channel(8);
    link.admit_pairing(&alex(), &supervisor);
    anyhow::ensure!(link.pairing.is_some(), "no pending pairing grant");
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
    assert!(
        link.pairing.is_none(),
        "grant still pending during the offer"
    );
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
            assert!(link.pairing.is_none(), "earlier offer still active");
        },
    }
    let (reply, withdrawn) = oneshot::channel();
    link.on_handoff(handoff::Ask::Withdraw(reply), &tx, &supervisor)
        .await?;
    link.withdrawn(1, &supervisor).await;
    withdrawn.await?;
    assert_eq!(
        link.pairing.is_some(),
        matches!(case, Paused::Kept),
        "unexpected pairing grant state after withdrawal"
    );
    Ok(())
}
