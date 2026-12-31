//! Talking to a thread server. Everything it says is untrusted: answers are
//! bounded, parsed into the wire types, and judged elsewhere.

use std::time::Duration;

use anyhow::Context;
use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    address::ServerName,
    challenge,
    wire::{
        AccessReply, AccessRequest, BASE_PATH, Blob, ChallengeReply, ChallengeRequest,
        ClientMessage, CreateRequest, JoinLog, JoinRequest, MAX_MESSAGE, Outdated, Problem,
        ProblemCode, Receipt, SERVER_HEADER, ServerMessage, VERSIONS_HEADER, Versions, read,
    },
};
use futures_util::{SinkExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};
use serde::{Serialize, de::DeserializeOwned};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderMap, HeaderValue, header},
        protocol::WebSocketConfig,
    },
};

use super::{crypto::sign, secret::Secret};

/// How long the server may take to answer.
const PATIENCE: Duration = Duration::from_secs(20);

/// The longest answer read, for a page of a joiner's log: 1,000 headers in
/// base64.
const MAX_ANSWER: u64 = 8 << 20;

/// The most entries a joiner takes in before it gives up on the server.
const MAX_LOG: usize = 100_000;

/// Why the server did not do it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RemoteError {
    /// It said why.
    #[error("{}", said(.0))]
    Refused(Problem),
    /// It could not be reached, or did not make sense.
    #[error("{0:#}")]
    Failed(anyhow::Error),
}

impl RemoteError {
    pub(crate) fn code(&self) -> Option<ProblemCode> {
        match self {
            Self::Refused(problem) => Some(problem.code),
            Self::Failed(_) => None,
        }
    }
}

/// The server's words, for a person's terminal.
pub(crate) fn said(problem: &Problem) -> String {
    let words: String = duet_protocol::injection::defuse(&problem.message)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    format!("the thread server says: {words}")
}

fn failed(error: impl Into<anyhow::Error>) -> RemoteError {
    RemoteError::Failed(error.into())
}

type Answer<T> = Result<T, RemoteError>;

/// A thread server, by the name a person dials.
///
/// Requests go through `ureq`, as those of `duet join` do: it speaks https by
/// itself, and trusts the same certificates as the WebSocket.
pub(crate) struct Remote {
    server: ServerName,
    http: ureq::Agent,
    /// Where to open the WebSocket: the server's own name, but in tests.
    dial: String,
    /// Whom to believe about a certificate, if not the usual authorities.
    tls: Option<Connector>,
}

fn http() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        // Tokens go to the server that was named and nowhere else.
        .max_redirects(0)
        .proxy(None)
        .http_status_as_error(false)
        .timeout_global(Some(PATIENCE))
}

/// The bearer token as a header that is not shown when printed.
fn bearer(token: &SecretString) -> Answer<HeaderValue> {
    let mut value =
        HeaderValue::from_str(&format!("Bearer {}", token.expose_secret())).map_err(failed)?;
    value.set_sensitive(true);
    Ok(value)
}

impl Remote {
    pub(crate) fn new(server: ServerName) -> Self {
        Self {
            dial: server.to_string(),
            server,
            http: http().build().into(),
            tls: None,
        }
    }

    /// The server as `server`, but found at `address`, and with `root` as the
    /// only authority if there is one.
    #[cfg(test)]
    pub(crate) fn detour(
        server: ServerName,
        address: std::net::SocketAddr,
        root: Option<&rustls::pki_types::CertificateDer<'static>>,
    ) -> anyhow::Result<Self> {
        use ureq::{
            tls::{Certificate, RootCerts, TlsConfig},
            unversioned::transport::DefaultConnector,
        };
        let (mut config, mut tls) = (http(), None);
        if let Some(root) = root {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(root.clone())?;
            let only = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls = Some(Connector::Rustls(std::sync::Arc::new(only)));
            let only = RootCerts::new_with_certs(&[Certificate::from_der(root).to_owned()]);
            config = config.tls_config(TlsConfig::builder().root_certs(only).build());
        }
        let http = ureq::Agent::with_parts(
            config.build(),
            DefaultConnector::default(),
            super::tests::tls::Fixed(address),
        );
        Ok(Self {
            server,
            http,
            dial: address.to_string(),
            tls,
        })
    }

