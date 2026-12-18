//! What each guest may do, on the host: the share's mode, a mode of a
//! guest's own (time-boxed or not), per-guest budgets, and rules on guest
//! input. The host's link checks them for every request, before the
//! visibility step; the host's tools (`tools`) change them, asking the
//! person before anything gives guests more.
//!
//! Guests are told apart by the id the relay gives them. The relay is
//! untrusted, so a dishonest one could say a request came from the guest
//! with the most rights; it still cannot get past the visibility rule.

mod budget;
mod rules;
pub(crate) mod tools;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use budget::Usage;
use tokio::sync::Notify;

use crate::host::BYPASS_LEASE;
pub(crate) use budget::{Budget, Over};
use duet_protocol::{
    Action, Decision, Input, Mode,
    guest::Guest,
    wire::{Budget as Kind, Refusal},
};
pub(crate) use rules::{Rules, RulesSpec};

/// Whose count a request from a relay without guest ids goes to: all
/// such requests share one.
const ANONYMOUS: &str = "";

/// Guests whose use a share counts apart, at most. Ids come from the
/// relay, which is untrusted: past this, unknown ids share the anonymous
/// count, so a flood of ids cannot grow memory or get fresh budgets.
/// Guests that leave or are kicked are forgotten, and so are guests a
/// guest list leaves out (`Rights::counted`); a relay holds 16.
const MAX_COUNTED: usize = 64;

/// A mode a guest has of its own.
#[derive(Clone, Copy, Debug)]
struct Lease {
    mode: Mode,
    /// When it ends; `None` lasts until changed.
    until: Option<Instant>,
    /// Tells a lease's timer whether it is still the one it ends.
    id: u64,
}

/// The share's bypass, which ends by itself: back to `restore` at
/// `until`. Its id tells its timer whether it is still the one it ends.
#[derive(Clone, Copy, Debug)]
struct ShareLease {
    restore: Mode,
    until: Instant,
    id: u64,
}

/// What a change of the share's mode did (see [`Rights::set_share_mode`]).
#[derive(Debug, Default)]
pub(crate) struct ShareChange {
    /// A bypass started, or started again: its id, for [`Rights::lease_end`],
    /// the mode it goes back to, and when.
    pub(crate) lease: Option<(u64, Mode, Instant)>,
    /// Guests whose own, higher mode was taken back.
    pub(crate) taken_back: Vec<String>,
    /// Whether guests kept a mode of their own other than the new one.
    pub(crate) others_keep_theirs: bool,
}

/// Owned by the waiting route. Rights keeps only weak references so a
/// completed prompt and its text are released immediately.
struct PendingInput {
    id: String,
    role: duet_protocol::guest::Role,
    action: Action,
    revoked: Notify,
}

#[derive(Default)]
struct State {
    pending: Vec<Weak<PendingInput>>,
    share_mode: Option<Mode>,
    /// Set while the share is in bypass, and only then.
    share_lease: Option<ShareLease>,
    own: HashMap<String, Lease>,
    budget: Budget,
    usage: HashMap<String, Usage>,
    rules: Rules,
    next_lease: u64,
    /// Whether the share is closed to new guests, as the link last set it.
    locked: bool,
}

/// A share's guest rights. Cheap to clone: every clone is the same.
#[derive(Clone, Default)]
pub(crate) struct Rights(Arc<Mutex<State>>);

fn key(guest: Option<&Guest>) -> &str {
    guest.map_or(ANONYMOUS, |guest| guest.id.as_str())
}

impl State {
    fn mode_of(&self, id: &str, now: Instant) -> Mode {
        self.own
            .get(id)
            .filter(|lease| lease.until.is_none_or(|until| now < until))
            .map_or(self.share_mode_at(now), |lease| lease.mode)
    }

    /// Record the loss at the mutation, even if rights are restored
    /// before the waiting task runs. Sheprd supplies its own approval.
    fn recheck_pending(&self, now: Instant) {
        for pending in self.pending.iter().filter_map(Weak::upgrade) {
            let mode = self.mode_of(&pending.id, now);
            if mode.decide_as(pending.role, &pending.action) == Decision::Deny {
                pending.revoked.notify_one();
            }
        }
    }

    fn clear(&mut self, id: &str) -> bool {
        let now = crate::clock::now();
        self.recheck_pending(now);
        if self.own.remove(id).is_none() {
            return false;
        }
        self.recheck_pending(now);
        true
    }

    fn lasting_share_mode(&self) -> Mode {
        self.share_lease
            .map_or(self.share_mode.unwrap_or(Mode::ReadOnly), |lease| {
                lease.restore
            })
    }

