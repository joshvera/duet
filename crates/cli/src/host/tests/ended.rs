//! The end of a share: the host's own clock ends it at its TTL whatever
//! the relay does, and a guest request still waiting on the person is
//! withdrawn then, so a later yes delivers nothing.

use super::*;

/// A share in mode ask, running against a relay that never closes, with
/// one guest prompt waiting on the person's question.
struct Waiting {
    relay: WebSocketStream<TcpStream>,
    run: tokio::task::JoinHandle<anyhow::Result<()>>,
    events_tx: mpsc::Sender<Event>,
    notes: mpsc::Receiver<Note>,
    question: Question,
    inbox: crate::inbox::Inbox,
}

async fn waiting() -> anyhow::Result<Waiting> {
    let (link, mut relay) = fake_relay().await?;
    let (surface, mut asked, notes, _live) = crate::surface::tests::live_channel();
    let inbox = crate::inbox::Inbox::default();
    let (events_tx, events) = mpsc::channel(8);
    let run = tokio::spawn(link.run(
        events,
        events_tx.clone(),
        Sink::Inbox(inbox.clone()),
        Supervisor::new(vec![surface]),
        Ledger::new(Cap::default()),
    ));
    events_tx.send(Event::SetMode(Mode::Ask)).await?;
    let input = RelayMessage::Input {
        request_id: 1,
        input: prompt("run it"),
        guest: Some(alex()),
    };
    relay
        .send(Message::Text(serde_json::to_string(&input)?.into()))
        .await?;
    let question = tokio::time::timeout(Duration::from_secs(5), asked.recv())
        .await?
        .context("the prompt was not asked")?;
    Ok(Waiting {
        relay,
        run,
        events_tx,
        notes,
        question,
        inbox,
    })
}

/// The question is withdrawn once the share ended, and a yes after it
/// delivers nothing.
async fn withdrawn(question: Question, inbox: &crate::inbox::Inbox) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !question.reply.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the question stayed open after the share ended")?;
    let _ = question.reply.send(Answer::Once);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(inbox.len(), 0, "a yes after the end delivered the prompt");
    Ok(())
}

/// Past its TTL by the host's clock the link ends, tells the person, and
/// withdraws the waiting question, though the relay never closed.
#[tokio::test]
async fn the_host_ends_a_share_at_its_ttl() -> anyhow::Result<()> {
    let Waiting {
        relay,
        run,
        mut notes,
        question,
        inbox,
        ..
    } = waiting().await?;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60 * 60 + 1)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .context("the link outlived its TTL")???;
    let mut told = Vec::new();
    while let Ok(note) = notes.try_recv() {
        told.push(note.text);
    }
    assert!(told.iter().any(|text| text == EXPIRED), "{told:?}");
    withdrawn(question, &inbox).await?;
    drop(relay);
    Ok(())
}

/// Time the machine sleeps counts against the TTL: a share whose machine
/// slept past its end is over within a moment of waking, not after the
/// awake time it had left (`crate::clock`).
#[tokio::test]
async fn a_share_gains_no_time_while_the_machine_sleeps() -> anyhow::Result<()> {
    let Waiting {
        relay,
        run,
        mut notes,
        question,
        inbox,
        ..
    } = waiting().await?;
    tokio::time::pause();
    // Ten minutes into the hour, the lid closes for an hour.
    tokio::time::advance(Duration::from_secs(10 * 60)).await;
    assert!(!run.is_finished(), "ended before its TTL");
    crate::clock::tests::suspend(Duration::from_secs(60 * 60));
    tokio::time::advance(2 * crate::clock::RECHECK).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .context("the share kept the time it had left before the sleep")???;
    let mut told = Vec::new();
    while let Ok(note) = notes.try_recv() {
        told.push(note.text);
    }
    assert!(told.iter().any(|text| text == EXPIRED), "{told:?}");
    withdrawn(question, &inbox).await?;
    drop(relay);
    Ok(())
}

