//! The host side: listen on Sheprd relays with a fresh key per share, let
//! only the share's dial key through, and serve each guest that completes
//! the end-to-end handshake the session's MCP tools.

use std::{sync::Arc, time::Duration};

use anyhow::bail;
use duet_relay::local::LocalSession;
use p256::ecdsa::SigningKey;
use sheprd_relay::{
    RouteId,
    client::{self, Listener, Pending},
    wire::Key,
};
use sheprd_tunnel::{Keys, Responder, frame, stream};
use tokio::{io::AsyncWriteExt, sync::mpsc, task::JoinSet, time::timeout};
use tracing::debug;

use super::{
    AbortOnDrop,
    keys::{dial_key, guest_keys, relay_key},
    link::{Invite, Secret},
    relays::Relay,
    serve,
};

/// How long a dial may take from the relay's header to a finished
/// handshake.
const HANDSHAKE: Duration = Duration::from_secs(15);
/// How long a share waits for its first relay to listen.
const FIRST_LISTEN: Duration = Duration::from_secs(20);
/// Guests served at once through one relay.
const MAX_GUESTS: usize = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// What every listener of one share holds.
struct Share {
    route_key: SigningKey,
    route: RouteId,
    keys: Keys,
    /// The host's tunnel identity, framed: sent first on every session so
    /// the guest can check it against the link's fingerprint.
    hello: Vec<u8>,
    /// The only tunnel key accepted: the one the link's secret makes.
    guest: [u8; 32],
    dial: Key,
    session: LocalSession,
}

/// Listening for a share's guests. Dropping it stops listening and ends
/// every guest's tunnel.
#[cfg_attr(test, derive(Default))]
pub(crate) struct Hosted {
    _listeners: JoinSet<()>,
}

/// Listen for `session`'s guests on `relays`; returns once at least one
/// relay listens, with the link to give guests.
pub(crate) async fn host(
    session: LocalSession,
    relays: Vec<Relay>,
) -> anyhow::Result<(Hosted, Invite)> {
    let secret = Secret::random()?;
    let route_key = relay_key()?;
    let keys = Keys::generate()?;
    let identity = keys.identity();
    let share = Arc::new(Share {
        route: client::route(&route_key),
        route_key,
        hello: frame::encode(&identity.to_bytes())?,
        guest: guest_keys(&secret).identity().x25519(),
        dial: client::public(&dial_key(&secret)),
        keys,
        session,
    });
    let (ready_tx, mut ready) = mpsc::channel(relays.len().max(1));
    let mut listeners = JoinSet::new();
    for relay in &relays {
        listeners.spawn(listen(relay.clone(), Arc::clone(&share), ready_tx.clone()));
    }
    drop(ready_tx);
    let mut errors = Vec::new();
    let first = timeout(FIRST_LISTEN, async {
        while let Some(result) = ready.recv().await {
            match result {
                Ok(()) => return true,
                Err(error) => errors.push(error),
            }
            if errors.len() == relays.len() {
                break;
            }
        }
        false
    })
    .await;
    if first != Ok(true) {
        if errors.is_empty() {
            errors.push("no answer in time".to_owned());
        }
        bail!(
            "could not listen on any Sheprd relay: {}",
            errors.join("; ")
        );
    }
    let invite = Invite {
        relays: relays.into_iter().map(|relay| relay.endpoint).collect(),
        route: share.route,
        fingerprint: identity.fingerprint(),
        secret,
    };
    Ok((
        Hosted {
            _listeners: listeners,
        },
        invite,
    ))
}

/// Keep listening on `relay` while the share lives, reconnecting with
/// backoff. The first attempt's outcome goes to `ready`.
async fn listen(relay: Relay, share: Arc<Share>, ready: mpsc::Sender<Result<(), String>>) {
    let mut ready = Some(ready);
    let mut backoff = Duration::from_secs(1);
    while !share.session.is_expired() {
        let result = listen_once(&relay, &share, &mut ready).await;
        if let Some(ready) = ready.take() {
            let reason = result.err().map_or_else(
                || "the relay dropped the listener".to_owned(),
                |error| format!("{}: {error:#}", relay.endpoint),
            );
            let _ = ready.send(Err(reason)).await;
        } else if let Err(error) = result {
            debug!(relay = %relay.endpoint, "listening stopped: {error:#}");
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn listen_once(
    relay: &Relay,
    share: &Arc<Share>,
    ready: &mut Option<mpsc::Sender<Result<(), String>>>,
) -> anyhow::Result<()> {
    relay.check_address().await?;
    let connection = client::reach_pinned(&relay.endpoint, relay.pin).await?;
    let mut listener = Listener::listen(connection, &share.route_key, b"").await?;
    listener.set_dial_keys(vec![share.dial]).await?;
    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok(())).await;
    }
    debug!(relay = %relay.endpoint, "listening");
    let mut guests = JoinSet::new();
    loop {
        tokio::select! {
            pending = listener.next_stream() => {
                let pending = pending?;
                if guests.len() >= MAX_GUESTS {
                    continue;
                }
                let share = Arc::clone(share);
                guests.spawn(async move {
                    if let Err(error) = guest(pending, &share).await {
                        debug!("guest session ended: {error:#}");
                    }
                });
            },
            error = listener.closed() => return Err(error.into()),
            Some(_) = guests.join_next() => {},
        }
    }
}

/// One dial: send the host's identity, run the handshake as the
/// responder, accept only the link's guest key, then serve MCP.
async fn guest(pending: Pending, share: &Share) -> anyhow::Result<()> {
    let tunnel = timeout(HANDSHAKE, async {
        let incoming = pending.incoming().await?;
        let mut io = tokio::io::join(incoming.recv, incoming.send);
        io.write_all(&share.hello).await?;
        io.flush().await?;
        let responder = Responder::session(&share.keys, share.route.as_bytes())?;
        let tunnel =
            stream::accept(io, &share.keys, responder, |remote| *remote == share.guest).await?;
        anyhow::Ok(tunnel)
    })
    .await??;
    let _pump = AbortOnDrop(tunnel.task);
    debug!("a guest joined over the end-to-end tunnel");
    serve::serve(tunnel.io, share.session.clone()).await;
    Ok(())
}
