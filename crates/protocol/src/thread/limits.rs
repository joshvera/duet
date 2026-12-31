//! The caps on a thread (`docs/threads-format.md`, "Limits"). Those of the
//! format are part of version 1 and never change. The server's own can be
//! tuned and are in `duet_relay::thread::Limits`.

/// The largest entry: header, signature, length and sealed body.
pub const MAX_ENVELOPE: usize = 65_536;

/// The largest public part, a key change for [`MAX_MEMBERS`].
pub const MAX_PUBLIC: usize = 3_785;

/// What sealing adds to a plaintext: nonce and tag. So also the smallest
/// sealed body there is.
pub const SEAL_OVERHEAD: usize = 40;

/// An envelope without its public part and body.
pub const ENVELOPE_OVERHEAD: usize = 230;

/// The largest plaintext of a content entry.
pub const MAX_CONTENT: usize = MAX_ENVELOPE - ENVELOPE_OVERHEAD - SEAL_OVERHEAD;

/// The largest plaintext of `created` and `member_added`.
pub const MAX_CONTROL_BODY: usize = 1_024;

/// Members keyed or invited at once.
pub const MAX_MEMBERS: usize = 32;

/// The longest total life of a thread, in seconds.
pub const MAX_LIFE_SECS: u64 = 30 * 86_400;

/// How far ahead of the server's clock the end of a new thread may be. The
/// extra day is for clocks that differ.
pub const MAX_END_AHEAD_SECS: u64 = 31 * 86_400;

/// The longest an unused invite is good for, in seconds.
pub const INVITE_LIFE_SECS: u64 = 86_400;

/// Entries sent at once, and the most content a member seals beyond its
/// newest entry in the log.
pub const BATCH_ENTRIES: usize = 100;

/// Bytes sent at once, and the same limit in bytes.
pub const BATCH_BYTES: usize = 1 << 20;

/// When a thread has ended, by the clock of the side that asks: the signed
/// end, or 30 days after that side first stored `created`, whichever comes
/// first. Both in Unix seconds. The signed one can be any number.
#[must_use]
pub fn ends_at(signed_end: u64, stored_at: u64) -> u64 {
    signed_end.min(stored_at.saturating_add(MAX_LIFE_SECS))
}
