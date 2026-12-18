use super::*;
use crate::e2e::{dial, keys};
use duet_protocol::wire::{TermSize, View};
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, duplex};

fn fixture(pair: bool, pin: Option<StableNodeId>) -> anyhow::Result<(Hosted, Invite)> {
    let opened = duet_relay::local::open(
        Mode::ReadOnly,
        Duration::from_secs(60),
        TermSize { cols: 80, rows: 24 },
        "test",
        View::Screen,
    );
    prepare_for(
        opened.session,
        Destination::Tailnet("100.64.1.2:9876".parse()?),
        Mode::ReadOnly,
        pair.then(|| "Alice".into()),
        pin,
    )
}

fn start(
    host: &mut Hosted,
    node: &str,
    healthy: impl Future<Output = bool> + Send + 'static,
) -> anyhow::Result<DuplexStream> {
    let (client, server) = duplex(65536);
    let peer = Peer {
        id: node.parse().map_err(anyhow::Error::msg)?,
        display: "same-name.example.".into(),
    };
    let share = host.share.clone();
    let permit = Arc::new(Semaphore::new(1)).try_acquire_owned()?;
    host.listeners.spawn(async move {
        let _ = direct_guest(
            server,
            &share,
            peer,
            permit,
            tokio::time::Instant::now() + HANDSHAKE,
            healthy,
        )
        .await;
    });
    Ok(client)
}

async fn connect(host: &mut Hosted, invite: &Invite, node: &str) -> anyhow::Result<dial::Dialed> {
    dial::direct(start(host, node, std::future::ready(true))?, invite).await
}

