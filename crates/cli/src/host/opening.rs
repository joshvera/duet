//! Opening a share: the session on a relay or end to end, the recording
//! started first and kept only where guests are told, and reaching the
//! relay.

use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use duet_protocol::{
    Mode,
    code::CodeAccess,
    wire::{HOST_PATH, HostMessage, MAX_FRAME_BYTES, RelayMessage, TermSize, View},
};
use duet_relay::owner::{self, OwnerKey};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use super::{
    Link, Socket, Via, printable,
    record::{NOT_TOLD, open_local},
};
use crate::{
    audit::AuditLog,
    code::{Code, Place},
    conn::Conn,
    e2e,
    guests::Kicked,
    page::Page,
    recording::{Recorder, Store},
    reviews::ReviewLog,
    rights::Rights,
    room::Room,
};

/// What a share offers, besides its mode.
#[derive(Clone, Debug, Default)]
pub(crate) struct Offer {
    /// Also a reviewer link.
    pub(crate) reviewers: bool,
    /// Whether guests may read code, read-only. Off unless asked for.
    pub(crate) code: CodeAccess,
    /// Where that code is: by default the git repository this process
    /// runs in.
    pub(crate) code_place: Place,
    /// At most this many guests ever join: the last one admitted closes
    /// the share in the same step (`HostMessage::Open`'s `admit`).
    pub(crate) admit: Option<u32>,
    pub(crate) pair: Option<String>,
}

/// Open a session where guests can reach it. With `record`, a recording
/// starts there first (a share that cannot record does not open), and the
/// session opens only where guests are told it is recorded.
pub(crate) async fn open(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: Option<Store>,
) -> anyhow::Result<Link> {
    let recorder = match &record {
        Some(store) => Some(
            Recorder::create(store, label, view, size)
                .await
                .context("could not start recording")?,
        ),
        None => None,
    };
    let recording = recorder.as_ref().map(|recorder| recorder.path().to_owned());
    let dir = std::env::current_dir().unwrap_or_default();
    let code = Arc::new(Code::at(offer.code, &dir, offer.code_place.clone()).await);
    // The share's end by this machine's clock, taken before the relay is
    // asked, and capped as a relay caps it: the link ends then whatever
    // the relay does. Sleep counts (`crate::clock`): a share gains no time
    // while the machine sleeps.
    let max_ttl = Duration::from_secs(crate::catalog::MAX_TTL_MINUTES * 60);
    let expires_at = crate::clock::now() + ttl.min(max_ttl);
    let opened = open_session(via, mode, ttl, size, label, view, offer, recorder.is_some()).await;
    let mut session = match opened {
        Ok(opened) => opened,
        Err(error) => {
            if let Some(recorder) = recorder {
                recorder.discard().await;
            }
            return Err(error);
        },
    };
    // Code access last, so the relay offers the code tools only to a host
    // that answers them; one that never says counts as off.
    let set_code = HostMessage::SetCode {
        code: code.access(),
    };
    if let Err(error) = session.conn.send(&set_code).await {
        if let Some(recorder) = recorder {
            recorder.discard().await;
        }
        return Err(error);
    }
    // Only a share that opened makes room: one that did not records
    // nothing, so it removes nothing either.
    let made_room = match (&record, &recording) {
        (Some(store), Some(path)) => store.make_room(path).unwrap_or_else(|error| {
            tracing::warn!("could not remove old recordings: {error:#}");
            Vec::new()
        }),
        _ => Vec::new(),
    };
    let rights = match &session.conn {
        Conn::Local { hosted, .. } => hosted.rights(),
        _ => Rights::new(mode),
    };
    let room = Room::new(rights.clone());
    if session.review_link.is_some() || matches!(session.conn, Conn::Local { .. }) {
        room.protect(secrecy::SecretString::from(session.join_link.clone()));
    }
    Ok(Link {
        conn: session.conn,
        join_link: session.join_link,
        review_link: session.review_link,
        screen: Default::default(),
        reviews: ReviewLog::default(),
        page: session.host_link.as_ref().map(|_| Page::new()),
        host_link: session.host_link,
        audit: AuditLog::default(),
        room,
        rights,
        lists: VecDeque::new(),
        kicked: Kicked::default(),
        idle: None,
        code,
        pair: None,
        pairing: None,
        watch: None,
        recorder,
        recording,
        made_room,
        close_by: None,
        expires_at,
        ended: tokio::sync::watch::Sender::new(false),
        handoff: super::handoff::State::default(),
    })
}

