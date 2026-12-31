//! Relay that serves shared duet sessions to guests.
//!
//! Hosts connect on the `/host` WebSocket and stream their terminal. Guests
//! reach each session through its own MCP endpoint, which exists only while
//! the session lives and requires the session's bearer token, then each
//! guest's own token (`Mcp-Session-Id`).

mod audit;
mod budget;
mod changes;
mod client;
mod code;
mod guard;
mod guest;
mod handoff;
mod host;
mod invite;
mod limits;
pub mod local;
mod mcp;
mod metrics;
pub mod owner;
mod room;
mod session;
pub mod thread;
mod token;
mod tools;
mod web;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, post},
};
use duet_protocol::wire::HOST_PATH;
use tokio::net::TcpListener;

use budget::MemoryBudget;
pub use limits::Limits;
pub use mcp::PROTOCOL_VERSION;
use session::Sessions;
pub use web::viewer_assets;

/// Every tool a guest of a share can be offered, as this build defines
/// them. `duet mcp` lists these, never a host's own descriptions, for a
/// share it joins.
pub fn guest_tools() -> serde_json::Value {
    tools::list(duet_protocol::guest::Role::Guest)
}

/// How a relay runs.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Base URL guests reach the relay at, such as `https://duet.example`.
    /// Without it, invite pages build links from the request's `Host`.
    pub public_url: Option<String>,
    /// A header a trusted reverse proxy sets to the client's address, such
    /// as `x-forwarded-for` or `fly-client-ip`. Without it, limits and the
    /// audit log use the TCP peer address. Only set it when every request
    /// comes through that proxy: otherwise clients can forge it.
    pub client_ip_header: Option<String>,
    pub limits: Limits,
    /// Set on a relay a host started on demand: it proves to its user's
    /// hosts that it is theirs, at the address it listens on (see
    /// [`owner`]).
    pub owner_key: Option<owner::OwnerKey>,
}

#[derive(Clone)]
struct AppState {
    sessions: Arc<Sessions>,
    /// What every session's state may hold together.
    memory: Arc<MemoryBudget>,
    config: Arc<Config>,
    guards: Arc<guard::Guards>,
    metrics: Arc<metrics::Metrics>,
    /// The address the relay listens on, which its owner proofs cover.
    listen: SocketAddr,
}

impl AppState {
    fn new(config: Config, listen: SocketAddr) -> Self {
        Self {
            listen,
            sessions: Arc::default(),
            memory: MemoryBudget::new(config.limits.max_session_mib.saturating_mul(1 << 20)),
            guards: Arc::new(guard::Guards::new(&config.limits)),
            config: Arc::new(config),
            metrics: Arc::default(),
        }
    }
}

/// The relay's public routes. Serve them with the peer address attached
/// (`into_make_service_with_connect_info::<SocketAddr>`), as [`serve`]
/// does: without it, every request is refused.
fn router(state: AppState) -> Router {
    let guests = Router::new()
        .route("/j/{session_id}/{token}", get(invite::page))
        .route(
            "/j/{session_id}/{token}/mcp",
            post(mcp::handle)
                .get(mcp::no_stream)
                .merge(delete(mcp::leave)),
        )
        .merge(web::routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            guard::guest_rate,
        ));
    Router::new()
        .route(HOST_PATH, get(host::upgrade))
        .route("/healthz", get(metrics::healthz))
        .merge(guests)
        .merge(web::assets())
        .layer(DefaultBodyLimit::max(state.config.limits.max_body_bytes))
        .with_state(state)
}

/// Serve the relay on `listener` until the process stops.
pub async fn serve(listener: TcpListener, config: Config) -> std::io::Result<()> {
    serve_with_metrics(listener, None, config).await
}

/// Serve the relay on `listener`, and Prometheus metrics at `/metrics` on
/// `metrics`, which should not be reachable from the internet.
pub async fn serve_with_metrics(
    listener: TcpListener,
    metrics: Option<TcpListener>,
    config: Config,
) -> std::io::Result<()> {
    let state = AppState::new(config, listener.local_addr()?);
    if let Some(metrics) = metrics {
        let routes = Router::new()
            .route("/metrics", get(metrics::metrics))
            .route("/healthz", get(metrics::healthz))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(metrics, routes).await });
    }
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).await
}
