//! Host and guest through a real Sheprd relay on loopback.

use std::{net::SocketAddr, time::Duration};

use anyhow::Context;
use duet_protocol::{
    Mode,
    wire::{TermSize, View},
};
use serde_json::Value;
use sheprd_relay::client;
use sheprd_tunnel::{Initiator, Keys, stream};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

use super::{dial, host, keys, lines::read_line, link::Secret, relays};

/// A relay with QUIC and HTTP on loopback; its endpoint.
async fn relay() -> anyhow::Result<String> {
    let (quic, info) = sheprd_relay::bind_quic("127.0.0.1:0".parse()?, None, None)?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let http = tcp.local_addr()?;
    let options = sheprd_relay::Options {
        metrics: None,
        public_host: Some(http.to_string()),
        ..sheprd_relay::Options::default()
    };
    let (router, hub) = sheprd_relay::app(&options, Some(info))?;
    tokio::spawn(sheprd_relay::quic::run(quic, hub));
    tokio::spawn(async move {
        axum::serve(
            tcp,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    Ok(format!("http://{http}"))
}

async fn shared(text: &[u8]) -> anyhow::Result<(super::Hosted, super::Invite)> {
    let endpoint = relay().await?;
    let opened = duet_relay::local::open(
        Mode::ReadOnly,
        Duration::from_secs(60),
        TermSize { cols: 30, rows: 4 },
        "claude",
        View::Screen,
    );
    opened.session.output(text);
    // Nobody answers guest input in this test.
    drop(opened.from_guests);
    host(
        opened.session,
        relays::choose(&[endpoint]).await?,
        Mode::ReadOnly,
        None,
    )
    .await
}

#[tokio::test]
async fn a_guest_reads_the_screen_end_to_end() -> anyhow::Result<()> {
    let (_hosted, invite) = shared(b"secret screen").await?;
    let parsed = super::Invite::parse(&invite.to_string())?;
    let dialed = dial(&parsed).await?;
    let (read, mut write) = tokio::io::split(dialed.io);
    let mut reader = BufReader::new(read);
    write
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"test\"}}}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"read_screen\"}}\n",
        )
        .await?;
    let _initialized = read_line(&mut reader).await?;
    let line = read_line(&mut reader).await?.context("no answer")?;
    let reply: Value = serde_json::from_slice(&line)?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("secret screen"), "{reply}");
    Ok(())
}

#[tokio::test]
async fn a_wrong_secret_never_reaches_the_host() -> anyhow::Result<()> {
    let (_hosted, mut invite) = shared(b"x").await?;
    invite.secret = Secret::from([0x55; 32]);
    let error = dial(&invite)
        .await
        .err()
        .context("dialed with a wrong secret")?;
    assert!(format!("{error:#}").contains("not there"), "{error:#}");
    Ok(())
}

#[tokio::test]
async fn a_wrong_fingerprint_is_refused_before_the_handshake() -> anyhow::Result<()> {
    let (_hosted, mut invite) = shared(b"x").await?;
    invite.fingerprint = [0; 32];
    let error = dial(&invite).await.err().context("trusted a wrong host")?;
    assert!(format!("{error:#}").contains("identity"), "{error:#}");
    Ok(())
}

/// A guest that passes the relay (it has the dial key) but holds another
/// tunnel key hears nothing back: the host authorizes on the handshake.
#[tokio::test]
async fn the_dial_key_alone_is_not_enough() -> anyhow::Result<()> {
    let (_hosted, invite) = shared(b"x").await?;
    let endpoint = invite.relays.first().context("no relay")?;
    let connection = client::reach(endpoint).await?;
    let (send, recv) = client::dial(
        &connection,
        invite.route,
        &keys::dial_key(&invite.secret.bytes()?),
    )
    .await?;
    let mut io = tokio::io::join(recv, send);
    let mut length = [0; 2];
    io.read_exact(&mut length).await?;
    let mut hello = vec![0; usize::from(u16::from_be_bytes(length))];
    io.read_exact(&mut hello).await?;
    let identity = sheprd_tunnel::Identity::from_bytes(&hello)?;
    let stranger = Keys::generate()?;
    let (initiator, first) = Initiator::session(&stranger, &identity, invite.route.as_bytes())?;
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        stream::connect(io, initiator, &first, identity.x25519()),
    )
    .await?;
    assert!(result.is_err(), "the host accepted a stranger's tunnel key");
    Ok(())
}