/// An open session: the connection to guests and its links.
pub(super) struct Session {
    conn: Conn,
    join_link: String,
    review_link: Option<String>,
    /// The host page's, when the relay serves one.
    host_link: Option<String>,
}

/// An end-to-end share's session, served here, with what `offer` caps:
/// at most `offer.admit` guests ever join, as a relay does with `admit`.
pub(super) fn local_session(
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: bool,
) -> duet_relay::local::Opened {
    let opened = open_local(mode, ttl, size, label, view, record);
    if let Some(count) = offer.admit {
        opened.session.admit_at_most(count);
    }
    opened
}

/// Open the session itself; see [`open`].
pub(super) async fn open_session(
    via: &Via,
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    offer: Offer,
    record: bool,
) -> anyhow::Result<Session> {
    let (relay, host_page, key) = match via {
        Via::Relay {
            url,
            host_page,
            owned,
        } => {
            let relay = url.trim_end_matches('/');
            let key = if *owned {
                Some(super::owner::key()?)
            } else {
                None
            };
            (relay, *host_page, key)
        },
        _ if offer.reviewers => {
            bail!("reviewer links need a duet relay for now")
        },
        local => {
            let pair = offer.pair.clone();
            let opened = local_session(mode, ttl, size, label, view, offer, record);
            let session = opened.session.clone();
            let (hosted, invite) = match local {
                Via::Sheprd(endpoints) => {
                    e2e::host(session, e2e::choose_relays(endpoints).await?, mode, pair).await?
                },
                Via::Tailnet(pin) => e2e::tailnet(session, mode, pair, pin.clone()).await?,
                Via::Relay { .. } => bail!("expected an encrypted route"),
            };
            let conn = Conn::Local {
                session: opened.session,
                from_guests: opened.from_guests,
                hosted,
            };
            return Ok(Session {
                conn,
                join_link: invite.to_string(),
                review_link: None,
                host_link: None,
            });
        },
    };
    let mut socket = connect(relay, key.as_ref()).await?;
    let open = HostMessage::Open {
        mode,
        ttl_secs: ttl.as_secs(),
        size,
        label: label.to_owned(),
        view,
        recorded: record,
        admit: offer.admit,
        reviewers: offer.reviewers,
        host_page,
    };
    send(&mut socket, &open).await?;
    let opened = opened(&mut socket, record, offer.reviewers, host_page).await;
    let (join_path, review_path, host_path) = match opened {
        Ok(paths) => paths,
        Err(error) => {
            let _ = socket.close(None).await;
            return Err(error);
        },
    };
    Ok(Session {
        conn: Conn::Relay(Box::new(socket)),
        join_link: format!("{relay}{join_path}"),
        review_link: review_path.map(|path| format!("{relay}{path}")),
        host_link: host_path.as_ref().map(|path| format!("{relay}{path}")),
    })
}

/// The relay's answer to `Open`, bound to what the host asked for. The
/// relay is untrusted: a host page or a reviewer link the host did not
/// ask for is refused, not served (a host page answers questions in the
/// person's place), and every link must have the shape an honest relay
/// gives it, since links are printed and handed to the host's agent.
/// Nothing the relay wrote is echoed unescaped.
async fn opened(
    socket: &mut Socket,
    record: bool,
    reviewers: bool,
    host_page: bool,
) -> anyhow::Result<(String, Option<String>, Option<String>)> {
    let text = match socket.next().await {
        Some(Ok(Message::Text(text))) => text,
        Some(Ok(_)) => bail!("the relay's first answer is not a duet message"),
        Some(Err(error)) => bail!(
            "the relay closed before opening the session: {}",
            printable(&error.to_string(), 200)
        ),
        None => bail!("the relay closed before opening the session"),
    };
    let message = serde_json::from_str(&text).map_err(|error| {
        anyhow::anyhow!(
            "the relay's first answer is not a duet message: {}",
            printable(&error.to_string(), 200)
        )
    })?;
    let (join_path, review_path, host_path) = match message {
        RelayMessage::Opened {
            join_path,
            review_path,
            host_path,
            recorded,
            ..
        } => {
            // A relay that predates recording ignores the flag and never
            // tells guests: recording there would be silent.
            if record && !recorded {
                bail!(NOT_TOLD);
            }
            (join_path, review_path, host_path)
        },
        RelayMessage::Error { message } => {
            bail!("relay refused the session: {}", printable(&message, 200))
        },
        _ => bail!("the relay's first answer is not the session it was asked to open"),
    };
    if host_path.is_some() && !host_page {
        bail!("the relay offered a host page the host did not ask for; not sharing through it");
    }
    if review_path.is_some() && !reviewers {
        bail!("the relay offered a reviewer link the host did not ask for; not sharing through it");
    }
    if reviewers && review_path.is_none() {
        bail!("the relay predates reviewer links; update it, or share without one");
    }
    link_path(&join_path, "j")?;
    if let Some(path) = &review_path {
        link_path(path, "j")?;
    }
    if let Some(path) = &host_path {
        link_path(path, "h")?;
    }
    Ok((join_path, review_path, host_path))
}

