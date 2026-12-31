//! `duet thread serve`: the server of shared threads.
//!
//! Unlike the relay, it keeps what it is given: the signed headers and the
//! ciphertext of every thread, until the thread ends. It can read none of it.
//! `docs/threads.md` says what it does, `docs/threads-format.md` which
//! entries it takes. It judges those with [`duet_protocol::thread::state`],
//! as every client does.

mod access;
mod append;
mod clock;
mod creators;
mod db;
mod http;
mod join;
mod limits;
mod quota;
mod server;
mod socket;
pub mod sqlite;
mod store;
mod turns;

use duet_protocol::thread::address::ServerName;

pub use clock::Clock;
pub use creators::{BadTokenName, TokenName, new_creation_token};
pub use limits::Limits;
pub use server::{ServeError, Server};

/// How a thread server runs.
#[derive(Clone, Debug)]
pub struct Config {
    /// The addresses people dial it at. A request for any other is refused,
    /// so that nobody's proof of identity can be passed on here.
    pub names: Vec<ServerName>,
    /// As for the relay: a header that a trusted proxy sets.
    pub client_ip_header: Option<String>,
    pub limits: Limits,
    pub clock: Clock,
}
