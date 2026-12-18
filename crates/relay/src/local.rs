//! A session served in the host's own process, for transports whose relay
//! only carries ciphertext (Sheprd's): the host answers its guests' MCP
//! itself, with the same session and tools code this relay runs.
//!
//! The caller authenticates guests (the end-to-end handshake does), feeds
//! the session what a host would send on the `/host` WebSocket, and reads
//! guest requests from [`Opened::from_guests`] as it would read
//! [`RelayMessage`]s from a relay.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant as StdInstant},
};

use duet_protocol::{
    Mode,
    guest::{Guest, Role},
    identity::InviteId,
    usage::GuestUsage,
    wire::{HostMessage, RelayMessage, TermSize, View},
};
use serde_json::Value;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

use crate::{
    audit::Audit,
    changes::Change,
    client::Client,
    limits::{Bucket, GUEST_CALLS_PER_MINUTE},
    mcp,
    session::{Applied, Session, SharedSession, TO_HOST_QUEUE, lock},
    token::TokenHash,
};

/// The host reads guests' requests, audit entries and its own replies from
/// one queue, in order. Its replies (a guest list, a room echo) may take
/// these last places, which nothing a guest does can fill.
const REPLY_PLACES: usize = 8;

/// Audit entries take at most these first places; past them, entries are
/// dropped (their sequence numbers show the gap), as a relay drops them
/// past its own audit queue. Guests' requests keep `TO_HOST_QUEUE`.
const AUDIT_PLACES: usize = 32;

/// A session living in this process. Cheap to clone: every clone is the
/// same session.
#[derive(Clone)]
pub struct LocalSession {
    session: SharedSession,
    /// Fallback for callers with just one credential.
    calls: Arc<Mutex<Bucket>>,
}

/// A host-only record of a tailnet admission. Never part of a relay message.
#[derive(Clone)]
pub struct NodeJoin {
    pub sequence: u32,
    pub guest: String,
    pub origin: String,
}

/// A newly opened session, and the guest requests its host must answer.
pub struct Opened {
    pub session: LocalSession,
    pub from_guests: mpsc::Receiver<RelayMessage>,
}

/// Open a session as [`HostMessage::Open`] would on a relay.
#[must_use]
pub fn open(mode: Mode, ttl: Duration, size: TermSize, label: &str, view: View) -> Opened {
    let (to_host, from_guests) = mpsc::channel(AUDIT_PLACES + TO_HOST_QUEUE + REPLY_PLACES);
    // No link token here: the transport let the guest in. The hash is of
    // nothing anyone holds.
    let mut session = Session::new(
        label.to_owned(),
        mode,
        ttl,
        size,
        view,
        TokenHash::of(""),
        to_host.clone(),
    );
    session.keep_free_for_replies(REPLY_PLACES);
    // The host keeps the audit log, as a relay would send it: who joined
    // and every tool call, never content.
    session.audit =
        Audit::new("local".to_owned(), to_host).keeping_free(TO_HOST_QUEUE + REPLY_PLACES);
    Opened {
        session: LocalSession {
            session: Arc::new(Mutex::new(session)),
            calls: Arc::new(Mutex::new(Bucket::full(CALLS_BURST, StdInstant::now()))),
        },
        from_guests,
    }
}

/// Shared by every tunnel authenticated with the same credential.
/// The mode reader captures only host policy, never the session lock.
#[derive(Clone)]
pub struct LocalInvite {
    pub id: InviteId,
    calls: Arc<Mutex<Bucket>>,
    muted: Arc<std::sync::atomic::AtomicBool>,
    usage: Arc<watch::Sender<Option<GuestUsage>>>,
    revoked: Arc<watch::Sender<bool>>,
    replaced: Arc<watch::Sender<bool>>,
    node: Option<String>,
    mode: Arc<dyn Fn() -> Mode + Send + Sync>,
}

impl LocalInvite {
    pub fn new(id: InviteId, mode: impl Fn() -> Mode + Send + Sync + 'static) -> Self {
        Self {
            id,
            calls: Arc::new(Mutex::new(Bucket::full(CALLS_BURST, StdInstant::now()))),
            muted: Arc::default(),
            usage: Arc::new(watch::Sender::new(None)),
            revoked: Arc::new(watch::Sender::new(false)),
            replaced: Arc::new(watch::Sender::new(false)),
            node: None,
            mode: Arc::new(mode),
        }
    }