/// A link path as an honest relay makes it (`wire::join_path`,
/// `wire::host_path`): `/<kind>/<id>/<token>`, both lowercase hex of the
/// lengths a relay draws (16 and 32 today, with room to grow), so nothing
/// word-like rides into the agent's context on a link.
pub(super) fn link_path(path: &str, kind: &str) -> anyhow::Result<()> {
    let hex = |part: &str, len: std::ops::RangeInclusive<usize>| {
        len.contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let mut parts = path.strip_prefix('/').unwrap_or_default().split('/');
    let ok = parts.next() == Some(kind)
        && parts.next().is_some_and(|id| hex(id, 16..=32))
        && parts.next().is_some_and(|token| hex(token, 32..=64))
        && parts.next().is_none();
    if !ok {
        bail!("the relay answered with a link that is not a duet link; not sharing through it");
    }
    Ok(())
}

/// Reach the relay. With nothing listening on a loopback relay address,
/// start a relay there first: sharing on this machine needs no setup.
/// With the user's owner `key` (the default relay), the relay must prove it
/// holds it, the one started here included, or nothing is sent to it.
pub(super) async fn connect(
    relay: &str,
    key: Option<&(OwnerKey, PathBuf)>,
) -> anyhow::Result<Socket> {
    let ws_url = websocket_url(relay)?;
    let owner = key.map(|(key, _)| key);
    match attempt(&ws_url, owner).await {
        Ok(reached) => return reached.map_err(|error| not_ours(relay, error)),
        // The relay answered, and said no: a limit, most likely.
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            bail!("{}", refusal(&response))
        },
        Err(error) if loopback_listen_address(relay).is_none() => {
            return Err(error).with_context(|| format!("could not reach the relay at {relay}"));
        },
        Err(_) => {},
    }
    let listen = loopback_listen_address(relay).context("not a loopback relay")?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args(["relay", "--listen", &listen]);
    // The key goes only where a proof is ever asked for: the default
    // relay's address, even when the person named it (best effort then),
    // so a later default share can use this relay too. Elsewhere a relay
    // has no use for it.
    let key_file = match key {
        Some((_, path)) => Some(path.clone()),
        None if is_default_address(&listen) => super::owner::key().ok().map(|(_, path)| path),
        None => None,
    };
    if let Some(path) = key_file {
        command.arg("--owner-key-file").arg(path);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("could not start a local relay")?;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(reached) = attempt(&ws_url, owner).await {
            return reached.map_err(|error| not_ours(relay, error));
        }
    }
    bail!("started a local relay on {listen}, but it did not answer")
}

/// One try at the relay's host WebSocket. With `owner`, the relay must
/// answer a fresh nonce with its proof for the address this connection
/// reached (`duet_relay::owner`); one that does not is closed at once,
/// before anything is sent: the inner error.
async fn attempt(
    ws_url: &str,
    owner: Option<&OwnerKey>,
) -> Result<anyhow::Result<Socket>, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::{
        client::IntoClientRequest,
        http::{HeaderValue, header::InvalidHeaderValue},
    };
    let mut request = ws_url.into_client_request()?;
    let nonce = owner.map(|_| {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map(|()| hex::encode(random))
    });
    let nonce = match nonce {
        Some(Ok(nonce)) => Some(nonce),
        Some(Err(error)) => return Ok(Err(anyhow::anyhow!("no randomness: {error}"))),
        None => None,
    };
    if let Some(nonce) = &nonce {
        let value = HeaderValue::from_str(nonce).map_err(|error: InvalidHeaderValue| {
            tokio_tungstenite::tungstenite::Error::HttpFormat(error.into())
        })?;
        request.headers_mut().insert(owner::NONCE_HEADER, value);
    }
    let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES));
    let (mut socket, response) =
        tokio_tungstenite::connect_async_with_config(request, Some(config), false).await?;
    if let (Some(owner), Some(nonce)) = (owner, &nonce) {
        let proof = response
            .headers()
            .get(owner::PROOF_HEADER)
            .and_then(|proof| proof.to_str().ok());
        let dialled = match socket.get_ref() {
            tokio_tungstenite::MaybeTlsStream::Plain(stream) => stream.peer_addr().ok(),
            _ => None,
        };
        let proved = dialled.is_some_and(|dialled| {
            proof.is_some_and(|proof| owner.verifies(dialled, nonce, proof))
        });
        if !proved {
            let _ = socket.close(None).await;
            return Ok(Err(anyhow::anyhow!("it did not prove it is yours")));
        }
    }
    Ok(Ok(socket))
}

