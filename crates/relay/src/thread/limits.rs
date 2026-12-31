//! What one thread server allows (`docs/threads.md`, "Limits"). None of it
//! makes an entry invalid: it only decides what this server stores.

/// Starting values, to be tuned.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Entries of one thread, besides the space kept back.
    pub thread_entries: u64,
    /// Bytes of one thread, headers and bodies.
    pub thread_bytes: u64,
    /// Members keyed or invited at once.
    pub members: usize,
    pub connections_per_member: usize,
    /// Entries a member may append in a minute, and at once.
    pub appends_per_minute: u32,
    pub append_burst: u32,
    /// Messages about the turn that a member may send in a minute, and at
    /// once. Past it the server takes its time over them, and loses none.
    pub turns_per_minute: u32,
    pub turn_burst: u32,
    /// Bytes of one member in one thread.
    pub member_bytes: u64,
    /// Threads and bytes that one creation token may use.
    pub token_threads: usize,
    pub token_bytes: u64,
    /// Threads and bytes on the whole server.
    pub threads: usize,
    pub server_bytes: u64,
    /// Requests, connections included, from one address in a minute.
    pub requests_per_minute: u32,
    /// Delete a thread after this many seconds without an entry.
    pub idle_secs: u64,
    /// Space kept back in every thread for `redacted`, and separately for the
    /// owner's `member_removed`, `key_changed` and `closed`: a full thread
    /// can still be secured, and no member can use up what the owner needs.
    pub reserve_entries: u64,
    pub reserve_bytes: u64,
    /// The same, each, for the whole server.
    pub server_reserve_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            thread_entries: 20_000,
            thread_bytes: 64 << 20,
            members: 8,
            connections_per_member: 8,
            appends_per_minute: 120,
            append_burst: 240,
            turns_per_minute: 120,
            turn_burst: 240,
            member_bytes: 32 << 20,
            token_threads: 20,
            token_bytes: 1 << 30,
            threads: 200,
            server_bytes: 4 << 30,
            requests_per_minute: 300,
            idle_secs: 7 * 86_400,
            reserve_entries: 1_000,
            // A key change for eight members is 1,255 bytes.
            reserve_bytes: 2 << 20,
            server_reserve_bytes: 64 << 20,
        }
    }
}
