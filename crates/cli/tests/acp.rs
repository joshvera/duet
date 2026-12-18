//! End to end: `duet acp` between this test, acting as the ACP client, and
//! a scripted ACP agent under `sh`, shared through a real relay; the test
//! is also the guest, over HTTP MCP. Everything stays on localhost.

use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::mpsc,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T = ()> = std::result::Result<T, Error>;

const DUET: &str = env!("CARGO_BIN_EXE_duet");
const WAIT: Duration = Duration::from_secs(10);

/// An ACP agent in a few lines of shell: one session, and every prompt
/// answered with who it thinks sent it.
const AGENT: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -nE 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s1"}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      case "$line" in *'<duet-guest-prompt from='*) who=guest ;; *) who=person ;; esac
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answered the %s"}}}}\n' "$who"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
  esac
done
"#;

fn duet() -> Command {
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
        "DUET_VIA",
    ] {
        command.env_remove(var);
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

fn lines(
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

async fn line_with<T>(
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

/// The ACP client: this test, on `duet acp`'s stdio.
struct Client {
    stdin: ChildStdin,
    stdout: mpsc::UnboundedReceiver<String>,
}

impl Client {
    async fn send(&mut self, message: Value) -> Result {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        Ok(())
    }

    /// The next message matching `find`, skipping others.
    async fn until(&mut self, find: impl Fn(&Value) -> bool) -> Result<Value> {
        line_with(&mut self.stdout, |line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .filter(|value| find(value))
        })
        .await
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        self.until(|m| m["id"] == id && m.get("method").is_none())
            .await
    }

    async fn prompt(&mut self, id: u64, text: &str) -> Result<Value> {
        let params = json!({ "sessionId": "s1", "prompt": [{ "type": "text", "text": text }] });
        self.request(id, "session/prompt", params).await
    }

    /// What duet says to a `/duet` command.
    async fn duet(&mut self, id: u64, text: &str) -> Result<String> {
        let params = json!({ "sessionId": "s1", "prompt": [{ "type": "text", "text": text }] });
        self.send(
            json!({ "jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params }),
        )
        .await?;
        let said = self
            .until(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
            .await?;
        self.until(|m| m["id"] == id).await?;
        Ok(said["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }

    /// Answer duet's next permission question.
    async fn answer(&mut self, option: &str) -> Result<Value> {
        let asked = self
            .until(|m| m["method"] == "session/request_permission")
            .await?;
        // As slow as a person: faster answers are not taken as theirs.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let result = json!({ "outcome": { "outcome": "selected", "optionId": option } });
        self.send(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": result }))
            .await?;
        Ok(asked)
    }
}

async fn guest_call(
    mcp: &str,
    token: &str,
    name: &str,
    arguments: Value,
) -> Result<(String, bool)> {
    let body = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                       "params": { "name": name, "arguments": arguments } });
    let reply: Value = reqwest::Client::new()
        .post(mcp)
        .header("mcp-session-id", token)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| format!("no text in {reply}"))?;
    Ok((text.to_owned(), reply["result"]["isError"] == true))
}

async fn join(mcp: &str) -> Result<String> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "acp-guest" } } });
    let response = reqwest::Client::new().post(mcp).json(&body).send().await?;
    let token = response
        .error_for_status()?
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    token.ok_or_else(|| "no guest token".into())
}

async fn read_until(mcp: &str, token: &str, wanted: &str) -> Result<String> {
    let mut text = String::new();
    for _ in 0..100 {
        text = guest_call(mcp, token, "read_conversation", json!({}))
            .await?
            .0;
        if text.contains(wanted) {
            return Ok(text);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("`{wanted}` never showed: {text}").into())
}

#[tokio::test]
async fn an_acp_session_is_shared_and_guest_prompts_are_asked_in_the_client() -> Result {
    let mut relay = duet()
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut relay_err = lines(relay.stderr.take().ok_or("no stderr")?);
    let url = line_with(&mut relay_err, |line| {
        line.strip_prefix("duet relay listening on ")
            .map(str::to_owned)
    })
    .await?;

    let mut acp: Child = duet()
        .args([
            "acp", "--mode", "ask", "--relay", &url, "--", "sh", "-c", AGENT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = lines(acp.stderr.take().ok_or("no stderr")?);
    let mut client = Client {
        stdin: acp.stdin.take().ok_or("no stdin")?,
        stdout: lines(acp.stdout.take().ok_or("no stdout")?),
    };
    // The agent's stderr is the client's log: it says where the link is,
    // never the link.
    let said = line_with(&mut stderr, |line| {
        line.contains("sharing").then(|| line.to_owned())
    })
    .await?;
    assert!(said.contains("/duet") && !said.contains("http"), "{said}");

    let init = client
        .request(1, "initialize", json!({ "protocolVersion": 1 }))
        .await?;
    assert_eq!(init["result"]["protocolVersion"], 1);
    let new = client
        .request(2, "session/new", json!({ "cwd": "/", "mcpServers": [] }))
        .await?;
    assert_eq!(new["result"]["sessionId"], "s1");
    let done = client.prompt(3, "hello agent").await?;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // `/duet` is the person's: duet answers it, with the link.
    // `/duet` gives the person the link; the share opens in the background.
    let mut link = None;
    for id in 4..40 {
        let said = client.duet(id, "/duet").await?;
        link = said.split_once("fetch ").and_then(|(_, rest)| {
            rest.split_once(" and follow")
                .map(|(link, _)| link.to_owned())
        });
        if link.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let link = link.ok_or("/duet never gave the link")?;
    let mcp = format!("{link}/mcp");
    // The private host page (#17), for the person alone: in `/duet`, which
    // neither the agent nor guests see, and never on stderr.
    let said = client.duet(41, "/duet").await?;
    let host_page = said
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with(&format!("{url}/h/")))
        .ok_or_else(|| format!("no host page in /duet: {said}"))?
        .to_owned();
    assert_eq!(reqwest::get(&host_page).await?.status(), 200);

    let token = join(&mcp).await?;
    let text = read_until(&mcp, &token, "answered the person").await?;
    // Wrapped as untrusted data, like every other source's conversation.
    assert!(
        text.contains("---\n<duet-untrusted source=\"conversation\">\n### Person\nhello agent"),
        "{text}"
    );
    assert!(text.trim_end().ends_with("</duet-untrusted>"), "{text}");
    assert!(
        !text.contains("/duet\n") && !text.contains("duet: sharing"),
        "{text}"
    );

    // A guest prompt is asked in the client's own dialog, then sent.
    let sending = tokio::spawn({
        let (mcp, token) = (mcp.clone(), token.clone());
        async move { guest_call(&mcp, &token, "send_prompt", json!({ "text": "add a test" })).await }
    });
    let asked = client.answer("duet-allow").await?;
    let title = asked["params"]["toolCall"]["title"]
        .as_str()
        .unwrap_or_default();
    assert!(
        title.contains("acp-guest") && title.ends_with("asks: add a test"),
        "{title}"
    );
    let (said, refused) = sending.await??;
    assert!(!refused, "{said}");
    let text = read_until(&mcp, &token, "answered the guest").await?;
    assert!(
        text.contains("### Guest acp-guest (g1) via duet\nadd a test"),
        "{text}"
    );

    // Refused in the client: nothing reaches the agent.
    let sending = tokio::spawn({
        let (mcp, token) = (mcp.clone(), token.clone());
        async move { guest_call(&mcp, &token, "send_prompt", json!({ "text": "push it" })).await }
    });
    client.answer("duet-refuse").await?;
    let (said, refused) = sending.await??;
    assert!(refused, "{said}");
    let text = guest_call(&mcp, &token, "read_conversation", json!({}))
        .await?
        .0;
    assert!(!text.contains("push it"), "{text}");

    // The person's controls, from the client.
    let said = client.duet(50, "/duet guests").await?;
    assert!(said.contains("acp-guest"), "{said}");
    let said = client.duet(51, "/duet mode read-only").await?;
    assert!(said.contains("read-only"), "{said}");
    let (said, refused) = guest_call(&mcp, &token, "send_prompt", json!({ "text": "hi" })).await?;
    assert!(refused && said.contains("read-only"), "{said}");

    // The client leaving ends the agent and duet.
    drop(client);
    let status = tokio::time::timeout(WAIT, acp.wait()).await??;
    assert!(status.success(), "{status}");
    // The client's log never held either link.
    while let Some(line) = stderr.recv().await {
        assert!(!line.contains(&url), "a link on stderr: {line}");
    }
    Ok(())
}

/// A git repository holding `where.txt`, which names it.
fn named_repo(name: &str) -> Result<std::path::PathBuf> {
    let dir = std::env::temp_dir().join(format!("duet-acp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("where.txt"), format!("this is {name}\n"))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &["commit", "-qm", "base"],
    ] {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
        }
    }
    Ok(dir)
}

/// Code reads follow the shared ACP session's working directory, never
/// the directory the client happened to start `duet acp` in.
#[tokio::test]
async fn acp_code_reads_come_from_the_shared_sessions_repository() -> Result {
    let started_in = named_repo("repo-a-other-project")?;
    let session_cwd = named_repo("repo-b-shared-session")?;
    let mut relay = duet()
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut relay_err = lines(relay.stderr.take().ok_or("no stderr")?);
    let url = line_with(&mut relay_err, |line| {
        line.strip_prefix("duet relay listening on ")
            .map(str::to_owned)
    })
    .await?;
    let mut acp: Child = duet()
        .current_dir(&started_in)
        .args([
            "acp", "--code", "on", "--relay", &url, "--", "sh", "-c", AGENT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut client = Client {
        stdin: acp.stdin.take().ok_or("no stdin")?,
        stdout: lines(acp.stdout.take().ok_or("no stdout")?),
    };
    client
        .request(1, "initialize", json!({ "protocolVersion": 1 }))
        .await?;
    let cwd = session_cwd.to_string_lossy().into_owned();
    client
        .request(2, "session/new", json!({ "cwd": cwd, "mcpServers": [] }))
        .await?;
    let mut link = None;
    for id in 3..40 {
        let said = client.duet(id, "/duet").await?;
        link = said.split_once("fetch ").and_then(|(_, rest)| {
            rest.split_once(" and follow")
                .map(|(link, _)| link.to_owned())
        });
        if link.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mcp = format!("{}/mcp", link.ok_or("/duet never gave the link")?);
    let token = join(&mcp).await?;
    let (read, refused) =
        guest_call(&mcp, &token, "read_file", json!({ "path": "where.txt" })).await?;
    assert!(!refused, "{read}");
    assert!(
        read.contains("this is repo-b-shared-session"),
        "the guest read another repository: {read}"
    );
    drop(client);
    let _ = tokio::time::timeout(WAIT, acp.wait()).await;
    let _ = std::fs::remove_dir_all(&started_in);
    let _ = std::fs::remove_dir_all(&session_cwd);
    Ok(())
}

/// `duet acp --record`: the client is told, guests are told, and the
/// recording keeps the conversation, the guest's request and its outcome,
/// and its end, though `duet acp` exits as soon as its client leaves.
#[tokio::test]
async fn a_recorded_acp_share_keeps_its_audit_trail_to_the_end() -> Result {
    let mut nonce = [0_u8; 6];
    getrandom::fill(&mut nonce)?;
    let data = std::env::temp_dir().join(format!("duet-e2e-acp-rec-{}", hex::encode(nonce)));
    let mut relay = duet()
        .env("XDG_DATA_HOME", &data)
        .args(["relay", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()?;
    let mut relay_err = lines(relay.stderr.take().ok_or("no stderr")?);
    let url = line_with(&mut relay_err, |line| {
        line.strip_prefix("duet relay listening on ")
            .map(str::to_owned)
    })
    .await?;
    let mut acp: Child = duet()
        .env("XDG_DATA_HOME", &data)
        .args(["acp", "--record", "--mode", "ask", "--relay", &url])
        .args(["--", "sh", "-c", AGENT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = lines(acp.stderr.take().ok_or("no stderr")?);
    let mut client = Client {
        stdin: acp.stdin.take().ok_or("no stdin")?,
        stdout: lines(acp.stdout.take().ok_or("no stdout")?),
    };
    let recording = line_with(&mut stderr, |line| {
        let (_, rest) = line.split_once("recording to ")?;
        rest.split_once(" (guests")
            .map(|(path, _)| std::path::PathBuf::from(path))
    })
    .await?;
    assert!(
        recording.starts_with(data.join("duet/recordings")),
        "{recording:?}"
    );
    client
        .request(1, "initialize", json!({ "protocolVersion": 1 }))
        .await?;
    client
        .request(2, "session/new", json!({ "cwd": "/", "mcpServers": [] }))
        .await?;
    client.prompt(3, "hello agent").await?;
    let mut said = String::new();
    for id in 4..40 {
        said = client.duet(id, "/duet").await?;
        if said.contains("fetch ") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(said.contains("The share is recorded to"), "{said}");
    let link = said
        .split_once("fetch ")
        .and_then(|(_, rest)| rest.split_once(" and follow"))
        .map(|(link, _)| link.to_owned())
        .ok_or_else(|| format!("no link in {said}"))?;
    let mcp = format!("{link}/mcp");
    let token = join(&mcp).await?;
    let (info, _) = guest_call(&mcp, &token, "session_info", json!({})).await?;
    assert!(info.contains(r#""recorded":true"#), "{info}");
    let sending = tokio::spawn({
        let (mcp, token) = (mcp.clone(), token.clone());
        async move { guest_call(&mcp, &token, "send_prompt", json!({ "text": "add a test" })).await }
    });
    client.answer("duet-allow").await?;
    let (said, refused) = sending.await??;
    assert!(!refused, "{said}");
    read_until(&mcp, &token, "answered the guest").await?;

    drop(client);
    let status = tokio::time::timeout(WAIT, acp.wait()).await??;
    assert!(status.success(), "{status}");
    let recorded = std::fs::read_to_string(&recording)?;
    for line in [
        "answered the person",
        "guest acp-guest (g1) joined",
        "guest acp-guest (g1) request 1: send prompt",
        "request 1: done",
        "answered the guest",
        "the share ended",
    ] {
        assert!(recorded.contains(line), "missing {line:?} in {recorded}");
    }
    let _ = relay.kill().await;
    let _ = std::fs::remove_dir_all(&data);
    Ok(())
}