/// Why the default relay was not used. Naming the same address with
/// `--relay` would share with it unproven, so that is not suggested.
fn not_ours(relay: &str, error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "something answers at {relay} but is not your own duet relay ({error:#}): it may be \
         another user's program, or a relay an older duet started. Nothing was shared with \
         it. Stop it and share again (duet then starts its own), or share through a relay \
         you trust elsewhere with --relay"
    )
}

/// What answers at a relay, for `duet doctor`.
#[derive(Debug)]
pub(crate) enum Probe {
    /// It answers (and, when `owned`, proved it is the user's own).
    Reachable,
    /// Something answers on the default relay's address, but not the
    /// user's own relay: a share would refuse it.
    NotYours(String),
}

/// Check that a relay answers on its host WebSocket, without opening a
/// session or starting a local relay. The default relay (`owned`) must
/// also prove it is the user's own, as a share would ask; the owner key
/// is only read, never made, here.
pub(crate) async fn probe(relay: &str, owned: bool) -> anyhow::Result<Probe> {
    let key = if owned {
        Some(super::owner::existing_key()?)
    } else {
        None
    };
    probe_with(relay, key).await
}

/// [`probe`] with the owner key it needs: `Some(None)` for the default
/// relay when no key was made yet.
pub(super) async fn probe_with(
    relay: &str,
    key: Option<Option<OwnerKey>>,
) -> anyhow::Result<Probe> {
    let ws_url = websocket_url(relay.trim_end_matches('/'))?;
    let owner = match key {
        // No key yet: no relay of this user's was ever started, so
        // whatever answers is not theirs.
        Some(None) => {
            let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url).await?;
            let _ = socket.close(None).await;
            return Ok(Probe::NotYours("you have no owner key yet".into()));
        },
        Some(Some(key)) => Some(key),
        None => None,
    };
    match attempt(&ws_url, owner.as_ref()).await? {
        Ok(mut socket) => {
            let _ = socket.close(None).await;
            Ok(Probe::Reachable)
        },
        Err(error) => Ok(Probe::NotYours(format!("{error:#}"))),
    }
}

/// Whether a loopback `host:port` is the default relay's.
pub(super) fn is_default_address(listen: &str) -> bool {
    loopback_listen_address(crate::config::DEFAULT_RELAY).as_deref() == Some(listen)
}

/// Whether a relay URL is one `duet share` and `duet mcp` start on demand.
pub(crate) fn starts_on_demand(relay: &str) -> bool {
    loopback_listen_address(relay.trim_end_matches('/')).is_some()
}

/// What a relay that refused the connection said, safe to print.
pub(super) fn refusal(
    response: &tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>>,
) -> String {
    let body = response
        .body()
        .as_deref()
        .map(|body| printable(String::from_utf8_lossy(body).trim(), 200))
        .unwrap_or_default();
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|secs| format!(", retry in {secs} s"))
        .unwrap_or_default();
    format!(
        "the relay refused the session ({}{retry}): {body}",
        response.status()
    )
}

/// `host:port` for an `http://` relay on this machine.
pub(super) fn loopback_listen_address(relay: &str) -> Option<String> {
    let rest = relay.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    port.parse::<u16>().ok()?;
    matches!(host, "127.0.0.1" | "localhost" | "[::1]").then(|| authority.to_owned())
}

pub(super) async fn send(socket: &mut Socket, message: &HostMessage) -> anyhow::Result<()> {
    socket
        .send(Message::Text(serde_json::to_string(message)?.into()))
        .await?;
    Ok(())
}

pub(super) fn websocket_url(relay: &str) -> anyhow::Result<String> {
    let rest = if let Some(rest) = relay.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = relay.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("relay must be an http:// or https:// URL, got `{relay}`");
    };
    Ok(format!("{rest}{HOST_PATH}"))
}
