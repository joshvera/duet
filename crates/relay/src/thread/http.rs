//! The server's requests: create, prove who you are, join, connect.

use std::{net::SocketAddr, time::Instant};

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State,
        WebSocketUpgrade,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use duet_protocol::thread::{
    ThreadId,
    address::ServerName,
    wire::{
        AccessReply, AccessRequest, BASE_PATH, ChallengeReply, ChallengeRequest, CreateRequest,
        JoinLog, JoinRequest, MAX_MESSAGE, Outdated, Problem, ProblemCode, Receipt, SERVER_HEADER,
        VERSIONS_HEADER, Versions,
    },
};
use serde::{Deserialize, de::DeserializeOwned};

use super::{
    server::Server,
    socket,
    store::{problem, unauthorized},
};
use crate::limits::IpKey;

/// The largest request: one entry in base64, and the JSON around it.
const MAX_BODY: usize = 128 * 1024;

pub(crate) fn router(server: Server) -> Router {
    let threads = Router::new()
        .route("/", post(create))
        .route("/{thread}/challenge", post(challenge))
        .route("/{thread}/access", post(access))
        .route("/{thread}/join", get(join_log).post(join))
        .route("/{thread}/connect", get(connect))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(server.clone(), gate));
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .nest(BASE_PATH, threads)
        .with_state(server)
}

/// A [`Problem`] as an answer.
struct Refused(Problem);

impl From<Problem> for Refused {
    fn from(problem: Problem) -> Self {
        Self(problem)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let Self(problem) = self;
        let status = match problem.code {
            ProblemCode::Version => StatusCode::UPGRADE_REQUIRED,
            ProblemCode::WrongServer => StatusCode::MISDIRECTED_REQUEST,
            ProblemCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ProblemCode::NoThread => StatusCode::NOT_FOUND,
            ProblemCode::Ended => StatusCode::GONE,
            ProblemCode::Conflict => StatusCode::CONFLICT,
            ProblemCode::Full => StatusCode::INSUFFICIENT_STORAGE,
            ProblemCode::TooFast => StatusCode::TOO_MANY_REQUESTS,
            ProblemCode::Server => StatusCode::INTERNAL_SERVER_ERROR,
            ProblemCode::Invalid
            | ProblemCode::BodyMissing
            | ProblemCode::UnknownType
            | ProblemCode::BadRequest
            | ProblemCode::Other => StatusCode::BAD_REQUEST,
        };
        let retry = problem.retry_after;
        let mut response = (status, Json(problem)).into_response();
        if let Some(retry) = retry {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry));
        }
        response
    }
}

/// Before anything else of any request: no browser, a common version, a name
/// this server has, and not too often.
async fn gate(
    State(server): State<Server>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = match check(&server, peer, request.headers()) {
        Ok(()) => next.run(request).await,
        Err(problem) => Refused(problem).into_response(),
    };
    if let Ok(ours) = HeaderValue::from_str(&Versions::OURS.to_string()) {
        response.headers_mut().insert(VERSIONS_HEADER, ours);
    }
    response
}

fn check(server: &Server, peer: SocketAddr, headers: &HeaderMap) -> Result<(), Problem> {
    if headers.contains_key(header::ORIGIN) {
        return Err(problem(
            ProblemCode::BadRequest,
            "threads are for duet, not for web pages",
        ));
    }
    let ip = server.client_ip(peer, headers);
    if let Err(wait) = server.0.rate.check(IpKey::of(ip), Instant::now()) {
        return Err(Problem {
            code: ProblemCode::TooFast,
            message: "too many requests from your address".into(),
            retry_after: Some(wait.secs()),
        });
    }
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let theirs = text(VERSIONS_HEADER)
        .and_then(Versions::parse)
        .ok_or_else(|| {
            problem(
                ProblemCode::Version,
                "the request does not say which versions of the thread format it can use",
            )
        })?;
    if let Err(outdated) = Versions::agree(theirs, Versions::OURS) {
        return Err(problem(
            ProblemCode::Version,
            match outdated {
                Outdated::Client => "this thread server needs a newer duet: update yours",
                Outdated::Server => "this thread server is older than your duet: update the server",
            },
        ));
    }
    let dialled = text(SERVER_HEADER).and_then(|name| name.parse::<ServerName>().ok());
    if !dialled.is_some_and(|name| server.0.config.names.contains(&name)) {
        return Err(wrong_server());
    }
    Ok(())
}

