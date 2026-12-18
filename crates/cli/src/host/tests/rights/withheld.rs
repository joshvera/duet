//! On a share with reviewers, the guests' join link never goes out in the
//! conversation reviewers read, whole or as its token alone.

use super::*;

const LINK: &str = "http://r.example/j/s1/0123456789abcdef0123456789abcdef";

async fn conversation_sent(reviewers: bool) -> anyhow::Result<String> {
    let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
    link.join_link = LINK.into();
    link.review_link = reviewers.then(|| "http://r.example/j/s1/reviewer-token".into());
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let text = format!(
        "agent: Paste this: Join my session: {LINK}\nMCP: {LINK}/mcp\n\
         wrapped: http://r.example/j/s1/\n0123456789abcdef0123456789abcdef"
    );
    link.on_event(
        Event::Conversation { text, idle: None },
        &events_tx,
        &sink,
        &supervisor,
    )
    .await?;
    let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
    messages
        .into_iter()
        .find_map(|message| match message {
            HostMessage::Conversation { text } => Some(text),
            _ => None,
        })
        .context("no conversation sent")
}

#[tokio::test]
async fn reviewers_never_read_the_guest_link() -> anyhow::Result<()> {
    let text = conversation_sent(true).await?;
    assert!(!text.contains("0123456789abcdef0123456789abcdef"), "{text}");
    assert!(text.contains("[guest link withheld]"), "{text}");
    // Without reviewers only guests read it, and they hold the link.
    let text = conversation_sent(false).await?;
    assert!(text.contains(LINK), "{text}");
    Ok(())
}

/// What reaches the relay's screen of `shown`, written to the shared
/// terminal in `chunks` of this many bytes.
async fn screen_sent(reviewers: bool, shown: &str, chunks: usize) -> anyhow::Result<String> {
    let (mut link, _sent) = fake_link(Mode::ReadOnly).await?;
    link.join_link = LINK.into();
    link.review_link = reviewers.then(|| "http://r.example/j/s1/reviewer-token".into());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (screen_tx, mut screen) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Binary(bytes) = message {
                let _ = screen_tx.send(bytes.to_vec());
            }
        }
    });
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/host")).await?;
    link.conn = Conn::Relay(Box::new(socket));
    let supervisor = Supervisor::default();
    let (events_tx, _events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());
    let mut got = Vec::new();
    for chunk in shown.as_bytes().chunks(chunks) {
        link.on_event(
            Event::Output(chunk.to_vec()),
            &events_tx,
            &sink,
            &supervisor,
        )
        .await?;
        let bytes = tokio::time::timeout(Duration::from_secs(5), screen.recv())
            .await?
            .context("no output sent")?;
        got.extend(bytes);
    }
    Ok(String::from_utf8(got)?)
}

/// The person (or the agent) shows the guests' block in the shared
/// terminal: reviewers read the relay's screen, so it goes out withheld.
#[tokio::test]
async fn reviewers_never_read_the_guest_link_on_the_screen() -> anyhow::Result<()> {
    let token = "0123456789abcdef0123456789abcdef";
    let shown = format!("$ cat guest-link.txt\r\nJoin my session: \x1b[4m{LINK}\x1b[0m\r\n");
    for chunks in [shown.len(), 7] {
        let screen = screen_sent(true, &shown, chunks).await?;
        assert_eq!(screen.len(), shown.len(), "the layout stays");
        assert!(!screen.contains(&token[..8]), "{screen:?}");
        assert!(!screen.contains(&token[16..24]), "{screen:?}");
        assert!(screen.contains("\x1b[4m"), "{screen:?}");
    }
    // Without reviewers only guests read it, and they hold the link.
    let screen = screen_sent(false, &shown, shown.len()).await?;
    assert!(screen.contains(LINK), "{screen:?}");
    Ok(())
}