/// Ending the share (`share_stop`, `r end share`) withdraws the question
/// too.
#[tokio::test]
async fn ending_a_share_withdraws_its_questions() -> anyhow::Result<()> {
    let Waiting {
        relay,
        run,
        events_tx,
        question,
        inbox,
        ..
    } = waiting().await?;
    events_tx.send(Event::Stop).await?;
    tokio::time::timeout(Duration::from_secs(5), run).await???;
    withdrawn(question, &inbox).await?;
    drop(relay);
    Ok(())
}

/// A guest prompt waiting in Sheprd's own dialog when the share ends:
/// Sheprd cannot be told to withdraw it, so duet stops waiting at once,
/// answers the guest no, tells the person to deny it in Sheprd, and a yes
/// there later is not reported as delivered.
#[tokio::test]
async fn a_prompt_in_sheprds_dialog_is_given_up_when_the_share_ends() -> anyhow::Result<()> {
    let (chat, commands) = crate::sheprd::fake_chat_after(None, Duration::from_millis(1_500))?;
    let (surface, _asked, mut notes, _live) = crate::surface::tests::live_channel();
    let (events, mut reported) = mpsc::channel(4);
    let link = watch::Sender::new(false);
    let route = Route {
        sink: Sink::Sheprd(chat),
        events,
        supervisor: Supervisor::new(vec![surface]),
        kicked: Kicked::default(),
        ledger: Ledger::new(Cap::default()),
        ended: Ended::of(&link),
    };
    let running = tokio::spawn(route.run(
        1,
        Decision::AskSupervisor,
        Some(alex()),
        prompt("deploy to production"),
    ));
    // Sheprd has it, and asks the person.
    tokio::task::spawn_blocking(move || commands.recv_timeout(Duration::from_secs(5)))
        .await?
        .context("never sent to Sheprd")?;
    // The share ends, as `Link::run` ends it.
    let _ = link.send(true);
    tokio::time::timeout(Duration::from_millis(500), running)
        .await
        .context("still waiting on Sheprd after the share ended")??;
    let Some(Event::Done { outcome, .. }) = reported.recv().await else {
        bail!("no outcome");
    };
    assert_eq!(outcome, Outcome::Denied);
    let mut told = Vec::new();
    while let Ok(note) = notes.try_recv() {
        told.push(note.text);
    }
    assert!(
        told.iter()
            .any(|text| text.contains("still waits in Sheprd: deny it there")),
        "{told:?}"
    );
    // The person allows it in Sheprd after all: duet reports nothing more.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(reported.try_recv().is_err(), "a late yes was reported");
    Ok(())
}

#[tokio::test]
async fn revoking_an_invite_withdraws_a_pending_input_question() -> anyhow::Result<()> {
    let opened = duet_relay::local::open(
        Mode::Ask,
        Duration::from_secs(60),
        TermSize { cols: 80, rows: 24 },
        "test",
        View::Screen,
    );
    let session = opened.session;
    let rights = Rights::local(Mode::Ask, session.clone());
    let invite = rights.register(
        duet_protocol::identity::InviteId(1),
        duet_protocol::identity::Ceiling(Mode::Auto),
    );
    let guest = session.invited(invite.clone());
    guest
        .mcp(br#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{}}"#)
        .await;
    let (surface, mut questions, _notes, _live) = crate::surface::tests::live_channel();
    let inbox = crate::inbox::Inbox::default();
    let (events, mut rx) = mpsc::channel(4);
    let route = Route {
        events,
        sink: Sink::Inbox(inbox.clone()),
        supervisor: Supervisor::new(vec![surface]),
        ledger: Ledger::new(Cap::default()),
        kicked: Kicked::default(),
        ended: Ended::default().for_guest(&rights, Some(&alex())),
    };
    route.spawn(3, Decision::AskSupervisor, Some(alex()), prompt("pending"));
    let mut q = tokio::time::timeout(Duration::from_secs(3), questions.recv())
        .await?
        .context("no approval")?;
    session.revoke(&invite);
    tokio::time::timeout(Duration::from_secs(3), q.reply.closed()).await?;
    assert!(q.reply.send(Answer::Once).is_err());
    assert!(matches!(
        rx.recv().await,
        Some(Event::Done {
            outcome: Outcome::Denied,
            ..
        })
    ));
    assert_eq!(inbox.len(), 0);
    Ok(())
}
