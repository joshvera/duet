//! The running server: its store on threads that may block, its limits for
//! each address, and its clock.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use duet_protocol::thread::{MemberId, ThreadId, wire::Problem, wire::ProblemCode};
use tokio::net::TcpListener;
use tracing::warn;

use super::{Config, access::Access, creators, db, http, store::Store, store::problem};
use crate::limits::RateLimiter;

/// How often leases and ends are looked at.
const TICK: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("could not use the thread server's data: {0}")]
    File(#[from] std::io::Error),
    #[error("could not use the thread server's database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("the thread server's data is from a newer duet: update this one")]
    NewerData,
    #[error("the system gave no randomness")]
    NoRandomness,
}

struct Core {
    store: Store,
    access: Access,
}

pub(crate) struct Shared {
    core: Mutex<Core>,
    pub(crate) config: Config,
    pub(crate) rate: RateLimiter,
    connections: Mutex<HashMap<(ThreadId, MemberId), usize>>,
}

/// A thread server, ready to run.
#[derive(Clone)]
pub struct Server(pub(crate) Arc<Shared>);

/// One of a member's connections, until dropped.
pub(crate) struct Connected {
    server: Server,
    who: (ThreadId, MemberId),
}

impl Drop for Connected {
    fn drop(&mut self) {
        let mut open = lock(&self.server.0.connections);
        if let Some(count) = open.get_mut(&self.who) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.who);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    /// Open the data in `dir`. On the first run this also makes a creation
    /// token, and returns the file it is in.
    pub fn open(dir: &Path, config: Config) -> Result<(Self, Option<PathBuf>), ServeError> {
        let conn = db::open(dir)?;
        let creators: i64 =
            conn.query_row("SELECT count(*) FROM creators", [], |row| row.get(0))?;
        let token = match creators {
            0 => Some(creators::make(&conn, dir, creators::FIRST)?),
            _ => None,
        };
        let store = Store::new(conn, config.limits.clone(), config.clock.clone())?;
        let shared = Shared {
            core: Mutex::new(Core {
                store,
                access: Access::default(),
            }),
            rate: RateLimiter::per_minute(config.limits.requests_per_minute),
            connections: Mutex::default(),
            config,
        };
        Ok((Self(Arc::new(shared)), token))
    }

    /// Serve on `listener` until the process stops.
    pub async fn serve(self, listener: TcpListener) -> std::io::Result<()> {
        let ticking = self.clone();
        let ticks = tokio::spawn(async move {
            loop {
                ticking.tick().await;
                tokio::time::sleep(TICK).await;
            }
        });
        let app = http::router(self).into_make_service_with_connect_info::<SocketAddr>();
        let served = axum::serve(listener, app).await;
        ticks.abort();
        served
    }

    async fn tick(&self) {
        let ticked = self
            .call(|store, _| {
                store.tick();
                Ok(())
            })
            .await;
        if let Err(problem) = ticked {
            warn!(%problem, "the thread server's housekeeping failed");
        }
    }

    /// Use the store, off the async threads.
    pub(crate) async fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store, &mut Access) -> Result<T, Problem> + Send + 'static,
    ) -> Result<T, Problem> {
        let shared = self.0.clone();
        let done = tokio::task::spawn_blocking(move || {
            let mut core = lock(&shared.core);
            let Core { store, access } = &mut *core;
            work(store, access)
        });
        match done.await {
            Ok(result) => result,
            Err(error) => {
                warn!(%error, "a thread request failed");
                Err(problem(ProblemCode::Server, "the server failed"))
            },
        }
    }

    pub(crate) fn connect(&self, thread: ThreadId, member: MemberId) -> Result<Connected, Problem> {
        let mut open = lock(&self.0.connections);
        let count = open.entry((thread, member)).or_default();
        if *count >= self.0.config.limits.connections_per_member {
            return Err(problem(
                ProblemCode::Full,
                "you already have as many connections to this thread as you may",
            ));
        }
        *count += 1;
        Ok(Connected {
            server: self.clone(),
            who: (thread, member),
        })
    }

    /// The address that limits apply to.
    pub(crate) fn client_ip(&self, peer: SocketAddr, headers: &axum::http::HeaderMap) -> IpAddr {
        self.0
            .config
            .client_ip_header
            .as_deref()
            .and_then(|name| crate::client::from_header(headers, name))
            .unwrap_or(peer.ip())
    }
}
