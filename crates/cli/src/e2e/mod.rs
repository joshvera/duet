//! End-to-end encrypted shares over Sheprd's blind relays.
//!
//! The relay only joins two byte streams; inside them the host and guest
//! run Sheprd's tunnel (`Noise_IKpsk2_25519_ChaChaPoly_SHA256` with an
//! ML-KEM-768 hybrid), so the relay sees ciphertext, timing, and sizes.
//! The host serves the session's guest MCP itself, through
//! [`duet_relay::local`], and the guest runs `duet join --mcp` as a local
//! stdio MCP server that proxies to it.
//!
//! One share, from the host's side:
//!
//! 1. Make a fresh P-256 relay key (the route), fresh tunnel keys, and per-invite
//!    32-byte secrets; derive from the secret the guest's dial key and
//!    tunnel key ([`keys`]).
//! 2. Listen on each relay and name all live dial keys ([`host`]).
//! 3. Put relays, route, tunnel fingerprint, and secret in the link
//!    ([`link`]).
//! 4. On each dial, send the tunnel identity, accept the handshake only
//!    from the derived guest key, and serve MCP lines ([`serve`]).
//!
//! The guest ([`dial`]) checks the identity it receives against the link's
//! fingerprint before the handshake, so a relay cannot pose as the host.

mod dial;
mod host;
mod invites;
mod keys;
pub(crate) mod lines;
mod link;
mod relays;
mod serve;

pub(crate) use dial::{Dialed, Keep, dial};
#[cfg(test)]
pub(crate) use host::prepare;
pub(crate) use host::{Hosted, direct::tailnet, host};
pub(crate) use link::{Destination, Invite};
pub(crate) use relays::choose as choose_relays;
#[cfg(test)]
pub(crate) use serve::serve as serve_for_tests;

/// Aborts a task when dropped, so a tunnel's pump ends with its owner.
struct AbortOnDrop(tokio::task::JoinHandle<sheprd_tunnel::Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests;
