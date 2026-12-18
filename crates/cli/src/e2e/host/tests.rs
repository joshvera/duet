//! Only the blind relay is replaced by a duplex pipe.
use super::*;
use crate::e2e::{dial::read_frame, keys};
use duet_protocol::wire::{TermSize, View};
use sheprd_tunnel::{Identity, Initiator};
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};

async fn connect(
    host: &Hosted,
    dial: &Invite,
    tunnel: &Invite,
) -> anyhow::Result<(BufReader<DuplexStream>, AbortOnDrop)> {
    let (mut io, peer) = tokio::io::duplex(65536);
    let key = client::public(&keys::dial_key(&dial.secret.bytes()?));
    let share = host.share.clone();
    tokio::spawn(async move {
        accept(
            peer,
            key,
            &share,
            &tokio::sync::Semaphore::new(MAX_GUESTS),
            tokio::time::Instant::now() + HANDSHAKE,
        )
        .await
    });
    let identity = Identity::from_bytes(&read_frame(&mut io).await?)?;
    assert_eq!(identity.fingerprint(), tunnel.fingerprint);
    let guest = keys::guest_keys(&tunnel.secret.bytes()?);
    let (initiator, first) = Initiator::session(&guest, &identity, tunnel.route.as_bytes())?;
    let tunnel = stream::connect(io, initiator, &first, identity.x25519()).await?;
    Ok((BufReader::new(tunnel.io), AbortOnDrop(tunnel.task)))
}

async fn call(io: &mut BufReader<DuplexStream>, method: &str) -> anyhow::Result<()> {
    let request = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{}}}}"#);
    io.get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await?;
    let mut reply = String::new();
    io.read_line(&mut reply).await?;
    assert!(
        serde_json::from_str::<serde_json::Value>(&reply)?
            .get("result")
            .is_some(),
        "{reply}"
    );
    Ok(())
}

#[tokio::test]
async fn invite_keys_must_match_and_only_revoked_tunnels_close() -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), async {
        let opened = duet_relay::local::open(
            Mode::ReadOnly,
            Duration::from_secs(60),
            TermSize { cols: 80, rows: 24 },
            "test",
            View::Screen,
        );
        let (host, a) = prepare(opened.session, &[], Mode::ReadOnly, Some("Alice".into()))?;
        let mut records = host.share.registry.records.subscribe();
        assert_eq!(dial_keys(&mut records).len(), 1);
        let (_, b) = host.issue("Bob".into())?;
        assert_ne!(a.secret, b.secret);
        assert_eq!(dial_keys(&mut records).len(), 2);
        assert!(connect(&host, &a, &b).await.is_err());
        let (mut one, _a) = connect(&host, &a, &a).await?;
        let (mut two, _b) = connect(&host, &b, &b).await?;
        let (mut sibling, _s) = connect(&host, &a, &a).await?;
        for stream in [&mut one, &mut two, &mut sibling] {
            call(stream, "initialize").await?;
        }
        host.revoke("Alice")?;
        assert_eq!(
            dial_keys(&mut records),
            vec![client::public(&keys::dial_key(&b.secret.bytes()?))]
        );
        for stream in [&mut one, &mut sibling] {
            assert_eq!(stream.read_line(&mut String::new()).await?, 0);
        }
        assert!(connect(&host, &a, &a).await.is_err());
        call(&mut two, "ping").await?;
        for n in 3..=16 {
            host.issue(format!("guest{n}"))?;
        }
        assert!(host.issue("overflow".into()).is_err());
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn four_tunnels_leave_room_for_a_different_invite() -> anyhow::Result<()> {
    let opened = duet_relay::local::open(
        Mode::ReadOnly,
        Duration::from_secs(60),
        TermSize { cols: 80, rows: 24 },
        "test",
        View::Screen,
    );
    let (host, a) = prepare(opened.session, &[], Mode::ReadOnly, None)?;
    let (_, b) = host.issue("Bob".into())?;
    let mut siblings = Vec::new();
    for _ in 0..4 {
        let (mut stream, pump) = connect(&host, &a, &a).await?;
        call(&mut stream, "initialize").await?;
        siblings.push((stream, pump));
    }
    assert!(
        connect(&host, &a, &a).await.is_err(),
        "fifth tunnel accepted"
    );
    let (mut other, _pump) = connect(&host, &b, &b).await?;
    call(&mut other, "initialize").await?;
    drop(siblings.pop());
    let slots = host.share.registry.records.borrow()[0].slots.clone();
    drop(timeout(Duration::from_secs(2), slots.acquire()).await??);
    let (mut again, _task) = connect(&host, &a, &a).await?;
    call(&mut again, "initialize").await
}

#[tokio::test(start_paused = true)]
async fn publication_waits_after_last_revocation_and_during_reconnect() -> anyhow::Result<()> {
    let opened = duet_relay::local::open(
        Mode::ReadOnly,
        Duration::from_secs(60),
        TermSize { cols: 80, rows: 24 },
        "test",
        View::Screen,
    );
    let (mut host, _) = prepare(opened.session, &[], Mode::ReadOnly, None)?;
    host.revoke("i1")?;
    let (published, rx) = watch::channel(Some(Vec::new()));
    host.published.push(rx);
    for name in ["Bob", "Carol"] {
        let (id, _) = host.issue(name.into())?;
        let mut ready = std::pin::pin!(host.publication(id));
        assert!(
            futures_util::poll!(&mut ready).is_pending(),
            "an empty or disconnected listener reported ready"
        );
        published.send_replace(Some(dial_keys(
            &mut host.share.registry.records.subscribe(),
        )));
        assert!(ready.await);
        published.send_replace(None);
    }
    let (id, _) = host.issue("Dave".into())?;
    assert!(!host.publication(id).await, "timeout reported ready");
    let issued = host.publication(id);
    host.revoke("Dave")?;
    published.send_replace(Some(dial_keys(
        &mut host.share.registry.records.subscribe(),
    )));
    assert!(!issued.await, "revocation mistaken for successful issuance");
    Ok(())
}
