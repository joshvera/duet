//! The guest side: dial the host through one of its relays, check the
//! identity it sends against the link, and run the handshake as the
//! initiator. What comes out is a plaintext stream to the host's MCP.

use std::time::Duration;

use anyhow::{Context, bail};
use sheprd_relay::{
    Endpoint,
    client::{self, Error as RelayError},
    wire::Status,
};
use sheprd_tunnel::{Identity, Initiator, frame::Decoder, stream};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    time::timeout,
};

use super::{AbortOnDrop, keys, link::Invite};

/// How long reaching one relay and finishing the handshake may take.
const ATTEMPT: Duration = Duration::from_secs(20);

/// A finished tunnel to the host: read and write MCP lines on `io`, while
/// holding `keep`.
pub(crate) struct Dialed {
    pub(crate) io: DuplexStream,
    pub(crate) keep: Keep,
}

/// The relay connection and the tunnel's pump: the tunnel ends when this
/// is dropped.
pub(crate) struct Keep {
    _connection: Option<quinn::Connection>,
    _pump: AbortOnDrop,
}

/// Reach the share through the first of its relays that answers.
pub(crate) async fn dial(invite: &Invite) -> anyhow::Result<Dialed> {
    let relays = match &invite.destination {
        super::link::Destination::Tailnet(address) => {
            return timeout(ATTEMPT, async {
                let stream = crate::tailnet::tcp::connect(*address).await?;
                direct(stream, invite).await
            })
            .await?;
        },
        super::link::Destination::Relays(relays) => relays,
    };
    let mut errors = Vec::new();
    for endpoint in relays {
        match timeout(ATTEMPT, attempt(endpoint, invite)).await {
            Ok(Ok(dialed)) => return Ok(dialed),
            Ok(Err(error)) => errors.push(format!("{endpoint}: {error:#}")),
            Err(_) => errors.push(format!("{endpoint}: no answer in time")),
        }
    }
    bail!("could not reach the shared session: {}", errors.join("; "))
}

async fn attempt(endpoint: &Endpoint, invite: &Invite) -> anyhow::Result<Dialed> {
    let connection = client::reach(endpoint).await?;
    let dial_key = keys::dial_key(&invite.secret.bytes()?);
    let (send, recv) = match client::dial(&connection, invite.route, &dial_key).await {
        Ok(halves) => halves,
        Err(RelayError::Refused(Status::Offline)) => {
            bail!("the share is not there: it ended, or the link is wrong")
        },
        Err(error) => return Err(error.into()),
    };
    handshake(tokio::io::join(recv, send), invite, Some(connection)).await
}

pub(super) async fn direct<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut io: S,
    invite: &Invite,
) -> anyhow::Result<Dialed> {
    let dial = client::public(&keys::dial_key(&invite.secret.bytes()?));
    io.write_all(&dial).await?;
    let mut dialed = handshake(io, invite, None).await?;
    dialed.io.write_u8(1).await?;
    anyhow::ensure!(
        dialed
            .io
            .read_u8()
            .await
            .context("tailnet admission refused")?
            == 1,
        "invalid admission response"
    );
    Ok(dialed)
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut io: S,
    invite: &Invite,
    connection: Option<quinn::Connection>,
) -> anyhow::Result<Dialed> {
    let hello = read_frame(&mut io).await.context("the host sent nothing")?;
    let identity = Identity::from_bytes(&hello)?;
    if identity.fingerprint() != invite.fingerprint {
        bail!("the host's identity is not the one the link names; not connecting");
    }
    let guest = keys::guest_keys(&invite.secret.bytes()?);
    let (initiator, first) = Initiator::session(&guest, &identity, invite.route.as_bytes())?;
    let tunnel = stream::connect(io, initiator, &first, identity.x25519())
        .await
        .context("the end-to-end handshake failed")?;
    Ok(Dialed {
        io: tunnel.io,
        keep: Keep {
            _connection: connection,
            _pump: AbortOnDrop(tunnel.task),
        },
    })
}

/// One frame, reading no further than it.
pub(super) async fn read_frame<S: AsyncRead + Unpin>(stream: &mut S) -> anyhow::Result<Vec<u8>> {
    let mut decoder = Decoder::default();
    loop {
        if let Some(frame) = decoder.next_frame() {
            return Ok(frame);
        }
        let mut chunk = vec![0; decoder.wanted()];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            bail!("the stream closed");
        }
        decoder.push(&chunk[..read]);
    }
}