    /// The share's mode at `now`: a bypass past its end is over, even
    /// before its timer fires.
    fn share_mode_at(&self, now: Instant) -> Mode {
        match self.share_lease {
            Some(lease) if now >= lease.until => lease.restore,
            _ => self.share_mode.unwrap_or(Mode::ReadOnly),
        }
    }

    /// Guests whose own mode is above `mode` go back to the share's.
    fn cap(&mut self, mode: Mode) -> Vec<String> {
        let above: Vec<String> = self
            .own
            .iter()
            .filter(|(_, lease)| lease.mode > mode)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &above {
            self.own.remove(id);
        }
        above
    }

    /// What is left of one guest's budget, in words; empty with no limits.
    fn remaining(&self, id: &str, now: Instant) -> String {
        self.usage.get(id).map_or_else(
            || Usage::default().remaining(&self.budget, now),
            |usage| usage.remaining(&self.budget, now),
        )
    }

    /// The guest's count: its own, or the anonymous one once
    /// [`MAX_COUNTED`] guests are counted.
    fn usage(&mut self, guest: Option<&Guest>) -> (&mut Usage, Budget) {
        let budget = self.budget;
        let mut key = key(guest);
        // One place is kept for the anonymous count itself.
        if key != ANONYMOUS && !self.usage.contains_key(key) && self.usage.len() >= MAX_COUNTED - 1
        {
            key = ANONYMOUS;
        }
        (self.usage.entry(key.to_owned()).or_default(), budget)
    }
}

