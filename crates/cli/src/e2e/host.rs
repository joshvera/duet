//! The host side: listen on Sheprd relays with a fresh key per share, let
//! only live invite dial keys through, and serve each guest that completes
//! the end-to-end handshake the session's MCP tools.

use std::{sync::Arc, time::Duration};

use crate::rights::Rights;
use anyhow::{Context, bail};
use duet_protocol::{
    Mode,
    identity::{InviteId, StableNodeId},
};
use duet_relay::local::LocalSession;
use p256::ecdsa::SigningKey;
use sheprd_relay::{
    RouteId,
    client::{self, Listener, Pending},
};
use sheprd_tunnel::{Keys, Responder, frame, stream};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};
use tracing::debug;

use super::{
    AbortOnDrop,
    invites::{Record, Registry, dial_keys},
    keys::relay_key,
    link::{Destination, Invite},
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

// None is disconnected. A listening relay can have no live keys.
type Published = Option<Vec<sheprd_relay::wire::Key>>;

/// What every listener of one share holds.
struct Share {
    route_key: SigningKey,
    route: RouteId,
    keys: Keys,
    /// The host's tunnel identity, framed: sent first on every session so
    /// the guest can check it against the link's fingerprint.
    hello: Vec<u8>,
    registry: Registry,
    session: LocalSession,
}

/// Listening for a share's guests. Dropping it stops listening and ends
/// every guest's tunnel.
pub(crate) struct Hosted {
    listeners: JoinSet<()>,
    published: Vec<watch::Receiver<Published>>,
    pub(crate) approval: Arc<tokio::sync::Semaphore>,
    pub(crate) files: std::collections::HashMap<InviteId, crate::invite::OwnerFile>,
    share: Arc<Share>,
}

pub(super) mod direct;

impl Hosted {
    #[cfg(test)]
    pub(crate) fn tailnet_pair(session: LocalSession) -> anyhow::Result<(Self, Invite)> {
        prepare_for(
            session,
            Destination::Tailnet("100.64.1.2:9876".parse()?),
            Mode::ReadOnly,
            Some("Alice".into()),
            None,
        )
    }

    pub(crate) fn tailnet(&self) -> bool {
        matches!(self.share.registry.destination, Destination::Tailnet(_))
    }

    pub(crate) async fn stopped(&mut self) {
        if self.tailnet() {
            let _ = self.listeners.join_next().await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn add_listener(&mut self, state: watch::Receiver<Published>) {
        self.published.push(state);
    }

    /// Issuance waits for one acknowledgment, including across reconnects.
    /// Revocation drains every connected listener. Other invites may change
    /// in the meantime, so compare only the affected key.
    pub(crate) fn publication(&self, id: InviteId) -> impl Future<Output = bool> + Send + 'static {
        let record = self
            .share
            .registry
            .records
            .borrow()
            .iter()
            .find(|r| r.invite.id == id)
            .cloned();
        let issuing = record.as_ref().is_some_and(|r| r.invite.live());
        let listeners = self.published.clone();
        async move {
            let Some(record) = record else { return false };
            // In-process test hosts have no relay listeners.
            if listeners.is_empty() {
                return true;
            }
            let key = record.dial;
            let pending = listeners.into_iter().map(|mut rx| {
                Box::pin(async move {
                    rx.wait_for(|state| {
                        state
                            .as_ref()
                            .is_some_and(|keys| keys.contains(&key) == issuing)
                    })
                    .await
                    .map(|_| ())
                })
            });
            timeout(Duration::from_secs(5), async {
                if issuing {
                    futures_util::future::select_ok(pending).await.is_ok() && record.invite.live()
                } else {
                    futures_util::future::join_all(pending)
                        .await
                        .iter()
                        .all(Result::is_ok)
                }
            })
            .await
            .unwrap_or(false)
        }
    }

    pub(crate) fn rights(&self) -> Rights {
        self.share.registry.rights.clone()
    }

    #[cfg(test)]
    pub(crate) fn issue(&self, handle: String) -> anyhow::Result<(InviteId, Invite)> {
        self.issue_pinned(handle, None)
    }

    pub(crate) fn issue_pinned(
        &self,
        handle: String,
        pin: Option<StableNodeId>,
    ) -> anyhow::Result<(InviteId, Invite)> {
        self.share.registry.issue(handle, false, pin)
    }

    pub(crate) fn revoke(&self, query: &str) -> anyhow::Result<InviteId> {
        self.share.registry.revoke(query)
    }

    #[cfg(test)]
    pub(crate) fn first(&self) -> Option<duet_relay::local::LocalInvite> {
        self.share
            .registry
            .records
            .borrow()
            .first()
            .map(|r| r.invite.clone())
    }

    pub(crate) fn by_identity(&self, identity: &str) -> Option<duet_relay::local::LocalInvite> {
        self.share
            .registry
            .records
            .borrow()
            .iter()
            .find(|r| r.invite.id.to_string() == identity)
            .map(|r| r.invite.clone())
    }

    pub(crate) fn label(&self, id: InviteId) -> Option<String> {
        self.share
            .registry
            .records
            .borrow()
            .iter()
            .find(|r| r.invite.id == id)
            .map(|r| r.display.clone())
    }
}

/// Listen for `session`'s guests on `relays`; returns once at least one
/// relay listens, with the link to give guests.
pub(crate) async fn host(
    session: LocalSession,
    relays: Vec<Relay>,
    mode: Mode,
    pair: Option<String>,
) -> anyhow::Result<(Hosted, Invite)> {
    let (mut hosted, invite) = prepare(session, &relays, mode, pair)?;
    let (ready_tx, mut ready) = mpsc::channel(relays.len().max(1));
    for relay in &relays {
        let (published, rx) = watch::channel(None);
        hosted.published.push(rx);
        hosted.listeners.spawn(listen(
            relay.clone(),
            Arc::clone(&hosted.share),
            ready_tx.clone(),
            published,
        ));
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
    Ok((hosted, invite))
}

pub(crate) fn prepare(
    session: LocalSession,
    relays: &[Relay],
    mode: Mode,
    pair: Option<String>,
) -> anyhow::Result<(Hosted, Invite)> {
    prepare_for(
        session,
        Destination::Relays(relays.iter().map(|r| r.endpoint.clone()).collect()),
        mode,
        pair,
        None,
    )
}

fn prepare_for(
    session: LocalSession,
    destination: Destination,
    mode: Mode,
    pair: Option<String>,
    pin: Option<StableNodeId>,
) -> anyhow::Result<(Hosted, Invite)> {
    let route_key = relay_key()?;
    let keys = Keys::generate()?;
    let identity = keys.identity();
    let registry = Registry::new(
        session.clone(),
        mode,
        destination,
        client::route(&route_key),
        identity.fingerprint(),
    );
    let pairing = pair.is_some();
    let (_, invite) = registry.issue(pair.unwrap_or_else(|| "default".into()), pairing, pin)?;
    let share = Arc::new(Share {
        route: client::route(&route_key),
        route_key,
        hello: frame::encode(&identity.to_bytes())?,
        registry,
        keys,
        session,
    });
    Ok((
        Hosted {
            listeners: JoinSet::new(),
            published: Vec::new(),
            approval: Arc::new(tokio::sync::Semaphore::new(1)),
            files: Default::default(),
            share,
        },
        invite,
    ))
}

/// Keep listening on `relay` while the share lives, reconnecting with
/// backoff. The first attempt's outcome goes to `ready`.
async fn listen(
    relay: Relay,
    share: Arc<Share>,
    ready: mpsc::Sender<Result<(), String>>,
    published: watch::Sender<Published>,
) {
    let mut ready = Some(ready);
    let mut backoff = Duration::from_secs(1);
    while !share.session.is_expired() {
        let result = listen_once(&relay, &share, &mut ready, &published).await;
        published.send_replace(None);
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
    published: &watch::Sender<Published>,
) -> anyhow::Result<()> {
    relay.check_address().await?;
    let connection = client::reach_pinned(&relay.endpoint, relay.pin).await?;
    let mut listener = Listener::listen(connection, &share.route_key, b"").await?;
    let mut records = share.registry.records.subscribe();
    let keys = dial_keys(&mut records);
    timeout(HANDSHAKE, listener.set_dial_keys(keys.clone())).await??;
    published.send_replace(Some(keys));
    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok(())).await;
    }
    debug!(relay = %relay.endpoint, "listening");
    let mut guests = JoinSet::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_GUESTS));
    loop {
        tokio::select! {
            changed = records.changed() => {
                changed?;
                let keys = dial_keys(&mut records);
                timeout(HANDSHAKE,listener.set_dial_keys(keys.clone())).await??;
                published.send_replace(Some(keys));
            },
            pending = listener.next_stream() => {
                let pending = pending?;
                // Bound pending headers separately from admitted sessions.
                // A rejected fifth dial never takes a serving slot.
                if guests.len() >= MAX_GUESTS * 2 {
                    continue;
                }
                let share = Arc::clone(share);
                let slots = Arc::clone(&slots);
                guests.spawn(async move {
                    if let Err(error) = guest(pending, &share, &slots).await {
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
async fn guest(
    pending: Pending,
    share: &Share,
    slots: &tokio::sync::Semaphore,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE;
    let incoming = tokio::time::timeout_at(deadline, pending.incoming()).await??;
    accept(
        tokio::io::join(incoming.recv, incoming.send),
        incoming.key,
        share,
        slots,
        deadline,
    )
    .await
}

async fn accept<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    dial: sheprd_relay::wire::Key,
    share: &Share,
    slots: &tokio::sync::Semaphore,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    let _relay_slot = slots.try_acquire().context("relay full")?;
    let (tunnel, invite, _invite_slot) = tokio::time::timeout_at(
        deadline,
        handshake(io, dial, share.registry.lookup(&dial)?, share),
    )
    .await??;
    let _pump = AbortOnDrop(tunnel.task);
    serve_invite(share, tunnel.io, invite).await;
    Ok(())
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut io: S,
    dial: sheprd_relay::wire::Key,
    record: Record,
    share: &Share,
) -> anyhow::Result<(
    stream::Tunnel,
    duet_relay::local::LocalInvite,
    tokio::sync::OwnedSemaphorePermit,
)> {
    let invite_slot = record
        .slots
        .clone()
        .try_acquire_owned()
        .context("invite full")?;
    io.write_all(&share.hello).await?;
    io.flush().await?;
    let responder = Responder::session(&share.keys, share.route.as_bytes())?;
    let tunnel = tokio::select! {
        biased;
        () = record.invite.cancelled() => bail!("invite revoked"),
        accepted = stream::accept(io,&share.keys,responder,|remote|record.accepts(&dial,remote)) => accepted?,
    };
    anyhow::Ok((tunnel, record.invite, invite_slot))
}

async fn serve_invite(
    share: &Share,
    io: tokio::io::DuplexStream,
    invite: duet_relay::local::LocalInvite,
) {
    debug!("a guest joined over the end-to-end tunnel");
    tokio::select! {
        biased;
        () = invite.cancelled() => {},
        () = serve::connection(io, share.session.clone(),share.session.invited(invite.clone())) => {},
    }
}

#[cfg(test)]
mod tests;
