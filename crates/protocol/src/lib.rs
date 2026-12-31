//! Wire types shared by the duet host, relay, and guests.
//!
//! See `docs/design.md` for the session model these types describe.

mod access;
pub mod code;
pub mod guest;
pub mod handoff;
pub mod identity;
pub mod injection;
mod keys;
pub mod review;
pub mod room;
pub mod thread;
pub mod usage;
pub mod visibility;
pub mod wire;

pub use access::{Action, Decision, Input, Mode, UnknownMode, is_invisible};
pub use keys::{Key, UnknownKey};

/// How a guest installs duet, for `duet join`: invite pages and paste blocks
/// show it.
pub const INSTALL_COMMAND: &str = "cargo install --locked --git https://github.com/penso/duet duet";