fn wrong_server() -> Problem {
    problem(
        ProblemCode::WrongServer,
        "this thread server was not started with the name you dialled: \
         its owner has to add it with --name",
    )
}

/// JSON whose errors never quote the request.
struct Body<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Refused;

    async fn from_request(request: Request, state: &S) -> Result<Self, Refused> {
        let bad = |message| Refused(problem(ProblemCode::BadRequest, message));
        let bytes = axum::body::Bytes::from_request(request, state)
            .await
            .map_err(|_| bad("the request is too large or incomplete"))?;
        serde_json::from_slice(&bytes)
            .map(Self)
            .map_err(|_| bad("the request does not parse"))
    }
}

/// `Authorization: Bearer ...`.
struct Bearer(String);

impl<S: Sync> FromRequestParts<S> for Bearer {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
            .map(|token| Self(token.trim().to_owned()))
            .ok_or_else(|| Refused(unauthorized()))
    }
}

async fn create(
    State(server): State<Server>,
    Bearer(token): Bearer,
    Body(request): Body<CreateRequest>,
) -> Result<Json<Receipt>, Refused> {
    let receipt = server
        .call(move |store, _| store.create(&token, &request.entry.0))
        .await?;
    Ok(Json(receipt))
}

async fn challenge(
    State(server): State<Server>,
    Path(thread): Path<ThreadId>,
    Body(request): Body<ChallengeRequest>,
) -> Result<Json<ChallengeReply>, Refused> {
    let nonce = server
        .call(move |store, access| access.challenge(thread, request.member, store.clock.now()))
        .await?;
    Ok(Json(ChallengeReply { nonce }))
}

async fn access(
    State(server): State<Server>,
    Path(thread): Path<ThreadId>,
    Body(request): Body<AccessRequest>,
) -> Result<Json<AccessReply>, Refused> {
    if !server.0.config.names.contains(&request.server) {
        return Err(wrong_server().into());
    }
    let reply = server
        .call(move |store, access| access.grant(store, thread, &request))
        .await?;
    Ok(Json(reply))
}

#[derive(Deserialize)]
struct After {
    #[serde(default)]
    after: u64,
}

async fn join_log(
    State(server): State<Server>,
    Path(thread): Path<ThreadId>,
    Query(After { after }): Query<After>,
    Bearer(token): Bearer,
) -> Result<Json<JoinLog>, Refused> {
    let log = server
        .call(move |store, _| store.join_log(thread, &token, after))
        .await?;
    Ok(Json(log))
}

async fn join(
    State(server): State<Server>,
    Path(thread): Path<ThreadId>,
    Bearer(token): Bearer,
    Body(request): Body<JoinRequest>,
) -> Result<Json<Receipt>, Refused> {
    let receipt = server
        .call(move |store, _| store.join(thread, &token, request.entry.0))
        .await?;
    Ok(Json(receipt))
}

async fn connect(
    State(server): State<Server>,
    Path(thread): Path<ThreadId>,
    Bearer(token): Bearer,
    ws: WebSocketUpgrade,
) -> Result<Response, Refused> {
    let member = server
        .call(move |store, access| {
            let member = access
                .whose(thread, &token, store.clock.now())
                .ok_or_else(unauthorized)?;
            store.member(thread, member)?;
            Ok(member)
        })
        .await?;
    let place = server.connect(thread, member)?;
    Ok(ws
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |ws| socket::run(server, thread, member, ws, place)))
}
