//! `duet mcp`'s side of a two-way JSON-RPC connection over stdio.
//!
//! The client (the harness) calls tools; duet also sends it requests of its
//! own (`elicitation/create`) and notifications (`notifications/message`,
//! Claude Code channel events). One writer task owns stdout and every
//! outgoing line goes through it; the reader hands responses to the
//! request waiting for them, by id, so tool calls keep being served while
//! a question waits for the person.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};

use crate::catalog::DuetCommand;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

/// Outgoing lines waiting for the writer.
const OUTGOING: usize = 64;

/// What the client said about itself in `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Client {
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    /// It takes `elicitation/create` requests in form mode.
    pub(crate) elicitation_form: bool,
    /// It feeds duet its own conversation and takes guest prompts
    /// (`client_source`).
    pub(crate) feeds_source: bool,
    /// How its user types duet's command: `$duet` in Codex, else `/duet`.
    pub(crate) command: DuetCommand,
}

impl Client {
    /// Read `initialize` params. An `elicitation` capability with neither
    /// `form` nor `url` is the older spelling of form support.
    pub(crate) fn from_initialize(params: &Value) -> Self {
        let info = &params["clientInfo"];
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let elicitation = &params["capabilities"]["elicitation"];
        let elicitation_form = elicitation.is_object()
            && (elicitation.get("form").is_some() || elicitation.get("url").is_none());
        let name = text(&info["name"]);
        Self {
            command: DuetCommand::of_client(name.as_deref()),
            name,
            version: text(&info["version"]),
            elicitation_form,
            feeds_source: params["capabilities"]["experimental"][crate::client_source::CAPABILITY]
                .is_object(),
        }
    }
}

/// Why a request to the client got no result.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PeerError {
    #[error("the client did not answer in time")]
    Timeout,
    #[error("the MCP connection closed")]
    Closed,
    #[error("the client answered with an error: {0}")]
    Refused(String),
}

type Reply = Result<Value, PeerError>;

/// A handle to the connection; cheap to clone.
#[derive(Clone)]
pub(crate) struct Peer(Arc<Inner>);

struct Inner {
    out: mpsc::Sender<Value>,
    pending: Mutex<HashMap<String, oneshot::Sender<Reply>>>,
    next_id: AtomicU64,
    client: Mutex<Client>,
    /// The client asked, with `logging/setLevel`, for nothing below warning.
    quiet: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A response consumes its entry in resolve. Otherwise the caller timed
/// out or withdrew the request, for example after a local pane answered.
struct Pending<'a> {
    peer: &'a Peer,
    id: String,
    dialog: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let unanswered = locked(&self.peer.0.pending).remove(&self.id).is_some();
        if unanswered && self.dialog {
            self.peer
                .notify("notifications/cancelled", json!({"requestId": self.id}));
        }
    }
}

impl Peer {
    /// A peer writing to `output`, and the receiver of incoming requests
    /// and notifications read from `input`. Both tasks end with the
    /// connection.
    pub(crate) fn spawn(
        input: impl AsyncBufRead + Unpin + Send + 'static,
        output: impl AsyncWrite + Unpin + Send + 'static,
    ) -> (Self, mpsc::Receiver<Value>) {
        let (out, outgoing) = mpsc::channel(OUTGOING);
        let peer = Self(Arc::new(Inner {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            client: Mutex::new(Client::default()),
            quiet: AtomicBool::new(false),
        }));
        tokio::spawn(write_lines(outgoing, output));
        let (requests_tx, requests) = mpsc::channel(16);
        tokio::spawn(peer.clone().read_lines(input, requests_tx));
        (peer, requests)
    }

    pub(crate) fn set_client(&self, client: Client) {
        *locked(&self.0.client) = client;
    }

    pub(crate) fn client(&self) -> Client {
        locked(&self.0.client).clone()
    }

    /// Follow `logging/setLevel`: notes go out at `notice`.
    pub(crate) fn set_log_level(&self, level: &str) {
        let quiet = !matches!(level, "debug" | "info" | "notice");
        self.0.quiet.store(quiet, Ordering::Relaxed);
    }

