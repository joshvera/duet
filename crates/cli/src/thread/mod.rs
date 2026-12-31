//! Shared threads, on a member's machine (`docs/threads.md`).

mod append;
mod args;
mod commands;
mod crypto;
mod flows;
mod home;
mod link;
mod remote;
mod replica;
mod secret;
mod secrets;
mod show;
mod sync;
mod terminal;

pub(crate) use self::{args::ThreadArgs, commands::run};

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a test that cannot go on has failed")]
mod tests;
