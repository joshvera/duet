//! How a host's [`crate::host::Link`] reaches its guests: a duet relay's
//! `/host` WebSocket, or a session served in this process to guests who
//! reach it end to end through Sheprd's relays.

use duet_protocol::wire::{HostMessage, RelayMessage};
use duet_relay::local::LocalSession;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::{e2e::Hosted, host::Socket};

pub(crate) enum Conn {
    Relay(Box<Socket>),
    /// The session's guest MCP runs here; `hosted` listens for guests and
    /// stops with it.
    Local {
        session: LocalSession,
        from_guests: mpsc::Receiver<RelayMessage>,
        hosted: Hosted,
    },
    /// A connection that fails every send, or never finishes one, for
    /// tests of how a link ends.
    #[cfg(test)]
    Fake {
        fails: bool,
    },
}

impl Conn {
    pub(crate) async fn send(&mut self, message: &HostMessage) -> anyhow::Result<()> {
        match self {
            Self::Relay(socket) => {
                socket
                    .send(Message::Text(serde_json::to_string(message)?.into()))
                    .await?;
            },
            Self::Local {
                session, hosted, ..
            } => {
                if let HostMessage::Usage { guest, usage } = message
                    && let Some(invite) = hosted.by_identity(guest)
                {
                    invite.set_usage(*usage);
                    return Ok(());
                }
                if let HostMessage::RoomMute { guest, muted } = message
                    && let Some(invite) = hosted.by_identity(guest)
                {
                    session.mute(&invite, *muted);
                    return Ok(());
                }
                if !session.apply(message.clone()) {
                    anyhow::bail!("the session refused the message");
                }
            },
            #[cfg(test)]
            Self::Fake { fails } => Self::fake(*fails).await?,
        }
        Ok(())
    }

    pub(crate) async fn output(&mut self, bytes: Vec<u8>) -> anyhow::Result<()> {
        match self {
            Self::Relay(socket) => socket.send(Message::Binary(bytes.into())).await?,
            Self::Local { session, .. } => session.output(&bytes),
            #[cfg(test)]
            Self::Fake { fails } => Self::fake(*fails).await?,
        }
        Ok(())
    }

    #[cfg(test)]
    async fn fake(fails: bool) -> anyhow::Result<()> {
        if fails {
            anyhow::bail!("the fake relay is gone");
        }
        std::future::pending().await
    }

    /// The next guest request; `None` once the relay is gone or the share
    /// expired. Cancel-safe.
    pub(crate) async fn recv(&mut self) -> Option<RelayMessage> {
        match self {
            Self::Relay(socket) => loop {
                match socket.next().await? {
                    Ok(Message::Text(text)) => {
                        if let Ok(message) = serde_json::from_str(&text) {
                            return Some(message);
                        }
                    },
                    Ok(_) => {},
                    Err(_) => return None,
                }
            },
            Self::Local {
                session,
                from_guests,
                hosted,
            } => {
                tokio::select! {
                    () = hosted.stopped() => None,
                    message = from_guests.recv() => message,
                    () = tokio::time::sleep_until(session.expires_at()) => None,
                }
            },
            #[cfg(test)]
            Self::Fake { .. } => std::future::pending().await,
        }
    }

    /// What to tell the supervisor when [`Conn::recv`] ends.
    pub(crate) fn ended(&self) -> &'static str {
        match self {
            Self::Relay(_) => "relay connection lost; the share ended",
            Self::Local { hosted, .. } if hosted.tailnet() => {
                "tailnet listener stopped or share expired"
            },
            Self::Local { .. } => "the share expired; guests can no longer join",
            #[cfg(test)]
            Self::Fake { .. } => "the fake relay ended",
        }
    }

    pub(crate) async fn close(&mut self) {
        match self {
            Self::Relay(socket) => {
                // The WebSocket's own close, which sends a close frame, not
                // `SinkExt::close` on the box.
                let _ = (**socket).close(None).await;
            },
            Self::Local { session, .. } => session.end(),
            #[cfg(test)]
            Self::Fake { .. } => {},
        }
    }
}