    /// Whether the client wants `notice` log messages.
    pub(crate) fn logs_notices(&self) -> bool {
        !self.0.quiet.load(Ordering::Relaxed)
    }

    /// The sender every outgoing line goes through, for code that builds
    /// whole messages itself (Claude Code channels).
    pub(crate) fn sender(&self) -> mpsc::Sender<Value> {
        self.0.out.clone()
    }

    /// Answer a request from the client.
    pub(crate) async fn reply(&self, id: Value, result: Result<Value, String>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": message },
            }),
        };
        let _ = self.0.out.send(message).await;
    }

    /// Send a notification without waiting; dropped if the writer is full.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        let _ = self
            .0
            .out
            .try_send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Send a request to the client and wait for its result.
    pub(crate) async fn request(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        let id = format!(
            "duet-{}",
            self.0.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let permit = self.0.out.reserve().await.map_err(|_| PeerError::Closed)?;
        let (tx, rx) = oneshot::channel();
        locked(&self.0.pending).insert(id.clone(), tx);
        permit.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let _pending = Pending {
            peer: self,
            id,
            dialog: method == "elicitation/create",
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(PeerError::Closed),
            Err(_) => Err(PeerError::Timeout),
        }
    }

    /// Hand a response to the request waiting for it. `false` when the
    /// message is not a response (it has a method, or no id).
    fn resolve(&self, message: &Value) -> bool {
        if message.get("method").is_some() {
            return false;
        }
        let Some(id) = message.get("id") else {
            return false;
        };
        // Ours are strings; a number cannot match, and is dropped.
        let waiting = id
            .as_str()
            .and_then(|id| locked(&self.0.pending).remove(id));
        if let Some(waiting) = waiting {
            let reply = match message.get("error") {
                Some(error) => Err(PeerError::Refused(
                    error["message"]
                        .as_str()
                        .unwrap_or("unknown error")
                        .to_owned(),
                )),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = waiting.send(reply);
        }
        true
    }

    async fn read_lines(self, input: impl AsyncBufRead + Unpin, requests: mpsc::Sender<Value>) {
        let mut lines = input.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if !self.resolve(&message) && requests.send(message).await.is_err() {
                break;
            }
        }
        // Wake every request still waiting: nobody will answer it now.
        locked(&self.0.pending).clear();
    }
}

