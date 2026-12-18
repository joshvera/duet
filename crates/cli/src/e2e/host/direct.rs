//! One TCP listener per share. Admission permits cover probes, Noise and
//! confirmation only. The existing per-invite permits cover serving as well.
use super::*;
use crate::tailnet::tcp::{self, Peer};
use duet_protocol::identity::{Prerequisites, TailnetDecision};
use std::{
    net::{SocketAddr, SocketAddrV4},
    sync::Weak,
};
use tokio::{io::AsyncReadExt, net::TcpListener};

const ADMISSIONS: usize = 4;
const DIAL_TIMEOUT: Duration = Duration::from_secs(2);
const REFRESH: Duration = Duration::from_secs(5);

pub(crate) async fn tailnet(
    session: LocalSession,
    mode: Mode,
    pair: Option<String>,
    pin: Option<StableNodeId>,
) -> anyhow::Result<(Hosted, Invite)> {
    let (listener, address, checks) = timeout(FIRST_LISTEN, tcp::bind()).await??;
    let (mut hosted, invite) =
        prepare_for(session, Destination::Tailnet(address), mode, pair, pin)?;
    let share = hosted.share.clone();
    hosted.listeners.spawn(async move {
        if let Err(error) = listen_tcp(listener, Arc::new(checks), share).await {
            tracing::warn!("tailnet listener stopped: {error}");
        }
    });
    Ok((hosted, invite))
}

async fn listen_tcp(
    listener: TcpListener,
    checks: Arc<tcp::Checks>,
    share: Arc<Share>,
) -> anyhow::Result<()> {
    let monitor = async {
        loop {
            tokio::time::sleep(REFRESH).await;
            if !matches!(timeout(HANDSHAKE, checks.healthy()).await, Ok(true)) {
                break;
            }
        }
    };
    run_listener(
        || listener.accept(),
        monitor,
        share.session.expires_at(),
        |io, permit| {
            let checks = checks.clone();
            let share = share.clone();
            async move {
                let address = *permit;
                direct_guest(
                    io,
                    &share,
                    permit,
                    async |io, expected| checks.peer(io, expected).await,
                    checks.recheck(address),
                    checks.healthy(),
                )
                .await
            }
        },
    )
    .await
}

async fn run_listener<
    S,
    A: Future<Output = std::io::Result<(S, SocketAddr)>>,
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
>(
    mut accept: impl FnMut() -> A,
    monitor: impl Future<Output = ()>,
    expiry: tokio::time::Instant,
    guest: impl Fn(S, Arc<SocketAddrV4>) -> F,
) -> anyhow::Result<()> {
    // Each admission owns the only strong reference until refusal or bind.
    // At most four weak entries, even under churn from distinct addresses.
    let mut pending: Vec<Weak<SocketAddrV4>> = Vec::with_capacity(ADMISSIONS);
    let mut guests = JoinSet::<anyhow::Result<()>>::new();
    tokio::pin!(monitor);
    loop {
        tokio::select! {
            biased;
            () = &mut monitor => bail!("host prerequisites lost"),
            () = tokio::time::sleep_until(expiry) => return Ok(()),
            Some(result) = guests.join_next() => {
                match result {
                    Ok(Ok(())) => {},
                    Ok(Err(error)) if error.is::<HostLost>() => return Err(error),
                    Ok(Err(error)) => debug!("tailnet guest refused: {error}"),
                    Err(error) => tracing::warn!(task = %error.id(), "tailnet guest task failed"),
                }
            },
            accepted = accept() => {
                let (io, address) = match accepted {
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted) => continue,
                    result => result?,
                };
                let SocketAddr::V4(peer) = address else { continue };
                pending.retain(|slot| slot.strong_count() != 0);
                if pending.len() >= ADMISSIONS || pending.iter().filter_map(Weak::upgrade)
                    .any(|other| other.ip() == peer.ip()) {
                    continue;
                }
                let permit = Arc::new(peer);
                pending.push(Arc::downgrade(&permit));
                guests.spawn(guest(io,permit));
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("tailnet host prerequisites lost")]
struct HostLost;

async fn direct_guest<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut io: S,
    share: &Share,
    permit: Arc<SocketAddrV4>,
    check: impl AsyncFnOnce(&S, Option<&StableNodeId>) -> anyhow::Result<Peer>,
    recheck: impl Future<Output = anyhow::Result<StableNodeId>>,
    healthy: impl Future<Output = bool>,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE;
    let (io, _pump, invite, _invite_slot) = tokio::time::timeout_at(deadline, async {
        // Public lookup key only. The static Noise key must match that record.
        let mut dial = [0; sheprd_relay::wire::KEY_LEN];
        timeout(DIAL_TIMEOUT, io.read_exact(&mut dial)).await??;
        let record = share.registry.lookup(&dial)?;
        let peer = check(&io, record.pin.as_ref()).await?;
        let (tunnel, invite, invite_slot) = handshake(io, dial, record, share).await?;
        let pump = AbortOnDrop(tunnel.task);
        let mut pipe = tunnel.io;
        // IK message one can be replayed. Only a holder of the fresh
        // transport keys can send this encrypted confirmation.
        tokio::select! {
            () = invite.cancelled() => bail!("revoked"),
            byte = pipe.read_u8() => anyhow::ensure!(byte? == 1,"invalid confirmation"),
        }
        anyhow::ensure!(recheck.await? == peer.id, "peer identity changed");
        let prerequisites = if healthy.await {
            Prerequisites::Verified
        } else {
            Prerequisites::Lost
        };
        let connection = match share.registry.bind(invite.id, &peer, prerequisites) {
            Ok(connection) => connection,
            Err(TailnetDecision::Stop) => return Err(HostLost.into()),
            Err(reason) => bail!("refused: {reason:?}"),
        };
        pipe.write_u8(1).await?;
        anyhow::Ok((pipe, pump, connection, invite_slot))
    })
    .await??;
    drop(permit);
    serve_invite(share, io, invite).await;
    Ok(())
}

#[cfg(test)]
mod tests;
