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
    let permit = Arc::new("100.64.1.3:1234".parse()?);
    host.listeners.spawn(async move {
        let id = peer.id.clone();
        let _ = direct_guest(
            server,
            &share,
            permit,
            async move |_, expected| {
                anyhow::ensure!(expected.is_none_or(|pin| pin == &peer.id), "wrong node");
                Ok(peer)
            },
            std::future::ready(Ok(id)),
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
            let ip = [100, 64, 1, streams.len() as u8 + 1];
            async move {
                match next {
                    Some(stream) => Ok((stream, (ip, 1234).into())),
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
                    Ok(((), ([100, 64, 1, 3], 1234).into()))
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
    let permit = Arc::new("100.64.1.3:1234".parse()?);
    let pending = Arc::downgrade(&permit);
    let now = tokio::time::Instant::now();
    let error = direct_guest(
        server,
        &host.share,
        permit,
        async |_, _| panic!("probed before dial key"),
        std::future::pending(),
        std::future::pending(),
    )
    .await
    .err()
    .context("admitted a silent client")?;
    assert!(error.is::<tokio::time::error::Elapsed>());
    assert!(client.read_u8().await.is_err());
    assert!(pending.upgrade().is_none());
    assert!(now.elapsed() <= Duration::from_secs(2));
    Ok(())
}

// Drive the listener with in-memory accepts and substitute only the LocalAPI
// results. The dial key, Noise, confirmation, registry and MCP are real.
#[derive(Clone, Copy)]
enum Probe {
    Error,
    Panic,
    Timeout,
    Changed,
    HostLost,
    Healthy,
}

struct Listener {
    incoming: mpsc::Sender<(DuplexStream, SocketAddr, Probe)>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Listener {
    fn start(host: &Hosted) -> Self {
        let (incoming, rx) = mpsc::channel::<(DuplexStream, SocketAddr, Probe)>(8);
        let share = host.share.clone();
        let rx = tokio::sync::Mutex::new(rx);
        let task = tokio::spawn(async move {
            run_listener(
                || async {
                    let (io, address, probe) = rx
                        .lock()
                        .await
                        .recv()
                        .await
                        .ok_or(std::io::ErrorKind::BrokenPipe)?;
                    Ok(((io, probe), address))
                },
                std::future::pending(),
                share.session.expires_at(),
                |(io, probe), permit| {
                    let share = share.clone();
                    async move {
                        direct_guest(
                            io,
                            &share,
                            permit,
                            async move |_, _| match probe {
                                Probe::Panic => panic!("guest task panicked"),
                                Probe::Error => bail!("status unavailable"),
                                Probe::Timeout => std::future::pending().await,
                                _ => Ok(Peer {
                                    id: "nA".parse().map_err(anyhow::Error::msg)?,
                                    display: "laptop".into(),
                                }),
                            },
                            async move {
                                let node = if matches!(probe, Probe::Changed) {
                                    "nB"
                                } else {
                                    "nA"
                                };
                                node.parse().map_err(anyhow::Error::msg)
                            },
                            std::future::ready(!matches!(probe, Probe::HostLost)),
                        )
                        .await
                    }
                },
            )
            .await
        });
        Self { incoming, task }
    }

    async fn open(&self, port: u16, probe: Probe) -> anyhow::Result<DuplexStream> {
        let (client, server) = duplex(65536);
        self.incoming
            .send((server, ([100, 64, 1, 3], port).into(), probe))
            .await
            .context("listener stopped")?;
        Ok(client)
    }
}

#[tokio::test(start_paused = true)]
async fn prerequisite_loss_after_noise_prevents_first_use() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let listener = Listener::start(&host);
    let client = listener.open(1, Probe::HostLost).await?;
    assert!(dial::direct(client, &invite).await.is_err());
    assert!(
        listener
            .task
            .await?
            .err()
            .context("expected host loss")?
            .is::<HostLost>()
    );
    initialize(&mut connect(&mut host, &invite, "nB").await?).await
}

#[tokio::test(start_paused = true)]
async fn peer_errors_and_timeouts_refuse_before_noise_and_allow_retry() -> anyhow::Result<()> {
    let (host, invite) = fixture(false, None)?;
    let listener = Listener::start(&host);
    let key = client::public(&keys::dial_key(&invite.secret.bytes()?));
    for probe in [Probe::Error, Probe::Timeout] {
        let mut client = listener.open(1, probe).await?;
        client.write_all(&key).await?;
        assert!(
            client.read_u8().await.is_err(),
            "received hello after peer failure"
        );
    }
    let mut guest = dial::direct(listener.open(2, Probe::Healthy).await?, &invite).await?;
    initialize(&mut guest).await?;
    listener.task.abort();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn same_source_is_limited_only_while_pending() -> anyhow::Result<()> {
    let (host, invite) = fixture(false, None)?;
    let listener = Listener::start(&host);
    let mut silent = listener.open(1, Probe::Healthy).await?;
    let mut excess = listener.open(2, Probe::Healthy).await?;
    let now = tokio::time::Instant::now();
    assert!(excess.read_u8().await.is_err());
    assert_eq!(now.elapsed(), Duration::ZERO);
    assert!(silent.read_u8().await.is_err());
    let mut first = dial::direct(listener.open(3, Probe::Healthy).await?, &invite).await?;
    let mut second = dial::direct(listener.open(4, Probe::Healthy).await?, &invite).await?;
    initialize(&mut first).await?;
    initialize(&mut second).await?;
    listener.task.abort();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn changed_whois_after_confirmation_cannot_claim_invite() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let listener = Listener::start(&host);
    let client = listener.open(1, Probe::Changed).await?;
    let error = dial::direct(client, &invite)
        .await
        .err()
        .context("changed peer bound")?;
    assert!(error.to_string().contains("admission refused"), "{error}");
    initialize(&mut connect(&mut host, &invite, "nB").await?).await?;
    listener.task.abort();
    Ok(())
}

#[tokio::test]
async fn unknown_key_is_refused_without_probes() -> anyhow::Result<()> {
    let (host, _) = fixture(false, None)?;
    let (mut client, server) = duplex(64);
    client.write_all(&[0; sheprd_relay::wire::KEY_LEN]).await?;
    let result = direct_guest(
        server,
        &host.share,
        Arc::new("100.64.1.3:1234".parse()?),
        async |_, _| panic!("probed an unknown key"),
        std::future::pending(),
        std::future::pending(),
    )
    .await;
    assert!(result.is_err());
    assert!(client.read_u8().await.is_err());
    Ok(())
}

#[tokio::test]
async fn pin_mismatch_closes_before_hello() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, Some("nA".parse().map_err(anyhow::Error::msg)?))?;
    let mut client = start(&mut host, "nB", std::future::ready(true))?;
    let key = client::public(&keys::dial_key(&invite.secret.bytes()?));
    client.write_all(&key).await?;
    assert!(
        client.read_u8().await.is_err(),
        "received host hello despite wrong pin"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_closed_transport_releases_an_ordinary_invite_slot() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let mut live = Vec::new();
    for _ in 0..4 {
        live.push(connect(&mut host, &invite, "nA").await?);
    }
    assert!(connect(&mut host, &invite, "nA").await.is_err());
    host.listeners
        .join_next()
        .await
        .context("missing refusal")??;

    drop(live.pop());
    timeout(Duration::from_secs(1), host.listeners.join_next())
        .await
        .context("disconnected tunnel held its slot")?
        .context("missing tunnel")??;
    initialize(&mut connect(&mut host, &invite, "nA").await?).await?;
    for guest in &mut live {
        initialize(guest).await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn panicking_guest_does_not_stop_the_listener() -> anyhow::Result<()> {
    let (host, invite) = fixture(false, None)?;
    let listener = Listener::start(&host);
    let mut client = listener.open(1, Probe::Panic).await?;
    client
        .write_all(&client::public(&keys::dial_key(&invite.secret.bytes()?)))
        .await?;
    assert!(client.read_u8().await.is_err());
    let mut guest = dial::direct(listener.open(2, Probe::Healthy).await?, &invite).await?;
    initialize(&mut guest).await?;
    listener.task.abort();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn revocation_after_confirmation_prevents_admission_and_first_bind() -> anyhow::Result<()> {
    let (mut host, invite) = fixture(false, None)?;
    let (ready, confirmed) = tokio::sync::oneshot::channel();
    let (resume, paused) = tokio::sync::oneshot::channel();
    let client = start(&mut host, "nA", async move {
        let _ = ready.send(());
        paused.await.is_ok()
    })?;
    let revoke = async {
        confirmed.await?;
        host.revoke("i1")?;
        assert!(resume.send(()).is_ok());
        anyhow::Ok(())
    };
    let (result, revoked) = tokio::join!(dial::direct(client, &invite), revoke);
    revoked?;
    let error = result.err().context("revoked handshake admitted")?;
    assert!(error.to_string().contains("admission refused"), "{error}");
    let records = host.share.registry.records.borrow();
    let record = records.first().context("missing revoked invite")?;
    assert!(record.invite.revoked());
    assert!(record.pin.is_none(), "revoked handshake bound the node");
    Ok(())
}