async fn write_lines(mut outgoing: mpsc::Receiver<Value>, mut output: impl AsyncWrite + Unpin) {
    while let Some(message) = outgoing.recv().await {
        let Ok(mut line) = serde_json::to_string(&message) else {
            continue;
        };
        line.push('\n');
        if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tokio::io::{BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};

    use super::*;

    /// The client's end of a peer under test: lines duet wrote, and a way
    /// to write lines to duet.
    pub(crate) struct FakeClient {
        pub(crate) from_duet: Lines<BufReader<ReadHalf<DuplexStream>>>,
        pub(crate) to_duet: WriteHalf<DuplexStream>,
    }

    impl FakeClient {
        pub(crate) async fn next(&mut self) -> anyhow::Result<Value> {
            let line = tokio::time::timeout(Duration::from_secs(5), self.from_duet.next_line())
                .await??
                .ok_or_else(|| anyhow::anyhow!("duet closed"))?;
            Ok(serde_json::from_str(&line)?)
        }

        pub(crate) async fn send(&mut self, message: Value) -> anyhow::Result<()> {
            self.to_duet
                .write_all(format!("{message}\n").as_bytes())
                .await?;
            Ok(self.to_duet.flush().await?)
        }
    }

    /// A peer wired to a fake client, and the requests the peer receives.
    pub(crate) fn pair() -> (Peer, mpsc::Receiver<Value>, FakeClient) {
        let (duet_side, client_side) = tokio::io::duplex(64 * 1024);
        let (duet_read, duet_write) = tokio::io::split(duet_side);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (peer, requests) = Peer::spawn(BufReader::new(duet_read), duet_write);
        let client = FakeClient {
            from_duet: BufReader::new(client_read).lines(),
            to_duet: client_write,
        };
        (peer, requests, client)
    }

    #[test]
    fn reads_client_capabilities() {
        let params = json!({
            "clientInfo": { "name": "claude-code", "version": "2.1.318" },
            "capabilities": { "elicitation": {} },
        });
        let client = Client::from_initialize(&params);
        assert_eq!(client.name.as_deref(), Some("claude-code"));
        assert_eq!(client.version.as_deref(), Some("2.1.318"));
        assert!(client.elicitation_form);
        let url_only = json!({ "capabilities": { "elicitation": { "url": {} } } });
        assert!(!Client::from_initialize(&url_only).elicitation_form);
        let both = json!({ "capabilities": { "elicitation": { "form": {}, "url": {} } } });
        assert!(Client::from_initialize(&both).elicitation_form);
        assert!(!Client::from_initialize(&json!({})).elicitation_form);
        assert!(!client.feeds_source);
        let pi = json!({ "capabilities": { "experimental": { "duet/source": {} } } });
        assert!(Client::from_initialize(&pi).feeds_source);
    }

    #[test]
    fn codex_declares_forms_and_older_codex_does_not() {
        // Codex 0.171's TUI, as it sent it on 2026-11-28.
        let tui = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {
                "experimental": { "codex/auth-change": {} },
                "extensions": { "openai/elicitation": {} },
                "elicitation": { "form": {}, "url": {} },
            },
            "clientInfo": { "name": "codex-mcp-client", "title": "Codex", "version": "0.171.0" },
        });
        let client = Client::from_initialize(&tui);
        assert_eq!(client.name.as_deref(), Some("codex-mcp-client"));
        assert!(client.elicitation_form);
        assert_eq!(client.command, DuetCommand::Skill);
        // A Codex that declares no elicitation is never asked.
        let older = json!({
            "capabilities": {},
            "clientInfo": { "name": "codex-mcp-client", "version": "0.40.0" },
        });
        assert!(!Client::from_initialize(&older).elicitation_form);
    }

    #[tokio::test]
    async fn requests_match_responses_while_requests_keep_coming() -> anyhow::Result<()> {
        let (peer, mut requests, mut client) = pair();
        let asking = tokio::spawn({
            let peer = peer.clone();
            async move {
                peer.request("elicitation/create", json!({}), Duration::from_secs(5))
                    .await
            }
        });
        let sent = client.next().await?;
        assert_eq!(sent["method"], "elicitation/create");
        // The client calls a tool before answering: it is passed on.
        client
            .send(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" }))
            .await?;
        let request = requests
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("none"))?;
        assert_eq!(request["id"], 7);
        peer.reply(json!(7), Ok(json!({ "tools": [] }))).await;
        assert_eq!(client.next().await?["id"], 7);
        // An answer to an id nobody waits for is dropped, not passed on.
        client
            .send(json!({ "jsonrpc": "2.0", "id": "duet-99", "result": {} }))
            .await?;
        client
            .send(json!({ "jsonrpc": "2.0", "id": sent["id"], "result": { "action": "accept" } }))
            .await?;
        assert_eq!(asking.await??, json!({ "action": "accept" }));
        assert!(requests.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn requests_time_out_and_fail_when_the_client_errs() -> anyhow::Result<()> {
        let (peer, _requests, mut client) = pair();
        let waited = peer
            .request("elicitation/create", json!({}), Duration::from_millis(20))
            .await;
        assert_eq!(waited, Err(PeerError::Timeout));
        let expired = client.next().await?;
        let cancelled = client.next().await?;
        assert_eq!(cancelled["method"], "notifications/cancelled");
        assert_eq!(cancelled["params"]["requestId"], expired["id"]);
        let asking = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("x", json!({}), Duration::from_secs(5)).await }
        });
        let sent = client.next().await?;
        client
            .send(json!({ "jsonrpc": "2.0", "id": sent["id"], "error": { "code": -1, "message": "no" } }))
            .await?;
        assert_eq!(asking.await?, Err(PeerError::Refused("no".into())));
        Ok(())
    }

    #[tokio::test]
    async fn a_closed_connection_wakes_waiting_requests() -> anyhow::Result<()> {
        let (peer, _requests, client) = pair();
        let asking = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("x", json!({}), Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(client);
        assert_eq!(asking.await?, Err(PeerError::Closed));
        Ok(())
    }
}
