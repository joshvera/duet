//! What a thread uses, and whether one more entry fits.

use std::collections::HashMap;

use duet_protocol::thread::{MemberId, public::Public};

use super::Limits;

/// Which part of a thread's space an entry is counted against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Pool {
    General,
    Redactions,
    Owner,
}

impl Pool {
    pub(crate) fn code(self) -> i64 {
        match self {
            Self::General => 0,
            Self::Redactions => 1,
            Self::Owner => 2,
        }
    }

    pub(crate) fn from_code(code: i64) -> Self {
        match code {
            1 => Self::Redactions,
            2 => Self::Owner,
            _ => Self::General,
        }
    }

    /// The part kept back for this kind of entry, if there is one.
    pub(crate) fn kept_for(public: &Public) -> Self {
        match public {
            Public::Redacted { .. } => Self::Redactions,
            Public::MemberRemoved { .. } | Public::KeyChanged(_) | Public::Closed => Self::Owner,
            _ => Self::General,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Used {
    entries: u64,
    bytes: u64,
}

/// What one thread uses.
#[derive(Clone, Debug, Default)]
pub(crate) struct Usage {
    pools: HashMap<Pool, Used>,
    members: HashMap<MemberId, u64>,
}

impl Usage {
    pub(crate) fn add(&mut self, pool: Pool, member: MemberId, entries: u64, bytes: u64) {
        let used = self.pools.entry(pool).or_default();
        used.entries += entries;
        used.bytes += bytes;
        *self.members.entry(member).or_default() += bytes;
    }

    /// A body of `bytes` was erased.
    pub(crate) fn erased(&mut self, pool: Pool, member: MemberId, bytes: u64) {
        let used = self.pools.entry(pool).or_default();
        used.bytes = used.bytes.saturating_sub(bytes);
        let of_member = self.members.entry(member).or_default();
        *of_member = of_member.saturating_sub(bytes);
    }

    fn of(&self, pool: Pool) -> Used {
        self.pools.get(&pool).copied().unwrap_or_default()
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.pools.values().map(|used| used.bytes).sum()
    }

    /// Where an entry of `bytes` goes: the common space while it lasts, then
    /// the part kept back for its kind.
    pub(crate) fn pool_for(&self, public: &Public, bytes: u64, limits: &Limits) -> Option<Pool> {
        let fits = |pool, entries, most| {
            let used = self.of(pool);
            used.entries < entries && used.bytes.saturating_add(bytes) <= most
        };
        // Both parts kept back come out of the thread's limit.
        let back_entries = limits.reserve_entries.saturating_mul(2);
        let back_bytes = limits.reserve_bytes.saturating_mul(2);
        if fits(
            Pool::General,
            limits.thread_entries.saturating_sub(back_entries),
            limits.thread_bytes.saturating_sub(back_bytes),
        ) {
            return Some(Pool::General);
        }
        let kept = Pool::kept_for(public);
        (kept != Pool::General && fits(kept, limits.reserve_entries, limits.reserve_bytes))
            .then_some(kept)
    }

    /// Whether `member` may store `bytes` more. Only content counts against a
    /// share: the entries that secure a thread always may be written.
    pub(crate) fn member_fits(&self, member: MemberId, bytes: u64, limits: &Limits) -> bool {
        let used = self.members.get(&member).copied().unwrap_or_default();
        used.saturating_add(bytes) <= limits.member_bytes
    }

    /// How much of the common space is used, in percent.
    pub(crate) fn percent(&self, limits: &Limits) -> u8 {
        let used = self.of(Pool::General);
        let share = |used: u64, kept_back: u64, most: u64| {
            let most = most.saturating_sub(kept_back.saturating_mul(2)).max(1);
            (used.saturating_mul(100) / most).min(100) as u8
        };
        share(used.entries, limits.reserve_entries, limits.thread_entries).max(share(
            used.bytes,
            limits.reserve_bytes,
            limits.thread_bytes,
        ))
    }
}

/// Whether the whole server, holding `used` bytes, has room for an entry.
/// General entries stop first, then redactions, and the owner's last.
pub(crate) fn server_fits(used: u64, public: &Public, bytes: u64, limits: &Limits) -> bool {
    let kept_back = match Pool::kept_for(public) {
        Pool::General => limits.server_reserve_bytes.saturating_mul(2),
        Pool::Redactions => limits.server_reserve_bytes,
        Pool::Owner => 0,
    };
    used.saturating_add(bytes) <= limits.server_bytes.saturating_sub(kept_back)
}

#[cfg(test)]
mod tests {
    use duet_protocol::thread::{Hash, ProducerId, entry::EntryId};

    use super::*;

    fn redacted() -> Public {
        Public::Redacted {
            target: EntryId {
                member: MemberId(2),
                producer: ProducerId([0; 16]),
                n: 1,
            },
            body_hash: Hash::ZERO,
        }
    }

    #[test]
    fn redactions_cannot_use_up_what_the_owner_needs() {
        let limits = Limits {
            thread_entries: 7,
            thread_bytes: 10_000,
            reserve_entries: 2,
            reserve_bytes: 1_000,
            ..Limits::default()
        };
        let mut usage = Usage::default();
        let mut fill = |public: &Public| {
            let mut stored = 0;
            while let Some(pool) = usage.pool_for(public, 300, &limits) {
                usage.add(pool, MemberId(2), 1, 300);
                stored += 1;
            }
            stored
        };
        assert_eq!(fill(&Public::Content), 3, "7 less what is kept back twice");
        assert_eq!(fill(&redacted()), 2);
        assert_eq!(fill(&Public::Closed), 2, "its own part is still there");
        assert_eq!(usage.percent(&limits), 100);
    }

    #[test]
    fn a_full_server_still_takes_a_redaction_and_then_a_removal() {
        let limits = Limits {
            server_bytes: 1_000,
            server_reserve_bytes: 100,
            ..Limits::default()
        };
        let fits = |used, public: &Public| server_fits(used, public, 50, &limits);
        assert!(fits(750, &Public::Content));
        assert!(!fits(751, &Public::Content));
        assert!(fits(850, &redacted()));
        assert!(!fits(851, &redacted()));
        assert!(fits(950, &Public::Closed));
        assert!(!fits(951, &Public::Closed));
    }

    #[test]
    fn an_erased_body_gives_its_space_back() {
        let mut usage = Usage::default();
        usage.add(Pool::General, MemberId(2), 1, 500);
        usage.erased(Pool::General, MemberId(2), 270);
        assert_eq!(usage.bytes(), 230);
        let limits = Limits {
            member_bytes: 240,
            ..Limits::default()
        };
        assert!(usage.member_fits(MemberId(2), 10, &limits));
        assert!(!usage.member_fits(MemberId(2), 11, &limits));
    }
}
