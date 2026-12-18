//! One TCP listener per share. Admission permits cover probes, Noise and
//! confirmation only. The existing per-invite permits cover serving as well.
use super::*;
use crate::tailnet::tcp::{self, Peer};
use duet_protocol::identity::{Prerequisites, TailnetDecision};
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
};

const ADMISSIONS: usize = 4;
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
        || async { Ok(listener.accept().await?.0) },
        monitor,
        share.session.expires_at(),
        |io, permit| {
            let checks = checks.clone();
            let share = share.clone();
            async move {
                let deadline = tokio::time::Instant::now() + HANDSHAKE;
                let Some(peer) = tokio::time::timeout_at(deadline, checks.peer(&io)).await?? else {
                    return Ok(());
                };
                if let Err(error) =
                    direct_guest(io, &share, peer, permit, deadline, checks.healthy()).await
                {
                    if error.is::<HostLost>() {
                        return Err(error);
                    }
                    debug!("tailnet guest refused: {error}");
                }
                Ok(())
            }
        },
    )
    .await
}

async fn run_listener<
    S,
    A: Future<Output = std::io::Result<S>>,
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
>(
    mut accept: impl FnMut() -> A,
    monitor: impl Future<Output = ()>,
    expiry: tokio::time::Instant,
    guest: impl Fn(S, OwnedSemaphorePermit) -> F,
) -> anyhow::Result<()> {
    let pending = Arc::new(Semaphore::new(ADMISSIONS));
    let mut guests = JoinSet::new();
    tokio::pin!(monitor);
    loop {
        tokio::select! {
            biased;
            () = &mut monitor => bail!("host prerequisites lost"),
            () = tokio::time::sleep_until(expiry) => return Ok(()),
            Some(result) = guests.join_next() => result??,
            accepted = accept() => {
                let io = match accepted {
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted) => continue,
                    result => result?,
                };
                let Ok(permit) = pending.clone().try_acquire_owned() else {continue};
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
    peer: Peer,
    permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
    healthy: impl Future<Output = bool>,
) -> anyhow::Result<()> {
    let (io, _pump, invite, _invite_slot) = tokio::time::timeout_at(deadline, async {
        // Public lookup key only. The static Noise key must match that record.
        let mut dial = [0; sheprd_relay::wire::KEY_LEN];
        io.read_exact(&mut dial).await?;
        let (tunnel, invite, invite_slot) = handshake(io, dial, share).await?;
        let pump = AbortOnDrop(tunnel.task);
        let mut pipe = tunnel.io;
        // IK message one can be replayed. Only a holder of the fresh
        // transport keys can send this encrypted confirmation.
        tokio::select! {
            () = invite.cancelled() => bail!("revoked"),
            byte = pipe.read_u8() => anyhow::ensure!(byte? == 1,"invalid confirmation"),
        }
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