    #[must_use]
    pub fn usage(&self) -> Option<GuestUsage> {
        *self.usage.borrow()
    }

    pub(crate) fn muted(&self) -> bool {
        self.muted.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_usage(&self, usage: GuestUsage) {
        self.usage.send_replace(Some(usage));
    }

    #[must_use]
    pub fn live(&self) -> bool {
        !*self.revoked.borrow() && !*self.replaced.borrow()
    }

    /// Invite-scoped work survives replacement of a single connection.
    pub async fn wait_revoked(&self) {
        let _ = self.revoked.subscribe().wait_for(|v| *v).await;
    }

    pub async fn cancelled(&self) {
        let mut replaced = self.replaced.subscribe();
        tokio::select! {
            () = self.wait_revoked() => {},
            _ = replaced.wait_for(|v| *v) => {},
        }
    }

    /// A connection has its own lifetime but shares the invite's rights,
    /// revocation, mute, usage and request bucket.
    #[must_use]
    pub fn on_node(&self, id: &duet_protocol::identity::StableNodeId, display: &str) -> Self {
        use sha2::{Digest, Sha256};
        // Keep the invite and a short disambiguator even on bounded displays.
        // Only the full stable ID is used for admission.
        let tag = hex::encode(Sha256::digest(id.to_string()));
        let label = format!("{} {tag:.8} {display}", self.id);
        Self {
            node: Some(duet_protocol::guest::clean_guest_name(&label)),
            replaced: Arc::new(watch::Sender::new(false)),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn origin(&self) -> Option<&str> {
        self.node.as_deref()
    }

    #[must_use]
    pub fn revoked(&self) -> bool {
        *self.revoked.borrow()
    }

    pub(crate) fn mode(&self) -> Mode {
        (self.mode)()
    }
}

impl LocalSession {
    /// Invalidate the previous pairing tunnel even if it has yet to
    /// initialize. Serialize with join so no stale token survives the swap.
    pub fn replace_connection(&self, old: &LocalInvite) {
        let mut session = lock(&self.session);
        old.replaced.send_replace(true);
        for status in session.guests.list() {
            let guest = status.guest;
            if session
                .guests
                .invite(&guest.id)
                .is_some_and(|i| Arc::ptr_eq(&i.replaced, &old.replaced))
            {
                session.apply(HostMessage::Kick {
                    guest: guest.id.clone(),
                });
                let _ = session.notify(RelayMessage::GuestChanged {
                    guest,
                    change: duet_protocol::wire::GuestChange::Replaced,
                });
            }
        }
    }

    /// Serialize with room posts so a list barrier drains pre-mute posts.
    pub fn mute(&self, invite: &LocalInvite, muted: bool) {
        let _session = lock(&self.session);
        invite
            .muted
            .store(muted, std::sync::atomic::Ordering::Relaxed);
    }

    /// Read the oldest retained join after a display's cursor (initially zero).
    #[must_use]
    pub fn next_node_join(&self, after: u32) -> Option<NodeJoin> {
        lock(&self.session).guests.next_node_join(after)
    }

    #[must_use]
    pub fn invite_of(&self, guest: &str) -> Option<LocalInvite> {
        lock(&self.session)
            .guests
            .invite(guest)
            .filter(LocalInvite::live)
    }

    /// Serialize invalidation and removal with initialize, including a second
    /// initialize on a tunnel already in the session.
    pub fn revoke(&self, invite: &LocalInvite) {
        let mut session = lock(&self.session);
        invite.revoked.send_replace(true);
        for status in session.guests.list() {
            let guest = status.guest.id;
            if session
                .guests
                .invite(&guest)
                .is_some_and(|i| i.id == invite.id)
            {
                session.apply(HostMessage::Kick { guest });
            }
        }
    }

    /// Let at most `count` guests ever join, as `HostMessage::Open`'s
    /// `admit` does on a relay.
    pub fn admit_at_most(&self, count: u32) {
        lock(&self.session).guests.admit = Some(count);
    }

    /// Terminal output from the host, as a binary frame carries it. Output
    /// the emulator cannot take leaves a blank screen; this host's own
    /// terminal produced it, so the share goes on.
    pub fn output(&self, bytes: &[u8]) {
        if lock(&self.session).output(bytes).is_err() {
            tracing::debug!("terminal output broke the emulator; the screen starts over");
        }
    }

    /// A host control message. Answers for the host (its guest list) come
    /// back with the guests' requests. Returns `false` when it ends the
    /// session.
    pub fn apply(&self, message: HostMessage) -> bool {
        let mut guard = lock(&self.session);
        match guard.apply(message) {
            Applied::Continue => true,
            Applied::Reply(reply) => {
                if guard.reply(reply).is_err() {
                    tracing::debug!("the host's queue is full; its reply is dropped");
                }
                true
            },
            Applied::End => false,
        }
    }

    /// The host records the session: guests are told in `session_info`.
    pub fn set_recorded(&self, recorded: bool) {
        lock(&self.session).recorded = recorded;
    }

    /// The host stopped sharing: wake guests waiting for a change, since
    /// nothing will change again.
    pub fn end(&self) {
        lock(&self.session).changes.bump(Change::Ended);
    }

    /// When the session stops serving guests.
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        lock(&self.session).expires_at.into()
    }

    #[must_use]
    pub fn is_expired(&self) -> bool {
        lock(&self.session).is_expired()
    }

    /// One guest's connection, already authenticated by its transport. It
    /// joins on `initialize`, as on the relay's MCP endpoint, and leaves
    /// when the last clone is dropped.
    #[must_use]
    pub fn guest(&self) -> LocalGuest {
        self.connection(None)
    }

    #[must_use]
    pub fn invited(&self, invite: LocalInvite) -> LocalGuest {
        self.connection(Some(invite))
    }

    fn connection(&self, invite: Option<LocalInvite>) -> LocalGuest {
        LocalGuest {
            inner: Arc::new(Connection {
                session: Arc::clone(&self.session),
                joined: Mutex::new(None),
                calls: invite
                    .as_ref()
                    .map_or_else(|| self.calls.clone(), |i| i.calls.clone()),
                invite,
            }),
        }
    }
}

/// A guest connection to a [`LocalSession`]. Clones are the same guest.
#[derive(Clone)]
pub struct LocalGuest {
    inner: Arc<Connection>,
}

struct Connection {
    session: SharedSession,
    /// The guest and its token once it initialized.
    joined: Mutex<Option<(Guest, String)>>,
    invite: Option<LocalInvite>,
    calls: Arc<Mutex<Bucket>>,
}

/// A minute's worth of requests in a burst, then refilled evenly.
const CALLS_BURST: f64 = GUEST_CALLS_PER_MINUTE as f64;

impl Connection {
    fn joined(&self) -> std::sync::MutexGuard<'_, Option<(Guest, String)>> {
        self.joined
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One more request, or how many seconds until one is allowed.
    fn spend_call(&self) -> Result<(), u64> {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        calls
            .take(StdInstant::now(), CALLS_BURST / 60.0, CALLS_BURST)
            .map_err(|wait| wait.as_secs_f64().ceil().max(1.0) as u64)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some((guest, _)) = self.joined().take() {
            mcp::leave_guest(&self.session, guest);
        }
    }
}

impl LocalGuest {
    /// Answer one JSON-RPC message, as the relay's MCP endpoint would:
    /// `None` for a notification, or once the session expired.
    pub async fn mcp(&self, body: &[u8]) -> Option<String> {
        match &self.inner.invite {
            Some(invite) => tokio::select! {
                biased;
                () = invite.cancelled() => None,
                reply = self.answer(body) => reply.filter(|_|invite.live()),
            },
            None => self.answer(body).await,
        }
    }

    async fn answer(&self, body: &[u8]) -> Option<String> {
        let session = &self.inner.session;
        if lock(session).is_expired() {
            return None;
        }
        let request = match mcp::parse(body) {
            Ok(request) => request,
            Err(error) => return Some(error.to_string()),
        };
        if let Err(secs) = self.inner.spend_call() {
            let message = format!("Too many requests; try again in {secs} s.");
            return request
                .into_parts()
                .0
                .map(|id| mcp::reply_body(id, Err((mcp::REFUSED, message))).to_string());
        }
        let initialize = request.is_initialize();
        let (id, method, params) = request.into_parts();
        if initialize {
            let (reply, joined) = match mcp::join_guest(
                session,
                Client::TUNNEL,
                Role::Guest,
                id.unwrap_or(Value::Null),
                &params,
                self.inner.invite.clone(),
            ) {
                Ok((reply, guest, token)) => (reply, Some((guest, token))),
                Err((reply, _)) => (reply, None),
            };
            // A second initialize starts over as a new guest.
            let previous = std::mem::replace(&mut *self.inner.joined(), joined);
            if let Some((guest, _)) = previous {
                mcp::leave_guest(session, guest);
            }
            return Some(reply.to_string());
        }
        let token = self.inner.joined().as_ref().map(|(_, token)| token.clone());
        let guest = token.and_then(|token| mcp::guest_with(session, &token));
        let id = id?;
        let Some(guest) = guest else {
            let message = "Not a guest of this share: initialize first, or the host removed you.";
            return Some(mcp::reply_body(id, Err((mcp::REFUSED, message.into()))).to_string());
        };
        let call = mcp::Call {
            id,
            method: &method,
            params,
            size: body.len(),
        };
        Some(mcp::answer(session, &guest, Client::TUNNEL, call).await)
    }
}

#[cfg(test)]
mod tests {
    use duet_protocol::{
        Input,
        wire::{GuestChange, Outcome},
    };
    use serde_json::Value;

    use super::*;

    const SIZE: TermSize = TermSize { cols: 20, rows: 4 };
    const INIT: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientInfo":{"name":"claude-code"}}}"#;

    async fn call(guest: &LocalGuest, body: &str) -> Value {
        let reply = guest.mcp(body.as_bytes()).await.unwrap_or_default();
        serde_json::from_str(&reply).unwrap_or_default()
    }

    /// The next message for the host that is not an audit entry.
    async fn next(from_guests: &mut mpsc::Receiver<RelayMessage>) -> Option<RelayMessage> {
        loop {
            match from_guests.recv().await? {
                RelayMessage::Audit { .. } => {},
                other => return Some(other),
            }
        }
    }

    fn opened(mode: Mode, ttl: Duration) -> Opened {
        open(mode, ttl, SIZE, "claude", View::Screen)
    }

    #[tokio::test]
    async fn node_origin_is_only_visible_to_the_host() -> Result<(), &'static str> {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let invite =
            LocalInvite::new(InviteId(1), || Mode::Auto).on_node(&"nA".parse()?, "private-laptop");
        let origin = invite.origin().ok_or("missing origin")?.to_owned();
        let guest = session.invited(invite);
        call(&guest, INIT).await;
        let info = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"session_info"}}"#,
        )
        .await;
        call(&guest, r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"room_post","arguments":{"text":"hello"}}}"#).await;
        let mut audits = 0;
        let mut joined = false;
        while let Ok(message) = from_guests.try_recv() {
            if let RelayMessage::GuestChanged { guest, change } = message {
                assert_eq!(guest.client, "claude-code");
                joined = change == GuestChange::Joined;
            } else if let RelayMessage::Audit { entry } = message {
                assert!(
                    !serde_json::to_string(&entry)
                        .map_err(|_| "serialize audit")?
                        .contains("private-laptop")
                );
                assert_eq!(
                    entry.guest.ok_or("missing audit guest")?.client,
                    "claude-code"
                );
                audits += 1;
            }
        }
        assert!(joined);
        let join = session.next_node_join(0).ok_or("missing node join")?;
        assert_eq!(join.guest, "g1");
        assert_eq!(join.origin, origin);
        assert!(session.next_node_join(join.sequence).is_none());
        assert_eq!(audits, 3, "join and both tool calls");
        let reader = session.guest();
        call(&reader, INIT).await;
        let room = call(&reader, r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"room_read","arguments":{}}}"#).await;
        assert!(room.to_string().contains("hello"), "{room}");
        for reply in [room, info] {
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .ok_or("missing tool response")?;
            assert!(
                text.contains("claude-code") && !text.contains("private-laptop"),
                "{text}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn replacement_invalidates_only_the_old_connection_including_initialize()
    -> Result<(), &'static str> {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let invite = LocalInvite::new(InviteId(1), || Mode::Auto);
        let node = "nA".parse()?;
        let old = invite.on_node(&node, "laptop");
        let long = "same-long-device-name-that-exceeds-the-limit";
        assert_ne!(
            invite.on_node(&node, long).origin(),
            invite.on_node(&"nB".parse()?, long).origin()
        );
        let guest = session.invited(old.clone());
        assert!(call(&guest, INIT).await.get("result").is_some());
        assert!(
            session
                .next_node_join(0)
                .is_some_and(|join| join.guest == "g1"
                    && join.origin.starts_with("i1 ")
                    && join.origin.ends_with(" laptop"))
        );
        let _ = next(&mut from_guests).await;
        session.replace_connection(&old);
        assert!(!old.live() && !old.revoked());
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::GuestChanged {
                change: GuestChange::Replaced,
                guest,
            }) if guest.client == "claude-code"
        ));
        assert!(session.invite_of("g1").is_none());
        assert!(guest.mcp(INIT.as_bytes()).await.is_none());
        let new = session.invited(invite.on_node(&node, "laptop"));
        assert!(call(&new, INIT).await.get("result").is_some());
        session.revoke(&invite);
        assert!(new.mcp(INIT.as_bytes()).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn guests_join_then_read_the_screen() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        session.output(b"hello there");
        let guest = session.guest();
        let before = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        assert!(
            before.get("error").is_some(),
            "joined without initialize: {before}"
        );
        let init = call(&guest, INIT).await;
        let instructions = init["result"]["instructions"].as_str().unwrap_or_default();
        assert!(
            instructions.contains("inside <duet-untrusted> blocks"),
            "a standing reminder: {init}"
        );
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::GuestChanged {
                change: GuestChange::Joined,
                ..
            })
        ));
        let reply = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("hello there"), "{reply}");
        // Notifications get no answer.
        let none = guest
            .mcp(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        assert_eq!(none, None);
        // The host sees who is there, and the guest leaves with its tunnel.
        assert!(session.apply(HostMessage::ListGuests));
        let Some(RelayMessage::Guests { guests }) = next(&mut from_guests).await else {
            panic!("expected the guest list");
        };
        assert_eq!(guests.len(), 1);
        drop(guest);
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::GuestChanged {
                change: GuestChange::Left,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn tool_calls_are_audited_for_the_host() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_screen"}}"#,
        )
        .await;
        let mut audited = Vec::new();
        while let Ok(message) = from_guests.try_recv() {
            if let RelayMessage::Audit { entry } = message {
                audited.push(entry);
            }
        }
        assert_eq!(audited.len(), 2, "a join and a call: {audited:?}");
        assert!(
            audited
                .iter()
                .all(|entry| entry.from == "end-to-end tunnel")
        );
    }

    #[tokio::test]
    async fn a_kicked_guest_is_refused() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        assert!(session.apply(HostMessage::Kick { guest: "g1".into() }));
        let reply = call(&guest, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).await;
        assert!(reply.get("error").is_some(), "{reply}");
        // Locked: nobody new gets in.
        assert!(session.apply(HostMessage::Lock { locked: true }));
        let other = session.guest();
        let init = call(&other, INIT).await;
        assert!(init.get("error").is_some(), "{init}");
    }

    #[tokio::test]
    async fn a_session_for_one_guest_takes_no_second() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        session.admit_at_most(1);
        let first = call(&session.guest(), INIT).await;
        assert!(first.get("result").is_some(), "{first}");
        let second = call(&session.guest(), INIT).await;
        assert!(second.get("error").is_some(), "{second}");
    }

    #[tokio::test]
    async fn input_goes_to_the_host_and_waits_for_its_answer() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::Auto, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        let _joined = next(&mut from_guests).await;
        let task = {
            let guest = guest.clone();
            tokio::spawn(async move {
                call(
                    &guest,
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_prompt","arguments":{"text":"hi"}}}"#,
                )
                .await
            })
        };
        let Some(RelayMessage::Input {
            request_id, input, ..
        }) = next(&mut from_guests).await
        else {
            panic!("expected guest input");
        };
        assert_eq!(input, Input::Prompt { text: "hi".into() });
        assert!(session.apply(HostMessage::Done {
            request_id,
            outcome: Outcome::Denied,
            delivery: Default::default(),
            refusal: None,
        }));
        let reply = task.await.unwrap_or_default();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(!session.apply(HostMessage::Open {
            mode: Mode::Auto,
            ttl_secs: 1,
            size: SIZE,
            label: String::new(),
            view: View::Screen,
            admit: None,
            recorded: false,
            reviewers: false,
            host_page: false,
        }));
    }

    #[tokio::test]
    async fn the_room_works_over_the_tunnel() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        let _joined = next(&mut from_guests).await;
        let posted = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"room_post","arguments":{"text":"hello room"}}}"#,
        )
        .await;
        assert_eq!(posted["result"]["isError"], false, "{posted}");
        let Some(RelayMessage::Room { message }) = next(&mut from_guests).await else {
            panic!("expected the room message");
        };
        assert_eq!(message.text, "hello room");
        assert!(session.apply(HostMessage::RoomPost {
            text: "hi from the host".into(),
        }));
        let Some(RelayMessage::Room { message }) = next(&mut from_guests).await else {
            panic!("expected the host's post echoed");
        };
        assert_eq!(message.author, duet_protocol::room::Author::Host);
        let read = call(
            &guest,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"room_read","arguments":{"since":1}}}"#,
        )
        .await;
        let text = read["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("hi from the host") && !text.contains("hello room"),
            "{read}"
        );
        assert!(text.contains("<duet-untrusted source=\"room\">"), "{read}");
    }

    #[tokio::test]
    async fn an_expired_session_answers_nothing() {
        let opened = opened(Mode::Auto, Duration::ZERO);
        let reply = opened.session.guest().mcp(INIT.as_bytes()).await;
        assert_eq!(reply, None);
    }

    /// What the host's queue holds: audit entries, guest notes, and the
    /// host's guest lists.
    fn queued(from_guests: &mut mpsc::Receiver<RelayMessage>) -> (usize, usize, usize) {
        let (mut audits, mut notes, mut lists) = (0, 0, 0);
        while let Ok(message) = from_guests.try_recv() {
            match message {
                RelayMessage::Audit { .. } => audits += 1,
                RelayMessage::GuestNote { .. } => notes += 1,
                RelayMessage::Guests { .. } => lists += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        (audits, notes, lists)
    }

    const READ: &str =
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_screen"}}"#;
    const NOTE: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_message","arguments":{"text":"hi"}}}"#;

    #[tokio::test]
    async fn audit_entries_never_crowd_out_guests_or_the_hosts_replies() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::Auto, Duration::from_secs(60));
        let (reader, other) = (session.guest(), session.guest());
        call(&reader, INIT).await;
        call(&other, INIT).await;
        while from_guests.try_recv().is_ok() {}
        // Each read is audited, and the host reads nothing meanwhile.
        for _ in 0..100 {
            assert_eq!(call(&reader, READ).await["result"]["isError"], false);
        }
        let note = call(&other, NOTE).await;
        assert_eq!(note["result"]["isError"], false, "{note}");
        assert!(session.apply(HostMessage::ListGuests));
        let (audits, notes, lists) = queued(&mut from_guests);
        assert_eq!((audits, notes, lists), (AUDIT_PLACES, 1, 1));
    }

    #[tokio::test]
    async fn guests_never_take_the_places_kept_for_the_hosts_replies() {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::Auto, Duration::from_secs(60));
        let guest = session.guest();
        call(&guest, INIT).await;
        while from_guests.try_recv().is_ok() {}
        let mut busy = false;
        for _ in 0..100 {
            if call(&guest, NOTE).await["result"]["isError"] == true {
                busy = true;
                break;
            }
        }
        assert!(busy, "the queue fills up");
        assert!(session.apply(HostMessage::ListGuests));
        let (audits, notes, lists) = queued(&mut from_guests);
        assert_eq!(audits + notes, AUDIT_PLACES + TO_HOST_QUEUE);
        assert_eq!(lists, 1, "the host's own list still got through");
    }

    #[tokio::test]
    async fn a_guest_calling_too_fast_is_refused() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let guest = session.guest();
        let ping = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        call(&guest, INIT).await;
        // A minute's worth in a burst; the allowance refills as this runs.
        let mut answered = 1;
        let refused = loop {
            let reply = call(&guest, ping).await;
            if reply.get("error").is_some() || answered > 2 * GUEST_CALLS_PER_MINUTE {
                break reply;
            }
            answered += 1;
        };
        assert!(answered >= GUEST_CALLS_PER_MINUTE, "{answered} answered");
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("Too many requests"), "{refused}");
        // A notification gets no answer, refused or not.
        let none = guest
            .mcp(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        assert_eq!(none, None);
    }

    /// The allowance is the share's, not the tunnel's: a guest refused
    /// for calling too fast that dials again, or opens more tunnels, is
    /// still refused.
    #[tokio::test]
    async fn a_new_tunnel_gets_no_fresh_allowance() {
        let Opened {
            session,
            from_guests: _from_guests,
        } = opened(Mode::ReadOnly, Duration::from_secs(60));
        let ping = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        let mut answered = 0;
        // Each tunnel spends some, then dials again.
        let refused = 'dials: loop {
            let guest = session.guest();
            for n in 0..100 {
                let reply = call(&guest, if n == 0 { INIT } else { ping }).await;
                if reply.get("error").is_some() || answered > 2 * GUEST_CALLS_PER_MINUTE {
                    break 'dials reply;
                }
                answered += 1;
            }
        };
        assert!(answered < 2 * GUEST_CALLS_PER_MINUTE, "{answered} answered");
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("Too many requests"), "{refused}");
        let fresh = call(&session.guest(), INIT).await;
        let message = fresh["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("Too many requests"),
            "a new tunnel too: {fresh}"
        );
    }

    #[tokio::test]
    async fn invite_rate_survives_redial_and_revocation_is_selective() {
        let opened = opened(Mode::ReadOnly, Duration::from_secs(60));
        let session = opened.session;
        let a = LocalInvite::new(InviteId(1), || Mode::Auto);
        let b = LocalInvite::new(InviteId(2), || Mode::ReadOnly);
        let first = session.invited(a.clone());
        let sibling = session.invited(a.clone());
        let other = session.invited(b.clone());
        for guest in [&first, &sibling, &other] {
            assert!(call(guest, INIT).await.get("result").is_some());
        }
        assert_eq!(session.invite_of("g2").map(|i| i.id), Some(a.id));
        let ping = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        for _ in 0..2 * GUEST_CALLS_PER_MINUTE {
            if call(&first, ping).await.get("error").is_some() {
                break;
            }
        }
        drop(first);
        let redial = session.invited(a.clone());
        assert!(
            call(&redial, INIT).await["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Too many")
        );
        assert!(call(&other, ping).await.get("result").is_some());
        session.revoke(&a);
        assert!(session.invite_of("g2").is_none());
        assert!(sibling.mcp(ping.as_bytes()).await.is_none());
        assert!(session.invited(a).mcp(INIT.as_bytes()).await.is_none());
        assert!(call(&other, ping).await.get("result").is_some());
    }

    #[tokio::test]
    async fn revocation_cancels_an_in_flight_local_call() -> Result<(), Box<dyn std::error::Error>>
    {
        let Opened {
            session,
            mut from_guests,
        } = opened(Mode::Ask, Duration::from_secs(60));
        let invite = LocalInvite::new(InviteId(1), || Mode::Ask);
        let guest = session.invited(invite.clone());
        assert!(call(&guest, INIT).await.get("result").is_some());
        let _ = next(&mut from_guests).await;
        let pending = tokio::spawn(async move {
            guest.mcp(br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_prompt","arguments":{"text":"hello"}}}"#).await
        });
        assert!(matches!(
            next(&mut from_guests).await,
            Some(RelayMessage::Input { .. })
        ));
        session.revoke(&invite);
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(1), pending).await,
                Ok(Ok(None))
            ),
            "a revoked request still waited for approval"
        );
        Ok(())
    }
}
