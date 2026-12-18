//! One guest's MCP over its tunnel: JSON-RPC lines in, answers out, each
//! answered by the session's own tools, several at once so a call waiting
//! on the supervisor does not hold up the others.

use std::sync::Arc;

use duet_relay::local::LocalSession;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

use super::lines::read_line;

/// Requests one guest may have waiting at once.
const IN_FLIGHT: usize = 8;

/// Serve `session` over `io` until the guest leaves or the share expires.
#[cfg(test)]
pub(crate) async fn serve<S>(io: S, session: LocalSession)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // This tunnel is one guest: it joins on `initialize`, and leaves when
    // the tunnel and its calls are gone.
    let guest = session.guest();
    connection(io, session, guest).await
}

pub(super) async fn connection<S>(
    io: S,
    session: LocalSession,
    guest: duet_relay::local::LocalGuest,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, mut write) = tokio::io::split(io);
    let mut reader = BufReader::new(read);
    let (replies_tx, mut replies) = mpsc::channel::<String>(IN_FLIGHT);
    let in_flight = Arc::new(Semaphore::new(IN_FLIGHT));
    let mut calls = JoinSet::new();
    let expiry = tokio::time::sleep_until(session.expires_at());
    tokio::pin!(expiry);
    // After the guest stops sending, answers still due are written.
    let mut open = true;
    while open || !calls.is_empty() {
        tokio::select! {
            () = &mut expiry => break,
            line = read_line(&mut reader), if open => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        open = false;
                        continue;
                    },
                    Err(_) => break,
                };
                // A join is answered before anything after it runs, as a
                // guest's later calls depend on it.
                if is_initialize(&line) {
                    if let Some(reply) = guest.mcp(&line).await
                        && write_reply(&mut write, reply).await.is_err()
                    {
                        return;
                    }
                    continue;
                }
                // Waiting here, not refusing: a guest past the limit is
                // slowed down, and replies keep flowing meanwhile.
                let Ok(permit) = Arc::clone(&in_flight).acquire_owned().await else {
                    break;
                };
                let guest = guest.clone();
                let replies_tx = replies_tx.clone();
                calls.spawn(async move {
                    if let Some(reply) = guest.mcp(&line).await {
                        let _ = replies_tx.send(reply).await;
                    }
                    drop(permit);
                });
            },
            Some(reply) = replies.recv() => {
                if write_reply(&mut write, reply).await.is_err() {
                    return;
                }
            },
            Some(_) = calls.join_next() => {},
        }
    }
    while let Ok(reply) = replies.try_recv() {
        if write_reply(&mut write, reply).await.is_err() {
            return;
        }
    }
    let _ = write.shutdown().await;
}

fn is_initialize(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .is_ok_and(|message| message["method"] == "initialize")
}

async fn write_reply<W: AsyncWrite + Unpin>(write: &mut W, reply: String) -> std::io::Result<()> {
    let mut reply = reply.into_bytes();
    reply.push(b'\n');
    write.write_all(&reply).await?;
    write.flush().await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use duet_protocol::{
        Mode,
        wire::{TermSize, View},
    };
    use serde_json::Value;
    use tokio::io::{AsyncWriteExt, BufReader};

    use super::*;

    #[tokio::test]
    async fn guests_call_tools_over_lines() -> anyhow::Result<()> {
        let opened = duet_relay::local::open(
            Mode::ReadOnly,
            Duration::from_secs(60),
            TermSize { cols: 20, rows: 3 },
            "claude",
            View::Screen,
        );
        opened.session.output(b"on screen");
        let (guest, host) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(host, opened.session.clone()));
        let (read, mut write) = tokio::io::split(guest);
        let mut reader = BufReader::new(read);
        write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"test\"}}}\n\
                  {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
                  {\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"read_screen\"}}\n",
            )
            .await?;
        let _initialized = read_line(&mut reader).await?;
        let line = read_line(&mut reader).await?.unwrap_or_default();
        let reply: Value = serde_json::from_slice(&line)?;
        assert_eq!(reply["id"], 7, "the notification got no answer: {reply}");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("on screen"), "{reply}");
        Ok(())
    }
}