/// Code reads cross the tunnel like any guest call: the host's own
/// session forwards them, and the host answers from this repository.
#[tokio::test]
async fn a_guest_reads_code_end_to_end() -> anyhow::Result<()> {
    use duet_protocol::{
        code::CodeAccess,
        wire::{HostMessage, RelayMessage},
    };

    use crate::{code::Code, guests::Kicked, surface::Supervisor};

    let endpoint = relay().await?;
    let opened = duet_relay::local::open(
        Mode::ReadOnly,
        Duration::from_secs(60),
        TermSize { cols: 30, rows: 4 },
        "claude",
        View::Screen,
    );
    let session = opened.session.clone();
    session.apply(HostMessage::SetCode {
        code: CodeAccess::On,
    });
    let mut from_guests = opened.from_guests;
    let answering = session.clone();
    tokio::spawn(async move {
        let code = Code::new(CodeAccess::On, &std::env::current_dir().unwrap_or_default()).await;
        while let Some(message) = from_guests.recv().await {
            if let RelayMessage::Code {
                request_id,
                call,
                guest,
            } = message
            {
                let served = code
                    .serve(&guest, call, &Supervisor::default(), &Kicked::default())
                    .await;
                answering.apply(HostMessage::CodeResult {
                    request_id,
                    result: served.result,
                });
            }
        }
    });
    let (_hosted, invite) = host(
        session,
        relays::choose(&[endpoint]).await?,
        Mode::ReadOnly,
        None,
    )
    .await?;
    let dialed = dial(&super::Invite::parse(&invite.to_string())?).await?;
    let (read, mut write) = tokio::io::split(dialed.io);
    let mut reader = BufReader::new(read);
    write
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"test\"}}}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"crates/cli/Cargo.toml\",\"end_line\":3}}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"../etc/passwd\"}}}\n",
        )
        .await?;
    let _initialized = read_line(&mut reader).await?;
    let text = |line: Option<Vec<u8>>| -> anyhow::Result<(String, bool)> {
        let reply: Value = serde_json::from_slice(&line.context("no answer")?)?;
        let result = &reply["result"];
        Ok((
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            result["isError"] == true,
        ))
    };
    let (file, failed) = text(read_line(&mut reader).await?)?;
    assert!(
        !failed && file.contains("name") && file.contains("\"duet\""),
        "{file}"
    );
    assert!(
        file.starts_with("<duet-untrusted source=\"file\">\n")
            && file.ends_with("\n</duet-untrusted>"),
        "code comes as untrusted data: {file}"
    );
    let (escape, failed) = text(read_line(&mut reader).await?)?;
    assert!(failed && escape.contains("relative"), "{escape}");
    Ok(())
}

mod pairing;

#[tokio::test]
async fn revoked_invite_is_offline_while_another_keeps_working() -> anyhow::Result<()> {
    let (host, a) = shared(b"screen").await?;
    let (id, b) = host.issue("Bob".into())?;
    assert!(host.publication(id).await);
    let first = dial(&a).await?;
    let second = dial(&b).await?;
    let mut one = BufReader::new(first.io);
    let mut two = BufReader::new(second.io);
    for io in [&mut one, &mut two] {
        io.get_mut()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await?;
        assert!(read_line(io).await?.is_some());
    }
    let revoked = host.revoke("i1")?;
    assert!(host.publication(revoked).await);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), read_line(&mut one))
            .await??
            .is_none()
    );
    let error = dial(&a).await.err().context("revoked invite reconnected")?;
    assert!(format!("{error:#}").contains("not there"), "{error:#}");
    two.get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n")
        .await?;
    let response: Value =
        serde_json::from_slice(&read_line(&mut two).await?.context("sibling disconnected")?)?;
    assert!(response.get("result").is_some(), "{response}");
    Ok(())
}