    /// Ask, with `body` if there is one and for a page if not.
    async fn ask<T: DeserializeOwned>(
        &self,
        path: &str,
        token: Option<&SecretString>,
        body: Option<&(impl Serialize + Sync)>,
    ) -> Answer<T> {
        let url = format!("{}{BASE_PATH}{path}", self.server.http_base());
        let token = token.map(bearer).transpose()?;
        let body = body.map(serde_json::to_vec).transpose().map_err(failed)?;
        let (http, server) = (self.http.clone(), self.server.to_string());
        let asked = tokio::task::spawn_blocking(move || send(&http, &url, &server, token, body));
        let (status, headers, bytes) = asked
            .await
            .map_err(failed)?
            .with_context(|| format!("could not reach the thread server {}", self.server))
            .map_err(RemoteError::Failed)?;
        let agreed = agree(&headers);
        if !status.is_success() {
            return Err(match serde_json::from_slice::<Problem>(&bytes) {
                Ok(problem) => RemoteError::Refused(problem),
                Err(_) => failed(anyhow::anyhow!(
                    "{} answered {status}: is it a duet thread server?",
                    self.server
                )),
            });
        }
        agreed?;
        serde_json::from_slice(&bytes)
            .map_err(|_| failed(anyhow::anyhow!("the server's answer does not parse")))
    }

    /// Hand in `created`.
    pub(crate) async fn create(&self, token: &SecretString, entry: Blob) -> Answer<Receipt> {
        self.ask("", Some(token), Some(&CreateRequest { entry }))
            .await
    }

    /// An access token, for proving to have `member`'s signing key.
    pub(crate) async fn access(
        &self,
        thread: ThreadId,
        member: MemberId,
        signing: &Secret,
    ) -> Answer<SecretString> {
        let asked: ChallengeReply = self
            .ask(
                &format!("/{thread}/challenge"),
                None,
                Some(&ChallengeRequest { member }),
            )
            .await?;
        // The name that was dialled is in what is signed, so another server
        // cannot use the proof.
        let signed = challenge(thread, member, &self.server, &asked.nonce.0);
        let request = AccessRequest {
            member,
            server: self.server.clone(),
            nonce: asked.nonce,
            signature: Blob(
                sign(signing, &signed)
                    .map_err(RemoteError::Failed)?
                    .to_vec(),
            ),
        };
        let reply: AccessReply = self
            .ask(&format!("/{thread}/access"), None, Some(&request))
            .await?;
        Ok(reply.token.into())
    }

    /// The log so far without bodies, for an admission token.
    pub(crate) async fn join_log(
        &self,
        thread: ThreadId,
        token: &SecretString,
    ) -> Answer<Vec<Blob>> {
        let mut log = Vec::new();
        loop {
            let page: JoinLog = self
                .ask(
                    &format!("/{thread}/join?after={}", log.len()),
                    Some(token),
                    None::<&()>,
                )
                .await?;
            let nothing_new = page.entries.is_empty();
            log.extend(page.entries);
            if log.len() as u64 >= page.until {
                return Ok(log);
            }
            if nothing_new || log.len() > MAX_LOG {
                return Err(failed(anyhow::anyhow!("the server's log does not add up")));
            }
        }
    }

    /// Hand in `member_key`.
    pub(crate) async fn join(
        &self,
        thread: ThreadId,
        token: &SecretString,
        entry: Blob,
    ) -> Answer<Receipt> {
        self.ask(
            &format!("/{thread}/join"),
            Some(token),
            Some(&JoinRequest { entry }),
        )
        .await
    }

    /// Open the thread's connection and say how far this copy is.
    pub(crate) async fn connect(
        &self,
        thread: ThreadId,
        token: &SecretString,
        seq: u64,
        log: Hash,
    ) -> Answer<Socket> {
        let connecting = self.open(thread, token);
        let socket = tokio::time::timeout(PATIENCE, connecting)
            .await
            .context("the thread server does not answer")
            .map_err(RemoteError::Failed)??;
        let mut socket = Socket(socket);
        socket.send(&ClientMessage::Hello { seq, log }).await?;
        Ok(socket)
    }