/// A message still being written, one character short of the link, or
/// the token broken over two lines: no part long enough to guess the
/// rest from goes out.
#[tokio::test]
async fn reviewers_never_read_part_of_the_guest_link() -> anyhow::Result<()> {
    let token = "0123456789abcdef0123456789abcdef";
    for text in [
        format!("agent: Join my session: {}", &LINK[..LINK.len() - 1]),
        format!("agent: token {}\n{}", &token[..16], &token[16..]),
    ] {
        let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
        link.join_link = LINK.into();
        link.review_link = Some("http://r.example/j/s1/reviewer-token".into());
        let supervisor = Supervisor::default();
        let (events_tx, _events) = mpsc::channel(8);
        let sink = Sink::Inbox(crate::inbox::Inbox::default());
        link.on_event(
            Event::Conversation { text, idle: None },
            &events_tx,
            &sink,
            &supervisor,
        )
        .await?;
        let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
        let sent = messages
            .into_iter()
            .find_map(|message| match message {
                HostMessage::Conversation { text } => Some(text),
                _ => None,
            })
            .context("no conversation sent")?;
        assert!(!sent.contains(&token[..8]), "{sent}");
        assert!(!sent.contains(&token[16..24]), "{sent}");
        assert!(sent.contains("[guest link withheld]"), "{sent}");
    }
    Ok(())
}

#[tokio::test]
async fn local_shares_mask_live_and_revoked_invites_in_shared_output() -> anyhow::Result<()> {
    for tailnet in [false, true] {
        let (mut link, _guest) = local_pair_via(tailnet).await?;
        assert_eq!(link.join_link.starts_with("duet+tailnet://"), tailnet);
        let (local, _questions, _notes, _live) = crate::surface::tests::live_channel();
        let supervisor = Supervisor::new(vec![local]);
        let (tx, mut rx) = mpsc::channel(8);
        let (reply, result) = oneshot::channel();
        link.invite_control(
            invites::Control::Issue("Bob".into(), None, Mode::ReadOnly, reply),
            &tx,
            &supervisor,
        );
        let Some(Event::Invite(completion)) = rx.recv().await else {
            bail!("no publication result")
        };
        link.invite_control(completion, &tx, &supervisor);
        result.await?.map_err(anyhow::Error::msg)?;
        let Conn::Local { hosted, .. } = &link.conn else {
            bail!("expected local")
        };
        let second = std::fs::read_to_string(hosted.files.values().next().context("file")?.path())?;
        link.revoke_invite("i2")?;
        let size = TermSize { cols: 80, rows: 24 };
        let dir = std::env::temp_dir().join(format!("duet-mask-{}", std::process::id()));
        let recorder =
            Recorder::create(&Store::at(dir.clone()), "test", View::Screen, size).await?;
        let path = recorder.path().to_owned();
        link.recorder = Some(recorder);
        let sink = Sink::Inbox(crate::inbox::Inbox::default());
        let mut secrets = Vec::new();
        for invite in [link.join_link.clone(), second] {
            let secret = invite.split_once('#').context("fragment")?.1;
            secrets.push(secret.to_owned());
            let text = format!("visible {invite} {}\n{}", &secret[..16], &secret[16..]);
            for chunk in text.as_bytes().chunks(5) {
                link.on_event(Event::Output(chunk.to_vec()), &tx, &sink, &supervisor)
                    .await?;
            }
            link.on_event(Event::Recorded(invite), &tx, &sink, &supervisor)
                .await?;
            link.on_event(
                Event::Conversation { text, idle: None },
                &tx,
                &sink,
                &supervisor,
            )
            .await?;
            assert!(
                link.handoff.conversation == "visible [guest link withheld] [guest link withheld]"
            );
        }
        link.finish_recording(None, &supervisor).await;
        let recorded = std::fs::read_to_string(path)?;
        std::fs::remove_dir_all(dir)?;
        assert!(!recorded.contains("duet+sheprd://"));
        assert!(!recorded.contains("duet+tailnet://"));
        // Cast events split the token across records. Check the replayed output.
        let mut screen = String::new();
        for line in recorded.lines().skip(1) {
            let (_, kind, data): (f64, String, String) = serde_json::from_str(line)?;
            if kind == "o" {
                screen.push_str(&data);
            }
        }
        assert!(screen.contains("visible") && screen.contains("*****"));
        for secret in secrets {
            assert!(
                !secret
                    .as_bytes()
                    .windows(8)
                    .any(|run| screen.as_bytes().windows(8).any(|shown| shown == run))
            );
            assert!(!recorded.contains(&secret));
        }
    }
    Ok(())
}

