//! Guest authentication shared by the invite page and the MCP endpoint,
//! and each session's guests.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use duet_protocol::{
    Mode,
    guest::{Guest, GuestStatus, Role, clean_guest_name},
    usage::GuestUsage,
};

use crate::{
    AppState,
    local::NodeJoin,
    session::{SharedSession, lock},
    token::{TokenHash, random_hex},
};

/// What a guest may know about the session it joined.
pub(crate) struct Summary {
    pub(crate) label: String,
    pub(crate) mode: Mode,
    pub(crate) expires_in: Duration,
    /// Closed to new guests.
    pub(crate) locked: bool,
    /// The host records the session.
    pub(crate) recorded: bool,
}

/// Find the session a guest's link points to, and what its link lets a
/// guest join as: the share's link a guest, its reviewer link a reviewer.
/// Unknown sessions, expired sessions, and wrong tokens all look the same,
/// so links cannot be probed.
pub(crate) fn authenticate(
    state: &AppState,
    session_id: &str,
    token: &str,
) -> Result<(SharedSession, Role), StatusCode> {
    let session = state
        .sessions
        .get(session_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let role = {
        let guard = lock(&session);
        // Both compared, in constant time, whichever matches.
        let guest = guard.guest_token.matches(token);
        let reviewer = guard
            .review_token
            .as_ref()
            .is_some_and(|hash| hash.matches(token));
        match (guard.is_expired(), guest, reviewer) {
            (false, true, _) => Role::Guest,
            (false, false, true) => Role::Reviewer,
            _ => return Err(StatusCode::NOT_FOUND),
        }
    };
    Ok((session, role))
}

pub(crate) fn summary(session: &SharedSession) -> Summary {
    let guard = lock(session);
    Summary {
        label: guard.label.clone(),
        mode: guard.mode,
        expires_in: guard.expires_at.saturating_duration_since(Instant::now()),
        locked: guard.guests.closed(),
        recorded: guard.recorded,
    }
}

/// Guests connected at once, per session, unless the relay says otherwise.
pub(crate) const MAX_GUESTS: usize = 16;

/// Reviewers connected at once, per session, counted apart from guests: a
/// reviewer link, the lower-trust one, can never fill the guests' slots.
pub(crate) const MAX_REVIEWERS: usize = 4;

/// A full session makes room by dropping a guest idle at least this long.
const EVICT_IDLE: Duration = Duration::from_secs(5 * 60);

/// One guest's MCP connection.
struct Entry {
    invite: Option<crate::local::LocalInvite>,
    id: String,
    /// The per-guest secret, sent back as `Mcp-Session-Id`.
    token: TokenHash,
    client: String,
    name: Option<String>,
    /// Its own mode, set by the host; `None` follows the share's.
    mode: Option<Mode>,
    role: Role,
    joined: Instant,
    seen: Instant,
    /// What the host last reported this guest's prompts cost.
    usage: Option<GuestUsage>,
}

impl Entry {
    fn guest(&self) -> Guest {
        Guest {
            id: self.id.clone(),
            name: self.name.clone().unwrap_or_else(|| self.client.clone()),
            client: self.client.clone(),
            role: self.role,
        }
    }
}

const NODE_HISTORY: usize = 64;

/// A session's guests. Each joins through the share's link and gets its
/// own token, so the host can end one guest's access without the others'.
pub(crate) struct Guests {
    entries: Vec<Entry>,
    /// Local-only join history survives replacement and dropped notifications.
    origins: VecDeque<NodeJoin>,
    next_id: u32,
    /// Closed to new guests by the host.
    pub(crate) locked: bool,
    /// Guests connected at once.
    max: usize,
    /// Admissions left, when the host capped them (`HostMessage::Open`'s
    /// `admit`): at zero the share takes no newcomer.
    pub(crate) admit: Option<u32>,
}

impl Default for Guests {
    fn default() -> Self {
        Self::with_max(MAX_GUESTS)
    }
}

/// A guest let in: itself, its token, and the idle guest it replaced.
pub(crate) type Joined = (Guest, String, Option<Guest>);

/// Why a guest could not join.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JoinError {
    Locked,
    Full,
    Token,
}

