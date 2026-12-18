use std::{collections::VecDeque, process::Stdio, time::Duration};

use super::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};

/// How long the scripted person takes to answer a form.
const HUMAN_PACE: Duration = Duration::from_millis(700);

/// `duet mcp` driven over stdio, as a harness would: it answers duet's
/// elicitation forms with `answer` when it declared support for them, and
/// keeps what duet asked and noted.
pub struct HostAgent {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    /// The `elicitation/create` result to send back.
    pub answer: Value,
    /// Messages of the elicitation forms duet sent, oldest first.
    pub asked: VecDeque<String>,
    /// `notifications/message` texts.
    pub notes: Vec<String>,
    /// Guest prompts duet handed over with `duet/prompt` (a client that
    /// feeds its own conversation, like the pi extension).
    pub prompts: Vec<String>,
}

impl HostAgent {
    pub async fn start(relay: &Relay) -> Result<Self> {
        Self::start_with(&relay.url, duet()).await
    }

    pub async fn start_with(url: &str, mut command: Command) -> Result<Self> {
        let mut child = command
            .args(["mcp", "--relay", url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        Ok(Self {
            _child: child,
            stdin,
            stdout,
            next_id: 0,
            answer: json!({ "action": "decline" }),
            asked: VecDeque::new(),
            notes: Vec::new(),
            prompts: Vec::new(),
        })
    }

    /// `initialize`, saying whether this client shows elicitation forms.
    pub async fn initialize(&mut self, elicitation: bool) -> Result<Value> {
        let capabilities = if elicitation {
            json!({ "elicitation": {} })
        } else {
            json!({})
        };
        self.initialize_as("e2e-harness", capabilities).await
    }

    pub async fn initialize_as(&mut self, name: &str, capabilities: Value) -> Result<Value> {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "clientInfo": { "name": name, "version": "1.0.0" },
            "capabilities": capabilities,
        });
        self.rpc("initialize", params).await
    }

    pub async fn send(&mut self, message: &Value) -> Result {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        Ok(self.stdin.flush().await?)
    }

    /// Call `method` and wait for its reply, answering duet's own requests
    /// and keeping its notes meanwhile.
    pub async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.stdout.next_line())
                .await??
                .ok_or("duet mcp exited")?;
            let message: Value = serde_json::from_str(&line)?;
            match message["method"].as_str() {
                Some("elicitation/create") => {
                    let text = message["params"]["message"].as_str().unwrap_or_default();
                    self.asked.push_back(text.to_owned());
                    // At a person's pace: duet takes instant answers for
                    // a client answering by itself.
                    tokio::time::sleep(HUMAN_PACE).await;
                    let reply =
                        json!({ "jsonrpc": "2.0", "id": message["id"], "result": self.answer });
                    self.send(&reply).await?;
                },
                Some("notifications/message") => {
                    let text = message["params"]["data"].as_str().unwrap_or_default();
                    self.notes.push(text.to_owned());
                },
                Some("duet/prompt") => {
                    let text = message["params"]["text"].as_str().unwrap_or_default();
                    self.prompts.push(text.to_owned());
                    let reply = json!({
                        "jsonrpc": "2.0", "id": message["id"], "result": { "delivered": true },
                    });
                    self.send(&reply).await?;
                },
                Some(_) => {},
                None => {
                    assert_eq!(message["id"], id, "{message}");
                    return Ok(message);
                },
            }
        }
    }

    pub async fn call(&mut self, name: &str, arguments: Value) -> Result<(String, bool)> {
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
}