impl Rights {
    /// A share starting in `share_mode`; one that starts in bypass ends
    /// it like any other, back to read-only.
    pub(crate) fn new(share_mode: Mode) -> Self {
        let rights = Self::default();
        rights.set_share_mode(share_mode, crate::clock::now());
        rights
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Register synchronously before the route's final permission check.
    pub(crate) fn input_revoked(
        &self,
        guest: Option<&Guest>,
        input: &Input,
    ) -> impl Future<Output = ()> + use<> {
        let pending = Arc::new(PendingInput {
            id: key(guest).to_owned(),
            role: crate::host::role_of(guest),
            action: Action::SendInput {
                input: input.clone(),
            },
            revoked: Notify::new(),
        });
        let mut state = self.lock();
        state.pending.retain(|entry| entry.strong_count() > 0);
        state.pending.push(Arc::downgrade(&pending));
        async move { pending.revoked.notified().await }
    }

    /// The share's mode: every guest's without one of its own, newcomers'.
    pub(crate) fn share_mode(&self) -> Mode {
        self.lock().share_mode.unwrap_or(Mode::ReadOnly)
    }

    /// The share's mode once a running bypass ends: what the share keeps
    /// for good. Giving guests more than this is asked, even during a
    /// bypass, or a change made then would outlast it.
    pub(crate) fn lasting_share_mode(&self) -> Mode {
        self.lock().lasting_share_mode()
    }

    /// The mode a guest keeps once a running share bypass ends: its own
    /// while it lasts, else [`Self::lasting_share_mode`]. A guest's own
    /// mode is compared with this, not with the bypass, so a grant made
    /// during a bypass is asked like any other.
    pub(crate) fn lasting_mode_of(&self, guest: Option<&Guest>, now: Instant) -> Mode {
        let state = self.lock();
        state
            .own
            .get(key(guest))
            .filter(|lease| lease.until.is_none_or(|until| now < until))
            .map_or(state.lasting_share_mode(), |lease| lease.mode)
    }

    /// Set the share's mode. Bypass is time-boxed whichever way it is
    /// chosen: it ends [`BYPASS_LEASE`] from `now`, back to the mode
    /// before it (choosing it again starts the time again), and any other
    /// mode ends a running bypass. The same or a lower mode takes back
    /// guests' own modes above it, so it always takes rights back from
    /// everyone; a higher one leaves guests' own modes alone.
    pub(crate) fn set_share_mode(&self, mode: Mode, now: Instant) -> ShareChange {
        let mut state = self.lock();
        // A lease may already have expired before its timer ran.
        state.recheck_pending(now);
        let previous = state.share_mode.unwrap_or(Mode::ReadOnly);
        let lease = if mode == Mode::Bypass {
            let restore = match (previous, state.share_lease) {
                (Mode::Bypass, Some(lease)) => lease.restore,
                (Mode::Bypass, None) => Mode::ReadOnly,
                (previous, _) => previous,
            };
            state.next_lease += 1;
            let id = state.next_lease;
            let until = now + BYPASS_LEASE;
            state.share_lease = Some(ShareLease { restore, until, id });
            Some((id, restore, until))
        } else {
            state.share_lease = None;
            None
        };
        state.share_mode = Some(mode);
        let taken_back = if mode <= previous {
            state.cap(mode)
        } else {
            Vec::new()
        };
        state.recheck_pending(now);
        let others_keep_theirs = state.own.values().any(|lease| lease.mode != mode);
        ShareChange {
            lease,
            taken_back,
            others_keep_theirs,
        }
    }

    /// The running bypass's id and when it ends, if any.
    pub(crate) fn share_lease(&self) -> Option<(u64, Instant)> {
        self.lock().share_lease.map(|lease| (lease.id, lease.until))
    }

    /// Bypass `lease`'s time is up: back to the mode before it, unless
    /// that bypass already ended or was chosen again since. Returns that
    /// mode and whether guests keep a mode of their own other than it.
    ///
    /// Unlike the person choosing a mode, the end takes no guest's own mode
    /// back: what a guest was given before or during the bypass was asked
    /// against the mode the share keeps after it (`lasting_mode_of`), so
    /// nothing given unasked outlasts the bypass, and what the person gave
    /// for longer is not cut short by it.
    pub(crate) fn lease_end(&self, lease: u64) -> Option<(Mode, bool)> {
        let mut state = self.lock();
        let restore = state
            .share_lease
            .filter(|running| running.id == lease)?
            .restore;
        state.share_lease = None;
        state.share_mode = Some(restore);
        state.recheck_pending(crate::clock::now());
        let others_keep_theirs = state.own.values().any(|own| own.mode != restore);
        Some((restore, others_keep_theirs))
    }

    /// The mode a guest acts in now: its own while it lasts, else the
    /// share's.
    pub(crate) fn mode_of(&self, guest: Option<&Guest>, now: Instant) -> Mode {
        self.lock().mode_of(key(guest), now)
    }

    /// Give a guest a mode of its own, for `lasting` or until changed.
    /// Returns the lease's id, for [`Self::expire`].
    pub(crate) fn grant(
        &self,
        id: &str,
        mode: Mode,
        lasting: Option<Duration>,
        now: Instant,
    ) -> u64 {
        let mut state = self.lock();
        state.recheck_pending(now);
        state.next_lease += 1;
        let lease = Lease {
            mode,
            until: lasting.map(|lasting| now + lasting),
            id: state.next_lease,
        };
        state.own.insert(id.to_owned(), lease);
        state.recheck_pending(now);
        lease.id
    }

    /// The share's mode was lowered to `mode`: guests whose own mode is
    /// above it go back to it too, so lowering the share's mode is a way
    /// to take rights back from everyone. Returns those guests' ids.
    #[cfg(test)]
    pub(crate) fn cap(&self, mode: Mode) -> Vec<String> {
        self.lock().cap(mode)
    }

    /// A guest left or was kicked: its id never comes back, so its mode
    /// and count go.
    pub(crate) fn forget(&self, id: &str) {
        let mut state = self.lock();
        state.clear(id);
        state.usage.remove(id);
    }

    /// The guests counted now, by id: those with a count or a mode of
    /// their own.
    pub(crate) fn counted(&self) -> Vec<String> {
        let state = self.lock();
        let mut ids: Vec<String> = state
            .usage
            .keys()
            .chain(state.own.keys())
            .filter(|id| id.as_str() != ANONYMOUS)
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Put a guest back on the share's mode. Returns whether it had one.
    pub(crate) fn clear(&self, id: &str) -> bool {
        self.lock().clear(id)
    }

    /// A lease's time is up: end it, unless it was replaced since.
    pub(crate) fn expire(&self, id: &str, lease: u64) -> bool {
        let mut state = self.lock();
        if state.own.get(id).is_some_and(|own| own.id == lease) {
            return state.clear(id);
        }
        false
    }

    /// Count one request the host handles against the guest's rate.
    pub(crate) fn request(&self, guest: Option<&Guest>, now: Instant) -> Result<(), Over> {
        let mut state = self.lock();
        let (usage, budget) = state.usage(guest);
        usage.request(&budget, now)
    }

    /// Check guest input against the rules, then charge it to the guest's
    /// budget. Refused input is charged nothing.
    pub(crate) fn check(&self, guest: Option<&Guest>, input: &Input) -> Result<(), Refusal> {
        let mut state = self.lock();
        state
            .rules
            .check(input)
            .map_err(|rule| Refusal::Rule { rule })?;
        let (usage, budget) = state.usage(guest);
        usage.charge(&budget, input)
    }

    pub(crate) fn budget(&self) -> Budget {
        self.lock().budget
    }

    pub(crate) fn set_budget(&self, budget: Budget) {
        self.lock().budget = budget;
    }

    /// Whether the share is closed to new guests. Unlocking gives guests
    /// more (a guest that rejoins starts a fresh budget, and a kicked one
    /// can come back), so the host's agent asks first.
    pub(crate) fn locked(&self) -> bool {
        self.lock().locked
    }

    /// The link closed the share to new guests, or opened it again.
    pub(crate) fn set_locked(&self, locked: bool) {
        self.lock().locked = locked;
    }

    pub(crate) fn rules(&self) -> Rules {
        self.lock().rules.clone()
    }

    pub(crate) fn set_rules(&self, rules: Rules) {
        self.lock().rules = rules;
    }

    /// One guest's rights and what is left of its budget, for the guest
    /// list: "mode auto (its own, 4m left); 3 of 10 prompts left".
    pub(crate) fn describe_guest(&self, id: &str, now: Instant) -> String {
        let state = self.lock();
        let share = state.share_mode.unwrap_or(Mode::ReadOnly);
        let mode = match state.own.get(id) {
            Some(lease) => match lease.until {
                None => format!("mode {} (its own)", lease.mode),
                Some(until) if now < until => format!(
                    "mode {} (its own, {} left)",
                    lease.mode,
                    left(until.duration_since(now))
                ),
                Some(_) => format!("mode {share} (the share's)"),
            },
            None => format!("mode {share} (the share's)"),
        };
        let remaining = state.remaining(id, now);
        if remaining.is_empty() {
            mode
        } else {
            format!("{mode}; {remaining}")
        }
    }

    /// A reviewer's row: it never types, so it has no mode to show, only
    /// what is left of its budget (its notes count against the rate).
    pub(crate) fn describe_reviewer(&self, id: &str, now: Instant) -> String {
        let remaining = self.lock().remaining(id, now);
        if remaining.is_empty() {
            "a reviewer: never types".into()
        } else {
            format!("a reviewer: never types; {remaining}")
        }
    }

    /// The share's own settings, for the guest list.
    pub(crate) fn describe_share(&self) -> String {
        let state = self.lock();
        format!(
            "New guests, and guests without a mode of their own, are in mode {}. Budgets: {}. \
             Rules: {}.",
            state.share_mode.unwrap_or(Mode::ReadOnly),
            state.budget.describe(),
            state.rules.describe(),
        )
    }
}

/// A short duration: `45s`, `4m`, `2h`, rounded up.
fn left(duration: Duration) -> String {
    let secs = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs.div_ceil(60)),
        _ => format!("{}h", secs.div_ceil(3_600)),
    }
}