impl Guests {
    pub(crate) fn with_max(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            origins: Default::default(),
            next_id: 0,
            locked: false,
            max,
            admit: None,
        }
    }

    /// Closed to new guests: locked by the host, or every admission used.
    pub(crate) fn closed(&self) -> bool {
        self.locked || self.admit == Some(0)
    }

    /// Admit a new guest connecting with MCP client `client`, as `role`.
    /// Returns the guest, the token it must send on every later request,
    /// and the idle guest dropped to make room for it, if one was: it left,
    /// and whoever admitted the newcomer must say so as for any leave.
    pub(crate) fn join(&mut self, client: &str, role: Role) -> Result<Joined, JoinError> {
        if self.closed() {
            return Err(JoinError::Locked);
        }
        let max = match role {
            Role::Guest => self.max,
            Role::Reviewer => MAX_REVIEWERS,
        };
        let full = self.count(role) >= max;
        let idle = full.then(|| self.idle_index(role)).flatten();
        if full && idle.is_none() {
            return Err(JoinError::Full);
        }
        // Before anyone is dropped, so a failure here evicts nobody.
        let token = random_hex(16).map_err(|_| JoinError::Token)?;
        let evicted = idle.map(|index| self.entries.remove(index).guest());
        if let Some(left) = &mut self.admit {
            *left -= 1;
        }
        self.next_id += 1;
        let now = Instant::now();
        let entry = Entry {
            invite: None,
            id: format!("g{}", self.next_id),
            token: TokenHash::of(&token),
            client: clean_guest_name(client),
            name: None,
            mode: None,
            role,
            joined: now,
            seen: now,
            usage: None,
        };
        let guest = entry.guest();
        self.entries.push(entry);
        Ok((guest, token, evicted))
    }

    /// Connected with `role`.
    fn count(&self, role: Role) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.role == role)
            .count()
    }

    /// The longest idle entry with `role`, if one is idle enough to drop.
    fn idle_index(&self, role: Role) -> Option<usize> {
        let now = Instant::now();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.role == role)
            .filter(|(_, entry)| now.duration_since(entry.seen) >= EVICT_IDLE)
            .min_by_key(|(_, entry)| entry.seen)
            .map(|(index, _)| index)
    }

    /// The guest holding `token`, marked as seen now. Every entry is
    /// compared, in constant time, so timing reveals nothing.
    pub(crate) fn touch(&mut self, token: &str) -> Option<Guest> {
        let index = self
            .entries
            .iter()
            .enumerate()
            .fold(None, |found, (index, entry)| {
                if entry.token.matches(token) {
                    Some(index)
                } else {
                    found
                }
            })?;
        let entry = self.entries.get_mut(index)?;
        entry.seen = Instant::now();
        Some(entry.guest())
    }

    /// Set a guest's display name, cleaned. Returns the name kept.
    pub(crate) fn rename(&mut self, id: &str, name: &str) -> Option<String> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == id)?;
        let name = clean_guest_name(name);
        entry.name = Some(name.clone());
        Some(name)
    }

    /// Keep what the host reports a guest's prompts cost, for its own
    /// `session_info`. Unknown guests are ignored.
    pub(crate) fn set_usage(&mut self, id: &str, usage: GuestUsage) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.usage = Some(usage);
        }
    }

    /// What the host last reported for a guest; `None` before any report
    /// (or from hosts that predate them).
    pub(crate) fn usage(&self, id: &str) -> Option<GuestUsage> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| {
                entry
                    .invite
                    .as_ref()
                    .and_then(crate::local::LocalInvite::usage)
                    .or(entry.usage)
            })
    }

    /// Give a guest a mode of its own, or follow the share's with `None`.
    /// Returns whether it was there.
    pub(crate) fn set_mode(&mut self, id: &str, mode: Option<Mode>) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        entry.mode = mode;
        true
    }

    pub(crate) fn bind(&mut self, id: &str, invite: crate::local::LocalInvite) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            if let Some(origin) = invite.origin() {
                if self.origins.len() == NODE_HISTORY {
                    self.origins.pop_front();
                }
                self.origins.push_back(NodeJoin {
                    sequence: self.next_id,
                    guest: id.to_owned(),
                    origin: origin.to_owned(),
                });
            }
            entry.invite = Some(invite);
        }
    }

    pub(crate) fn next_node_join(&self, after: u32) -> Option<NodeJoin> {
        let index = self.origins.partition_point(|join| join.sequence <= after);
        self.origins.get(index).cloned()
    }

    pub(crate) fn invite(&self, id: &str) -> Option<crate::local::LocalInvite> {
        self.entries.iter().find(|e| e.id == id)?.invite.clone()
    }

    /// The guest's own mode, if the host gave it one.
    pub(crate) fn mode_of(&self, id: &str) -> Option<Mode> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| {
                entry
                    .invite
                    .as_ref()
                    .map(crate::local::LocalInvite::mode)
                    .or(entry.mode)
            })
    }

    /// Whether the guest with this id is in the session.
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    /// End a guest's access. Returns whether it was there.
    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    pub(crate) fn list(&self) -> Vec<GuestStatus> {
        let now = Instant::now();
        self.entries
            .iter()
            .map(|entry| GuestStatus {
                guest: entry.guest(),
                joined_secs: now.duration_since(entry.joined).as_secs(),
                idle_secs: now.duration_since(entry.seen).as_secs(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_guest_has_its_own_token() -> Result<(), JoinError> {
        let mut guests = Guests::default();
        let (alex, alex_token, _) = guests.join("claude-code", Role::Guest)?;
        let (bo, bo_token, _) = guests.join("codex", Role::Reviewer)?;
        assert_eq!((alex.id.as_str(), bo.id.as_str()), ("g1", "g2"));
        assert_eq!((alex.role, bo.role), (Role::Guest, Role::Reviewer));
        assert_eq!(guests.list()[1].guest.role, Role::Reviewer);
        assert_eq!(guests.touch(&alex_token).map(|g| g.id), Some("g1".into()));
        assert_eq!(guests.rename("g1", "Alex <b>").as_deref(), Some("Alex b"));
        assert_eq!(
            guests.touch(&alex_token).map(|g| g.name),
            Some("Alex b".into())
        );
        assert!(guests.remove("g1"));
        assert!(!guests.remove("g1"));
        assert_eq!(guests.touch(&alex_token), None, "a kicked token is dead");
        assert_eq!(
            guests.touch(&bo_token).map(|g| g.name),
            Some("codex".into())
        );
        assert_eq!(guests.touch("guess"), None);
        assert_eq!(guests.rename("g2", "g1").as_deref(), Some("guest-g1"));
        assert_eq!(guests.usage("g2"), None);
        let usage = GuestUsage {
            prompts: 2,
            ..GuestUsage::default()
        };
        guests.set_usage("g2", usage);
        guests.set_usage("g9", usage);
        assert_eq!(guests.usage("g2"), Some(usage));
        assert_eq!(guests.usage("g9"), None);
        Ok(())
    }

    #[test]
    fn guests_can_have_modes_of_their_own() -> Result<(), JoinError> {
        let mut guests = Guests::default();
        guests.join("codex", Role::Guest)?;
        assert_eq!(guests.mode_of("g1"), None);
        assert!(guests.set_mode("g1", Some(Mode::Auto)));
        assert_eq!(guests.mode_of("g1"), Some(Mode::Auto));
        assert!(guests.set_mode("g1", None));
        assert_eq!(guests.mode_of("g1"), None);
        assert!(!guests.set_mode("g9", Some(Mode::Bypass)));
        Ok(())
    }

    #[test]
    fn locked_and_full_sessions_refuse_new_guests() -> Result<(), JoinError> {
        let mut guests = Guests::default();
        for _ in 0..MAX_GUESTS {
            guests.join("x", Role::Guest)?;
        }
        assert_eq!(guests.join("x", Role::Guest).err(), Some(JoinError::Full));
        guests.remove("g1");
        guests.locked = true;
        assert_eq!(guests.join("x", Role::Guest).err(), Some(JoinError::Locked));
        guests.locked = false;
        assert_eq!(
            guests.join("x", Role::Guest)?.0.id,
            "g17",
            "ids are never reused"
        );
        Ok(())
    }

    #[test]
    fn reviewers_never_take_the_guests_slots() -> Result<(), JoinError> {
        let mut guests = Guests::with_max(2);
        for _ in 0..MAX_REVIEWERS {
            guests.join("x", Role::Reviewer)?;
        }
        assert_eq!(
            guests.join("x", Role::Reviewer).err(),
            Some(JoinError::Full)
        );
        guests.join("x", Role::Guest)?;
        guests.join("x", Role::Guest)?;
        assert_eq!(guests.join("x", Role::Guest).err(), Some(JoinError::Full));
        Ok(())
    }

    #[test]
    fn a_share_for_one_guest_closes_as_it_admits_it() -> Result<(), JoinError> {
        let mut guests = Guests {
            admit: Some(1),
            ..Guests::default()
        };
        assert!(!guests.closed());
        assert_eq!(guests.join("specialist", Role::Guest)?.0.id, "g1");
        assert!(guests.closed(), "reported closed, as a locked share is");
        assert_eq!(
            guests.join("onlooker", Role::Guest).err(),
            Some(JoinError::Locked)
        );
        guests.remove("g1");
        assert_eq!(
            guests.join("onlooker", Role::Guest).err(),
            Some(JoinError::Locked),
            "leaving does not give the place back"
        );
        guests.locked = false;
        assert_eq!(
            guests.join("x", Role::Guest).err(),
            Some(JoinError::Locked),
            "nor does unlocking"
        );
        Ok(())
    }

    /// The host frees what it counted for a guest when it hears the guest
    /// left: one dropped as idle to make room left too.
    #[test]
    fn a_guest_dropped_as_idle_is_reported_as_left() -> Result<(), JoinError> {
        use duet_protocol::wire::{GuestChange, RelayMessage, TermSize, View};

        use crate::{client::Client, mcp::admit, session::Session};

        let (to_host, mut from_relay) = tokio::sync::mpsc::channel(8);
        let mut session = Session::new(
            "claude".into(),
            Mode::ReadOnly,
            Duration::from_secs(60),
            TermSize { cols: 20, rows: 4 },
            View::Screen,
            TokenHash::of("t"),
            to_host,
        );
        session.guests = Guests::with_max(1);
        let mut told = || {
            let mut changes = Vec::new();
            while let Ok(message) = from_relay.try_recv() {
                if let RelayMessage::GuestChanged { guest, change } = message {
                    changes.push((guest.id, change));
                }
            }
            changes
        };
        admit(&mut session, "codex", Role::Guest, Client::TUNNEL, None)?;
        assert_eq!(told(), [("g1".into(), GuestChange::Joined)]);
        let busy = admit(&mut session, "codex", Role::Guest, Client::TUNNEL, None);
        assert_eq!(busy.err(), Some(JoinError::Full), "g1 is not idle");
        assert_eq!(told(), []);
        let Some(entry) = session.guests.entries.first_mut() else {
            panic!("g1 is in");
        };
        let Some(earlier) = entry.seen.checked_sub(EVICT_IDLE) else {
            panic!("the clock started less than five minutes ago");
        };
        entry.seen = earlier;
        let (g2, _, evicted) = admit(&mut session, "codex", Role::Guest, Client::TUNNEL, None)?;
        assert_eq!(
            (g2.id.as_str(), evicted.map(|g| g.id)),
            ("g2", Some("g1".into()))
        );
        assert_eq!(
            told(),
            [
                ("g1".into(), GuestChange::Left),
                ("g2".into(), GuestChange::Joined)
            ],
            "the leave comes first"
        );
        Ok(())
    }
}
