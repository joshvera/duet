//! Who has the turn in a thread (`docs/threads.md`, "Turns").
//!
//! Turns are the server's word: nothing here is signed or part of the log.

use std::str::FromStr;

use serde::{Deserialize, Serialize, de::Error as _};

use super::{MemberId, NotHex};

/// How long a turn is held without a renewal, in seconds.
pub const LEASE_SECS: u64 = 90;

hex_bytes!(
    /// One claim, made by the adapter: a prompt's first claim, its retries
    /// and its finish share it, so a retry never takes over twice.
    ClaimId,
    16
);
hex_bytes!(
    /// One harness session on a member's machine.
    SessionId,
    16
);

/// Where a prompt came from, as far as its adapter can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Typed,
    /// A scheduled prompt, a subagent's report and the like, or one in
    /// doubt. It never takes over a teammate's turn.
    Automatic,
}

/// Asking for the turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub claim: ClaimId,
    pub session: SessionId,
    /// The turn its hook last saw.
    pub seen: u64,
    /// The turn that a prompt in the middle of one continues, or 0.
    pub continues: u64,
    pub kind: ClaimKind,
    /// Made in the moment after a turn of this session ended, when harnesses
    /// send what was queued. Such a claim takes over nothing.
    pub soon: bool,
}

/// The answer to a [`Claim`], the same for every retry of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum ClaimAnswer {
    Granted {
        turn: u64,
    },
    /// The turn is no longer the one the claim names. A hook that waits asks
    /// again, having seen this one.
    Moved,
    /// A teammate has the turn, and this claim may not take it over.
    Held,
    /// The claim is already over: finished or withdrawn.
    Over,
}

/// Who holds the turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub member: MemberId,
    pub session: SessionId,
}

/// The turn as everyone is told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// Goes up with every takeover and every stop. 0 before the first.
    pub number: u64,
    pub holder: Option<Holder>,
    /// When this turn began, by the server's clock, in Unix seconds.
    pub since: u64,
}

impl Turn {
    /// Whether this turn or stop ends the work of a session that knew of no
    /// turn after `newest_known` when it began, whether or not it had a turn
    /// of its own.
    #[must_use]
    pub fn ends_work_of(&self, me: Holder, newest_known: u64) -> bool {
        self.number > newest_known && self.holder != Some(me)
    }
}