/// What a refusal means, for the host's note: "rule deny-1", "its budget
/// of 10 prompts".
pub(crate) fn describe_refusal(refusal: &Refusal) -> String {
    match refusal {
        Refusal::Rule { rule } => format!("rule {}", duet_protocol::guest::clean_name(rule)),
        Refusal::Budget { budget, limit } => {
            let what = match budget {
                Kind::Prompts => "prompts",
                Kind::PromptChars => "prompt characters",
                Kind::RequestsPerMinute => "requests a minute",
            };
            format!("its budget of {limit} {what}")
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest(id: &str) -> Guest {
        Guest {
            id: id.into(),
            name: "Alex".into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        }
    }

    #[test]
    fn a_guest_mode_overrides_the_share_until_it_runs_out() {
        let rights = Rights::new(Mode::ReadOnly);
        let (alex, bo) = (guest("g1"), guest("g2"));
        let now = Instant::now();
        let lease = rights.grant("g1", Mode::Auto, Some(Duration::from_secs(60)), now);
        assert_eq!(rights.mode_of(Some(&alex), now), Mode::Auto);
        assert_eq!(rights.mode_of(Some(&bo), now), Mode::ReadOnly);
        assert_eq!(rights.mode_of(None, now), Mode::ReadOnly);
        assert_eq!(
            rights.describe_guest("g1", now),
            "mode auto (its own, 1m left)"
        );
        let later = now + Duration::from_secs(60);
        assert_eq!(
            rights.mode_of(Some(&alex), later),
            Mode::ReadOnly,
            "a lease past its time is over even before its timer fires"
        );
        // The share's mode moves; a guest of its own stays.
        rights.set_share_mode(Mode::Ask, now);
        let newer = rights.grant("g1", Mode::Bypass, None, now);
        assert!(!rights.expire("g1", lease), "an old timer ends nothing");
        assert_eq!(rights.mode_of(Some(&alex), later), Mode::Bypass);
        assert_eq!(rights.describe_guest("g1", later), "mode bypass (its own)");
        assert!(rights.expire("g1", newer));
        assert_eq!(rights.mode_of(Some(&alex), later), Mode::Ask);
        assert!(!rights.clear("g1"));
        assert_eq!(rights.describe_guest("g1", later), "mode ask (the share's)");
    }

    #[test]
    fn lowering_the_share_takes_back_higher_guest_modes() {
        let rights = Rights::new(Mode::Auto);
        let now = Instant::now();
        rights.grant("g1", Mode::Bypass, None, now);
        rights.grant("g2", Mode::ReadOnly, None, now);
        assert_eq!(rights.cap(Mode::Ask), ["g1"]);
        assert_eq!(rights.mode_of(Some(&guest("g2")), now), Mode::ReadOnly);
        assert!(rights.cap(Mode::Ask).is_empty());
    }

    #[test]
    fn each_guest_has_its_own_budget() -> Result<(), Refusal> {
        let rights = Rights::new(Mode::Auto);
        rights.set_budget(Budget {
            max_prompts: Some(1),
            ..Budget::default()
        });
        let (alex, bo) = (guest("g1"), guest("g2"));
        let hi = Input::Prompt { text: "hi".into() };
        rights.check(Some(&alex), &hi)?;
        rights.check(Some(&bo), &hi)?;
        assert_eq!(
            rights.check(Some(&alex), &hi),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 1
            })
        );
        let now = Instant::now();
        assert_eq!(
            rights.describe_guest("g1", now),
            "mode auto (the share's); 0 of 1 prompts left"
        );
        assert_eq!(
            rights.describe_guest("g3", now),
            "mode auto (the share's); 1 of 1 prompts left"
        );
        Ok(())
    }

    #[test]
    fn rules_refuse_before_the_budget_is_charged() -> Result<(), String> {
        let rights = Rights::new(Mode::Auto);
        rights.set_budget(Budget {
            max_prompts: Some(1),
            ..Budget::default()
        });
        rights.set_rules(Rules::compile(&RulesSpec {
            deny: vec![rules::PatternSpec::Plain("push".into())],
            ..RulesSpec::default()
        })?);
        let alex = guest("g1");
        let push = Input::Prompt {
            text: "git push".into(),
        };
        let refused = rights.check(Some(&alex), &push);
        assert_eq!(
            refused,
            Err(Refusal::Rule {
                rule: "deny-1".into()
            })
        );
        assert_eq!(
            refused.err().map(|r| describe_refusal(&r)).as_deref(),
            Some("rule deny-1")
        );
        let test = Input::Prompt {
            text: "run the tests".into(),
        };
        assert_eq!(rights.check(Some(&alex), &test), Ok(()), "nothing charged");
        assert!(rights.describe_share().contains("deny deny-1 `push`"));
        Ok(())
    }

    #[test]
    fn the_rate_counts_every_guest_apart() {
        let rights = Rights::new(Mode::Auto);
        rights.set_budget(Budget {
            requests_per_minute: Some(1),
            ..Budget::default()
        });
        let now = Instant::now();
        let (alex, bo) = (guest("g1"), guest("g2"));
        assert!(rights.request(Some(&alex), now).is_ok());
        assert!(rights.request(Some(&alex), now).is_err());
        assert!(rights.request(Some(&bo), now).is_ok());
        assert!(rights.request(None, now).is_ok());
        assert!(
            rights.request(None, now).is_err(),
            "anonymous guests share one"
        );
    }

    #[test]
    fn counts_are_bounded_and_forgotten() {
        let rights = Rights::new(Mode::Auto);
        rights.set_budget(Budget {
            requests_per_minute: Some(1),
            ..Budget::default()
        });
        let now = Instant::now();
        for n in 0..MAX_COUNTED + 10 {
            let _ = rights.request(Some(&guest(&format!("g{n}"))), now);
        }
        assert_eq!(rights.lock().usage.len(), MAX_COUNTED);
        // Past the cap, new ids share one count: the second is refused.
        let late = guest("g9999");
        assert!(rights.request(Some(&late), now).is_err());
        rights.grant("g1", Mode::Bypass, None, now);
        rights.forget("g1");
        assert_eq!(rights.mode_of(Some(&guest("g1")), now), Mode::Auto);
        assert_eq!(rights.lock().usage.len(), MAX_COUNTED - 1);
    }

    #[test]
    fn durations_round_up() {
        assert_eq!(left(Duration::from_millis(500)), "1s");
        assert_eq!(left(Duration::from_secs(61)), "2m");
        assert_eq!(left(Duration::from_secs(3_600)), "1h");
    }
}
