//! What the end-to-end tests share: the real `duet` binary as relay and
//! host, and a guest agent speaking plain HTTP MCP.

// Each test file uses only some of these.
#![allow(dead_code)]

use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T = ()> = std::result::Result<T, Error>;

pub const DUET: &str = env!("CARGO_BIN_EXE_duet");
pub const WAIT: Duration = Duration::from_secs(10);

/// A `duet` command that cannot find a pane, a Sheprd chat, or a relay
/// from the environment the tests run in (tmux, Herdr, CI).
pub fn duet() -> Command {
    let mut command = Command::new(DUET);
    for var in [
        "TMUX",
        "TMUX_PANE",
        "HERDR_PANE_ID",
        "HC_TERMINAL_ID",
        "REX_BLOCK",
        "SHEPRD_CHAT_ENDPOINT",
        "DUET_RELAY",
        "DUET_PUBLIC_URL",
    ] {
        command.env_remove(var);
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// Lines a child writes on a pipe, read in the background so it never
/// blocks on a full pipe.
pub fn lines(
    pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(pipe).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Wait for a line matching `find`.
pub async fn line_with<T>(
    rx: &mut mpsc::UnboundedReceiver<String>,
    find: impl Fn(&str) -> Option<T>,
) -> Result<T> {
    let found = tokio::time::timeout(WAIT, async {
        while let Some(line) = rx.recv().await {
            if let Some(found) = find(&line) {
                return Some(found);
            }
        }
        None
    })
    .await?;
    found.ok_or_else(|| "the process ended first".into())
}

/// The join link inside an invite banner.
pub fn join_link(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("fetch ")?;
    let (link, _) = rest.split_once(" and follow")?;
    Some(link.to_owned())
}

pub struct Relay {
    pub url: String,
    pub _child: Child,
}

pub async fn relay() -> Result<Relay> {
    let mut child = duet()
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = lines(child.stderr.take().ok_or("no stderr")?);
    let url = line_with(&mut stderr, |line| {
        line.strip_prefix("duet relay listening on ")
            .map(str::to_owned)
    })
    .await?;
    Ok(Relay { url, _child: child })
}

/// A guest agent: plain HTTP MCP calls on the link's endpoint, with the
/// guest's own token (`Mcp-Session-Id`) once it has joined.
pub struct Guest {
    pub client: reqwest::Client,
    pub link: String,
    pub mcp: String,
    pub token: Option<String>,
}

impl Guest {
    pub fn new(link: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            link: link.to_owned(),
            mcp: format!("{link}/mcp"),
            token: None,
        }
    }

    /// Connect as a new guest: `initialize`, keeping the token it returns.
    pub async fn join(link: &str) -> Result<Self> {
        let mut guest = Self::new(link);
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "e2e-guest" } },
        });
        let response = guest.client.post(&guest.mcp).json(&body).send().await?;
        let response = response.error_for_status()?;
        guest.token = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let init: Value = response.json().await?;
        if init["result"]["serverInfo"]["name"] != "duet" {
            return Err(format!("could not join: {init}").into());
        }
        if guest.token.is_none() {
            return Err("initialize returned no Mcp-Session-Id".into());
        }
        Ok(guest)
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let response = self.post(method, params).await?;
        Ok(response.error_for_status()?.json().await?)
    }

    pub async fn post(&self, method: &str, params: Value) -> Result<reqwest::Response> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut request = self.client.post(&self.mcp).json(&body);
        if let Some(token) = &self.token {
            request = request.header("mcp-session-id", token);
        }
        Ok(request.send().await?)
    }

    /// A tool call's text, and whether it was an error.
    pub async fn call(&self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let reply = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let result = &reply["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .ok_or_else(|| format!("no text in {reply}"))?;
        Ok((text.to_owned(), result["isError"] == true))
    }

    pub async fn ok(&self, name: &str, arguments: Value) -> Result<String> {
        let (text, is_error) = self.call(name, arguments).await?;
        if is_error {
            return Err(format!("{name} failed: {text}").into());
        }
        Ok(text)
    }

    pub async fn refused(&self, name: &str, arguments: Value) -> Result<String> {
        let (text, is_error) = self.call(name, arguments).await?;
        if !is_error {
            return Err(format!("{name} was let through: {text}").into());
        }
        Ok(text)
    }

    /// Poll a reading tool until its text contains `wanted`.
    pub async fn read_until(&self, tool: &str, wanted: &str) -> Result<String> {
        let mut text = String::new();
        for _ in 0..100 {
            text = self.ok(tool, json!({})).await?;
            if text.contains(wanted) {
                return Ok(text);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!("`{wanted}` never showed in {tool}: {text}").into())
    }

    /// Status of both the invite page and the MCP endpoint.
    pub async fn statuses(&self) -> Result<(u16, u16)> {
        let page = self.client.get(&self.link).send().await?.status();
        let mcp = self.post("ping", json!({})).await?.status();
        Ok((page.as_u16(), mcp.as_u16()))
    }

    /// Wait until the link is dead everywhere, as an unknown one would be.
    pub async fn wait_gone(&self) -> Result {
        let mut last = (0, 0);
        for _ in 0..100 {
            last = self.statuses().await?;
            if last == (404, 404) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(format!("the link still answers: {last:?}").into())
    }
}

pub struct Share {
    pub child: Child,
    pub link: String,
    pub stderr: mpsc::UnboundedReceiver<String>,
    /// The agent's screen, mirrored on stdout. Kept open: a closed pipe
    /// would end `duet share`.
    pub _stdout: mpsc::UnboundedReceiver<String>,
}

/// `duet share` with no terminal, running `script` under `sh`.
pub async fn share(relay: &Relay, mode: &str, ttl_minutes: &str, script: &str) -> Result<Share> {
    let options = ["--mode", mode, "--ttl-minutes", ttl_minutes];
    share_in(relay, &options, None, script).await
}

/// `duet share` with these options, started in `dir`.
pub async fn share_in(
    relay: &Relay,
    options: &[&str],
    dir: Option<&std::path::Path>,
    script: &str,
) -> Result<Share> {
    let mut command = duet();
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let mut child = command
        .arg("share")
        .args(options)
        .args(["--relay", &relay.url, "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = lines(child.stdout.take().ok_or("no stdout")?);
    let mut stderr = lines(child.stderr.take().ok_or("no stderr")?);
    let link = line_with(&mut stderr, join_link).await?;
    Ok(Share {
        child,
        link,
        stderr,
        _stdout: stdout,
    })
}

pub mod host_agent;