async fn initialize(guest: &mut dial::Dialed) -> anyhow::Result<()> {
    guest
        .io
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await?;
    let mut reply = String::new();
    BufReader::new(&mut guest.io).read_line(&mut reply).await?;
    assert!(
        serde_json::from_str::<serde_json::Value>(&reply)?
            .get("result")
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn wrong_host_wrong_invite_and_revocation_cannot_admit() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let mut wrong = invite.clone();
    wrong.fingerprint[0] ^= 1;
    assert!(
        connect(&mut host, &wrong, "nA")
            .await
            .err()
            .context("wrong host accepted")?
            .to_string()
            .contains("identity")
    );
    wrong = invite.clone();
    wrong.secret = crate::e2e::link::Secret::random()?;
    assert!(connect(&mut host, &wrong, "nA").await.is_err());
    let mut live = connect(&mut host, &invite, "nB").await?;
    initialize(&mut live).await?;
    host.revoke("i1")?;
    assert!(live.io.read_u8().await.is_err());
    assert!(connect(&mut host, &invite, "nB").await.is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_confirmed_connection_wins_under_contention() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let mut contender = |node: &str| {
        let gate = gate.clone();
        start(&mut host, node, async move {
            gate.wait().await;
            true
        })
    };
    let (a, b) = tokio::join!(
        dial::direct(contender("nA")?, &invite),
        dial::direct(contender("nB")?, &invite)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let (winner, loser) = if a.is_ok() {
        ("nA", "nB")
    } else {
        ("nB", "nA")
    };
    assert!(connect(&mut host, &invite, loser).await.is_err());
    let mut sibling = connect(&mut host, &invite, winner).await?;
    initialize(&mut sibling).await?;
    initialize(&mut a.or(b)?).await
}

#[tokio::test]
async fn only_the_pinned_node_replaces_a_pair() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(true, Some("nA".parse().map_err(anyhow::Error::msg)?))?;
    assert!(connect(&mut host, &invite, "nB").await.is_err());
    let mut old = connect(&mut host, &invite, "nA").await?;
    assert!(connect(&mut host, &invite, "nB").await.is_err());
    initialize(&mut old).await?;
    let mut new = connect(&mut host, &invite, "nA").await?;
    assert!(old.io.read_u8().await.is_err());
    initialize(&mut new).await?;
    let (_, other) = host.issue_pinned(
        "Bob".into(),
        Some("nB".parse().map_err(anyhow::Error::msg)?),
    )?;
    assert!(connect(&mut host, &other, "nA").await.is_err());
    initialize(&mut connect(&mut host, &other, "nB").await?).await
}

async fn relay_frame(from: &mut DuplexStream, to: &mut DuplexStream) -> anyhow::Result<Vec<u8>> {
    let bytes = frame::encode(&dial::read_frame(from).await?)?;
    to.write_all(&bytes).await?;
    Ok(bytes)
}

#[tokio::test]
async fn replay_of_first_message_and_encrypted_confirmation_cannot_replace() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(true, None)?;
    let mut server = start(&mut host, "nA", std::future::ready(true))?;
    let (client, mut proxy) = duplex(65536);
    let key = client::public(&keys::dial_key(&invite.secret.bytes()?));
    let capture = async {
        let mut header = [0; sheprd_relay::wire::KEY_LEN];
        proxy.read_exact(&mut header).await?;
        assert_eq!(header, key);
        server.write_all(&header).await?;
        relay_frame(&mut server, &mut proxy).await?;
        let first = relay_frame(&mut proxy, &mut server).await?;
        relay_frame(&mut server, &mut proxy).await?;
        let confirm = relay_frame(&mut proxy, &mut server).await?;
        relay_frame(&mut server, &mut proxy).await?;
        anyhow::Ok((first, confirm))
    };
    let ((first, confirm), mut live) = tokio::try_join!(capture, dial::direct(client, &invite))?;
    let mut replay = start(&mut host, "nA", std::future::ready(true))?;
    replay.write_all(&key).await?;
    dial::read_frame(&mut replay).await?;
    replay.write_all(&first).await?;
    dial::read_frame(&mut replay).await?;
    replay.write_all(&confirm).await?;
    assert!(replay.read_u8().await.is_err());
    let forward =
        tokio::spawn(async move { tokio::io::copy_bidirectional(&mut server, &mut proxy).await });
    let result = initialize(&mut live).await;
    forward.abort();
    result
}

#[tokio::test(start_paused = true)]
async fn saturated_listener_drops_excess_and_stops_on_prerequisite_loss() -> anyhow::Result<()> {
    let (mut clients, mut streams): (Vec<_>, Vec<_>) = (0..=ADMISSIONS).map(|_| duplex(8)).unzip();
    streams.reverse();
    let (lost, monitor) = tokio::sync::oneshot::channel();
    let listener = tokio::spawn(run_listener(
        move || {
            let next = streams.pop();
            async move {
                match next {
                    Some(stream) => Ok(stream),
                    None => std::future::pending().await,
                }
            }
        },
        async {
            let _ = monitor.await;
        },
        tokio::time::Instant::now() + Duration::from_secs(60),
        |mut io, permit| async move {
            let _permit = permit;
            io.write_u8(1).await?;
            std::future::pending().await
        },
    ));
    let mut excess = clients.pop().context("missing excess client")?;
    for c in &mut clients {
        assert_eq!(c.read_u8().await?, 1)
    }
    assert!(excess.read_u8().await.is_err());
    assert!(lost.send(()).is_ok());
    assert!(listener.await?.is_err());
    for c in &mut clients {
        assert!(c.read_u8().await.is_err())
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn aborted_accept_does_not_stop_the_listener() -> anyhow::Result<()> {
    let mut aborted = false;
    let (tx, mut rx) = mpsc::channel(1);
    let result = run_listener(
        move || {
            let first = !std::mem::replace(&mut aborted, true);
            async move {
                if first {
                    Err(std::io::ErrorKind::ConnectionAborted.into())
                } else {
                    Ok(())
                }
            }
        },
        async {
            let _ = rx.recv().await;
        },
        tokio::time::Instant::now() + Duration::from_secs(1),
        |(), permit| {
            let _ = tx.try_send(());
            async move {
                drop(permit);
                Ok(())
            }
        },
    );
    let error = result
        .await
        .err()
        .context("listener expired before another admission")?;
    assert!(
        error.to_string().contains("prerequisites"),
        "listener stopped before next guest: {error}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_handshake_expires_and_releases_admission() -> anyhow::Result<()> {
    let (host, _) = fixture(false, None)?;
    let (mut client, server) = duplex(65536);
    let pending = Arc::new(Semaphore::new(1));
    let peer = Peer {
        id: "nA".parse().map_err(anyhow::Error::msg)?,
        display: "laptop".into(),
    };
    let deadline = tokio::time::Instant::now() + HANDSHAKE;
    let error = direct_guest(
        server,
        &host.share,
        peer,
        pending.clone().try_acquire_owned()?,
        deadline,
        std::future::ready(true),
    )
    .await
    .err()
    .context("admitted a silent client")?;
    assert!(error.is::<tokio::time::error::Elapsed>());
    assert!(client.read_u8().await.is_err());
    assert_eq!(pending.available_permits(), 1);
    Ok(())
}

#[tokio::test]
async fn prerequisite_loss_after_noise_prevents_first_use() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let client = start(&mut host, "nA", std::future::ready(false))?;
    assert!(dial::direct(client, &invite).await.is_err());
    initialize(&mut connect(&mut host, &invite, "nB").await?).await
}