#[tokio::test]
async fn revoking_i1_removes_its_private_file_before_share_end() -> anyhow::Result<()> {
    let (mut link, _guest) = local_pair().await?;
    let (local, _questions, mut notes, _live) = crate::surface::tests::live_channel();
    let file = crate::invite::OwnerFile::guest_block(&link.join_link)?;
    let path = file.path().to_owned();
    link.first_file(&Supervisor::new(vec![local]), &mut Some(file))?
        .await;
    assert!(notes.try_recv()?.text.contains(&path.display().to_string()));
    assert!(path.exists());
    link.revoke_invite("i1")?;
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn room_refuses_invite_before_queueing_a_post() -> anyhow::Result<()> {
    for tailnet in [false, true] {
        let (mut link, _guest) = local_pair_via(tailnet).await?;
        assert_eq!(link.join_link.starts_with("duet+tailnet://"), tailnet);
        let (local, _questions, _notes, _live) = crate::surface::tests::live_channel();
        let file = crate::invite::OwnerFile::guest_block(&link.join_link)?;
        link.first_file(&Supervisor::new(vec![local]), &mut Some(file))?
            .await;
        let (tx, mut rx) = mpsc::channel(8);
        let secret = link.join_link.split_once('#').context("fragment")?.1;
        for text in [
            link.join_link.clone(),
            format!("{} {}", &secret[..5], &secret[5..12]),
        ] {
            let args = serde_json::json!({"text":text});
            let post = crate::room::tool("share_room_post", &tx, &link.room, &args);
            tokio::select! {
                result = post => assert!(result.is_err_and(|reason| reason.contains("invite"))),
                _ = rx.recv() => panic!("credential queued for room"),
            }
            assert!(rx.try_recv().is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn handoff_refuses_invite_in_note_or_patch() -> anyhow::Result<()> {
    use duet_protocol::handoff::{GitState, Package};
    for tailnet in [false, true] {
        let (mut link, _guest) = local_pair_via(tailnet).await?;
        assert_eq!(link.join_link.starts_with("duet+tailnet://"), tailnet);
        for package in [
            // The handoff renderer hex-encodes a patch line ending in '<'.
            Package {
                git: Some(GitState {
                    committed: format!("+{} <\n", link.join_link),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Package {
                note: link.join_link.clone(),
                ..Default::default()
            },
            Package {
                git: Some(GitState {
                    uncommitted: format!("+{}\n", link.join_link),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ] {
            package.check()?;
            let (kept, mut result) = oneshot::channel();
            link.on_handoff(
                handoff::Ask::Offer {
                    guest: None,
                    package: Box::new(package),
                    then: Default::default(),
                    kept,
                },
                &mpsc::channel(1).0,
                &Supervisor::default(),
            )
            .await?;
            assert_eq!(result.try_recv(), Ok(false), "unsafe offer left the host");
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn issuance_timeout_removes_file_without_notifying() -> anyhow::Result<()> {
    let (mut link, _guest) = local_pair().await?;
    let (local, _questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![local]);
    let (tx, mut rx) = mpsc::channel(8);
    let Conn::Local { hosted, .. } = &mut link.conn else {
        bail!("expected local")
    };
    let (_listener, state) = watch::channel(None);
    hosted.add_listener(state);
    let (reply, mut result) = oneshot::channel();
    link.invite_control(
        invites::Control::Issue("Bob".into(), None, Mode::ReadOnly, reply),
        &tx,
        &supervisor,
    );
    let Conn::Local { hosted, .. } = &link.conn else {
        bail!("expected local")
    };
    let path = hosted
        .files
        .values()
        .next()
        .context("file")?
        .path()
        .to_owned();
    assert!(path.exists());
    let outcome = loop {
        tokio::select! {
            result = &mut result => break result?,
            Some(Event::Invite(command)) = rx.recv() => link.invite_control(command, &tx, &supervisor),
        }
    };
    assert!(outcome.is_err());
    assert!(notes.try_recv().is_err(), "announced before confirmation");
    assert!(!path.exists(), "unconfirmed invite file survived");
    let Conn::Local { hosted, .. } = &link.conn else {
        bail!("expected local")
    };
    assert!(!hosted.by_identity("i2").context("invite")?.live());
    Ok(())
}

#[tokio::test]
async fn issuance_checks_display_before_approval() -> anyhow::Result<()> {
    let (mut link, _guest) = local_pair().await?;
    let (local, mut questions, notes, _live) = crate::surface::tests::live_channel();
    drop(notes);
    let supervisor = Supervisor::new(vec![local]);
    let (tx, _rx) = mpsc::channel(8);
    let (reply, result) = oneshot::channel();
    link.invite_control(
        invites::Control::Ask("Bob".into(), None, reply),
        &tx,
        &supervisor,
    );
    tokio::select! {
        answer = result => assert!(answer?.is_err_and(|reason| reason.contains("display"))),
        _ = questions.recv() => panic!("asked without a private display"),
    }
    let Conn::Local { hosted, .. } = &link.conn else {
        bail!("expected local")
    };
    assert_eq!(hosted.issue("Bob".into())?.0.to_string(), "i2");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn issuance_revocation_distinguishes_disconnected_relays() -> anyhow::Result<()> {
    let (mut link, _guest) = local_pair().await?;
    let Conn::Local { hosted, .. } = &mut link.conn else {
        bail!("expected local")
    };
    let (_listener, state) = watch::channel(None);
    hosted.add_listener(state);
    let (tx, _rx) = mpsc::channel(8);
    let (reply, result) = oneshot::channel();
    link.invite_control(
        invites::Control::Revoke("i1".into(), reply),
        &tx,
        &Supervisor::default(),
    );
    let text = result.await?.map_err(anyhow::Error::msg)?;
    assert!(
        text.contains("locally") && text.contains("unconfirmed"),
        "{text}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn dialog_invite_survives_decline_or_timeout_and_skips_companion() -> anyhow::Result<()> {
    use crate::{
        elicit::Elicitation,
        mcp_peer::{Client, tests::pair},
    };
    use serde_json::json;

    let (mut link, _guest) = local_pair().await?;
    let (peer, _requests, mut client) = pair();
    peer.set_client(Client {
        elicitation_form: true,
        ..Client::default()
    });
    let (page, mut questions, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![Arc::new(Elicitation::with_timeout(
        peer,
        Duration::from_secs(110),
        false,
    ))])
    .with_companion(Some(page));
    // The first invite survives an unanswered dialog.
    let file = crate::invite::OwnerFile::guest_block(&link.join_link)?;
    let path = file.path().to_owned();
    let mut block = Some(file);
    let delivery = link.first_file(&supervisor, &mut block)?;
    assert!(block.is_none(), "tool reply retained the invite file");
    let receipt = tokio::spawn(delivery);
    let first = client.next().await?;
    let text = first["params"]["message"]
        .as_str()
        .context("no first dialog")?
        .replace('\n', "");
    assert!(text.contains("i1") && text.contains("Alice"));
    assert!(path.exists() && text.contains(&path.display().to_string()));
    assert!(!receipt.is_finished());
    let Conn::Local { hosted, .. } = &link.conn else {
        bail!("expected local")
    };
    assert!(hosted.first().context("missing first invite")?.live());
    receipt.await?;
    assert_eq!(client.next().await?["method"], "notifications/cancelled");
    assert!(path.exists() && hosted.first().context("missing first invite")?.live());

    for (name, end_share) in [("Bob", false), ("Carol", true)] {
        let (tx, mut rx) = mpsc::channel(8);
        let (reply, mut result) = oneshot::channel();
        link.invite_control(
            invites::Control::Issue(name.into(), None, Mode::ReadOnly, reply),
            &tx,
            &supervisor,
        );
        let message = loop {
            tokio::select! {
                answer = &mut result => panic!("replied before dialog: {answer:?}"),
                Some(Event::Invite(command)) = rx.recv() => link.invite_control(command, &tx, &supervisor),
                message = client.next() => break message?,
            }
        };
        let text = message["params"]["message"]
            .as_str()
            .context("no dialog")?
            .replace('\n', "");
        assert!(text.contains(name));
        if end_share {
            drop(link);
            assert!(result.await?.is_err(), "reported a dead invite as issued");
            assert_eq!(client.next().await?["method"], "notifications/cancelled");
            break;
        }
        assert!(text.contains("i2"));

        client
            .send(json!({"jsonrpc":"2.0","id":message["id"],"result":{"action":"decline"}}))
            .await?;
        let reply = result.await?.map_err(anyhow::Error::msg)?;
        let Conn::Local { hosted, .. } = &link.conn else {
            bail!("expected local")
        };
        let file = hosted
            .files
            .get(&duet_protocol::identity::InviteId(2))
            .context("missing file")?;
        assert!(file.path().exists() && text.contains(&file.path().display().to_string()));
        assert!(hosted.by_identity("i2").context("invite")?.live());
        assert!(!reply.contains("guest-link.txt"));
    }
    assert!(questions.try_recv().is_err() && notes.try_recv().is_err());
    Ok(())
}