    async fn open(
        &self,
        thread: ThreadId,
        token: &SecretString,
    ) -> Answer<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        let url = format!("{}{BASE_PATH}/{thread}/connect", self.server.ws_base());
        let mut request = url.into_client_request().map_err(failed)?;
        let ours = HeaderValue::from_str(&Versions::OURS.to_string()).map_err(failed)?;
        let server = HeaderValue::from_str(&self.server.to_string()).map_err(failed)?;
        let headers = request.headers_mut();
        headers.insert(header::AUTHORIZATION, bearer(token)?);
        headers.insert(VERSIONS_HEADER, ours);
        headers.insert(SERVER_HEADER, server);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let stream = TcpStream::connect(&self.dial)
            .await
            .with_context(|| format!("could not reach the thread server {}", self.server))
            .map_err(RemoteError::Failed)?;
        let tls = self.tls.clone();
        match client_async_tls_with_config(request, stream, Some(config), tls).await {
            Ok((socket, response)) => {
                agree(response.headers())?;
                Ok(socket)
            },
            Err(tungstenite::Error::Http(response)) => Err(response
                .body()
                .as_deref()
                .and_then(|body| serde_json::from_slice::<Problem>(body).ok())
                .map_or_else(
                    || failed(anyhow::anyhow!("the server answered {}", response.status())),
                    RemoteError::Refused,
                )),
            Err(error) => Err(failed(
                anyhow::Error::new(error).context("could not connect to the thread server"),
            )),
        }
    }
}

/// One request, on a thread that may block.
fn send(
    http: &ureq::Agent,
    url: &str,
    server: &str,
    token: Option<HeaderValue>,
    body: Option<Vec<u8>>,
) -> anyhow::Result<(ureq::http::StatusCode, HeaderMap, Vec<u8>)> {
    let ours = Versions::OURS.to_string();
    let mut response = match body {
        Some(body) => {
            let mut request = http
                .post(url)
                .header(header::CONTENT_TYPE, "application/json")
                .header(VERSIONS_HEADER, ours)
                .header(SERVER_HEADER, server);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, token);
            }
            request.send(&body)?
        },
        None => {
            let mut request = http
                .get(url)
                .header(VERSIONS_HEADER, ours)
                .header(SERVER_HEADER, server);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, token);
            }
            request.call()?
        },
    };
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_ANSWER)
        .read_to_vec()
        .context("its answer could not be read")?;
    Ok((response.status(), response.headers().clone(), bytes))
}

/// Whether both sides have a version of the format in common.
fn agree(headers: &HeaderMap) -> Answer<()> {
    let theirs = headers
        .get(VERSIONS_HEADER)
        .and_then(|value| Versions::parse(value.to_str().ok()?))
        .ok_or_else(|| failed(anyhow::anyhow!("that is not a duet thread server")))?;
    match Versions::agree(Versions::OURS, theirs) {
        Ok(_) => Ok(()),
        Err(Outdated::Client) => Err(failed(anyhow::anyhow!(
            "the thread server needs a newer duet: update this one"
        ))),
        Err(Outdated::Server) => Err(failed(anyhow::anyhow!(
            "the thread server is older than this duet: its owner has to update it"
        ))),
    }
}

/// An open connection to one thread.
pub(crate) struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    pub(crate) async fn send(&mut self, message: &ClientMessage) -> Answer<()> {
        let text = serde_json::to_string(message).map_err(failed)?;
        tokio::time::timeout(PATIENCE, self.0.send(Message::text(text)))
            .await
            .context("the thread server stopped reading")
            .map_err(RemoteError::Failed)?
            .map_err(failed)
    }

    /// The next message. Dropping this loses none.
    pub(crate) async fn receive(&mut self) -> Answer<ServerMessage> {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Text(text))) => return read(&text).map_err(failed),
                Some(Ok(Message::Close(_))) | None => {
                    return Err(failed(anyhow::anyhow!("the thread server hung up")));
                },
                Some(Ok(_)) => {},
                Some(Err(error)) => return Err(failed(error)),
            }
        }
    }

    pub(crate) async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.0.close(None)).await;
    }
}
