//! The transport boundary. Only kernel endpoints go to whois.
use super::{
    client::Transport,
    ingress::{self, Host, Verdict, admission::Refusal},
};
use anyhow::{Context, ensure};
use duet_protocol::identity::StableNodeId;
use std::{net::SocketAddrV4, time::Duration};
use tokio::net::{TcpListener, TcpStream};

pub(crate) struct Peer {
    pub(crate) id: StableNodeId,
    pub(crate) display: String,
}

pub(crate) struct Checks {
    transport: Transport,
    host: Host,
    local: StableNodeId,
}

pub(crate) async fn bind() -> anyhow::Result<(TcpListener, SocketAddrV4, Checks)> {
    let transport = Transport::discover().await?;
    let status = transport.status().await?;
    let verdict = ingress::host(&status, &transport).await;
    let Verdict::Supported(host) = verdict else {
        anyhow::bail!("tailnet listener {verdict}");
    };
    let socket = host.bind_tcp(0).await?;
    let address = socket
        .local_addr()?
        .as_socket_ipv4()
        .context("expected IPv4")?;
    socket.set_nonblocking(true)?;
    socket.listen(16)?;
    tracing::debug!(%address, "tailnet listener");
    let checks = Checks {
        transport,
        host,
        local: status.local.stable_id().clone(),
    };
    Ok((TcpListener::from_std(socket.into())?, address, checks))
}

impl Checks {
    pub(crate) async fn healthy(&self) -> bool {
        let Ok(status) = self.transport.status().await else {
            return false;
        };
        status.local.stable_id() == &self.local
            && matches!(ingress::host(&status,&self.transport).await, Verdict::Supported(now) if now == self.host)
    }

    /// Err means the listener itself must stop. A bad peer rejects only this stream.
    pub(crate) async fn peer(&self, stream: &TcpStream) -> anyhow::Result<Option<Peer>> {
        if let Err(error) = keepalive(&socket2::SockRef::from(stream)) {
            tracing::debug!("tailnet keepalive failed: {error}");
            return Ok(None);
        }
        let (Ok(local), Ok(peer)) = (stream.local_addr(), stream.peer_addr()) else {
            return Ok(None);
        };
        let status = self.transport.status().await?;
        ensure!(
            status.local.stable_id() == &self.local,
            "local node changed"
        );
        // The pin is checked atomically against the current registry after Noise.
        match self
            .host
            .admit(&status, &self.transport, local, peer, None)
            .await
        {
            Ok(node) => Ok(Some(Peer {
                id: node.stable_id().clone(),
                display: node.display().to_owned(),
            })),
            Err(Refusal::HostChanged) => anyhow::bail!("tailnet host changed"),
            Err(reason) => {
                tracing::debug!(?reason, "tailnet peer refused");
                Ok(None)
            },
        }
    }
}

fn keepalive(socket: &socket2::Socket) -> std::io::Result<()> {
    let settings = socket2::TcpKeepalive::new().with_time(Duration::from_secs(15));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let settings = settings
        .with_interval(Duration::from_secs(5))
        .with_retries(3);
    socket.set_tcp_keepalive(&settings)
}

pub(crate) async fn connect(address: SocketAddrV4) -> anyhow::Result<TcpStream> {
    let status = Transport::discover().await?.status().await?;
    let verdict = ingress::guest(&status, *address.ip()).await;
    ensure!(
        matches!(verdict, Verdict::Verified(_)),
        "tailnet guest route {verdict}"
    );
    // No resolver, proxy, redirect or alternate address.
    let stream = TcpStream::connect(address).await?;
    keepalive(&socket2::SockRef::from(&stream))?;
    Ok(stream)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
fn direct_tcp_probes_for_dead_connections() -> std::io::Result<()> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    keepalive(&socket)?;
    assert!(socket.keepalive()?);
    assert_eq!(socket.tcp_keepalive_time()?, Duration::from_secs(15));
    assert_eq!(socket.tcp_keepalive_interval()?, Duration::from_secs(5));
    assert_eq!(socket.tcp_keepalive_retries()?, 3);
    Ok(())
}
