//! What guests cost the host: the model tokens (and cost, when the source
//! prices them) of the turns each guest's approved prompts started.
//!
//! The [`Ledger`] keeps one account per guest. The host records each
//! prompt it delivers ([`Ledger::delivered`]); the source reader, through
//! a [`Meter`], recognises the turn that prompt starts in the agent's own
//! record (a transcript, opencode's messages, a Sheprd chat) and charges
//! what that turn spent to its guest. A source that reports no usage
//! leaves it unknown: shown as such, never guessed.
//!
//! Caps are checked by `duet_protocol::usage::GuestUsage::budget`, the one
//! rule; the host refuses a guest's input past it (see `host`).

mod meter;
pub(crate) mod tool;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use duet_protocol::{
    Input,
    guest::Guest,
    usage::{Budget, Cap, GuestUsage, Tokens, describe_cap},
};
use tokio::sync::watch;

pub(crate) use meter::{Meter, REMEMBERED, micros};

use crate::guests::who;

/// Delivered prompts waiting to be seen in the source, per guest: a
/// guest past it loses track of its own oldest, never another's.
const MAX_PENDING_PER_GUEST: usize = 8;

/// How long a delivered prompt may take to show up in the source.
const PENDING_FOR: Duration = Duration::from_secs(10 * 60);

/// How long a prompt relayed to a Sheprd chat may wait there: the person
/// decides in Sheprd, which keeps it for 15 minutes.
const NAMED_FOR: Duration = Duration::from_secs(20 * 60);

/// Accounts kept; guests get new ids when they rejoin. The oldest is
/// dropped past this, its usage with it: the relay holds at most 16
/// guests at once, so only a share with hundreds of joins gets here.
const MAX_ACCOUNTS: usize = 256;

/// What the shared session reports about the agent's spending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Measures {
    pub(crate) tokens: bool,
    pub(crate) cost: bool,
}

impl Measures {
    pub(crate) const NOTHING: Self = Self {
        tokens: false,
        cost: false,
    };
    pub(crate) const TOKENS: Self = Self {
        tokens: true,
        cost: false,
    };
    pub(crate) const TOKENS_AND_COST: Self = Self {
        tokens: true,
        cost: true,
    };

    /// For `share_status`: what is counted per guest here.
    pub(crate) fn describe(self) -> &'static str {
        match (self.tokens, self.cost) {
            (true, true) => "tokens and cost of the turns their prompts start",
            (true, false) => "tokens of the turns their prompts start; this session gives no cost",
            _ => "prompts only: this session does not report usage, so tokens and cost are unknown",
        }
    }
}

/// How a delivered prompt shows in the source, so its turn is matched
/// only in the exact form the sink wrote it: guest text is untrusted, and
/// duet's frame is public.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// Starts no turn of its own (the inbox): nothing to match.
    Untracked,
    /// The source names the guest on the turn itself (a Sheprd chat).
    Named(String),
    /// Typed into a terminal, framed on one line (`framing::line`): the
    /// turn is exactly those words.
    Typed,
    /// Sent as a whole message, framed (`framing::block`): the turn is
    /// exactly those words, inside a Claude Code channel tag at most.
    Framed,
}

/// What one turn, or one message of it, spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Spent {
    pub(crate) tokens: Tokens,
    /// Millionths of a US dollar, when the source prices it.
    pub(crate) cost_micros: Option<u64>,
}

#[derive(Default)]
struct Account {
    /// How the supervisor reads who it is, safe to print.
    who: String,
    prompts: u32,
    tokens: Tokens,
    cost_micros: u64,
    /// Some turn of this guest's came without a cost.
    unpriced: bool,
    /// Its own cap, over the share's default.
    cap: Option<Cap>,
    /// The supervisor was told it reached its cap.
    told: bool,
    /// A delivered prompt's turn was never found (its words did not show
    /// as sent): what this guest spent is unknown from then on.
    lost: bool,
    /// The supervisor was told it became unknown.
    told_lost: bool,
}

struct Pending {
    guest: String,
    text: String,
    form: Form,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    /// What the source measures now.
    measures: Measures,
    /// What it will measure once its record is found (a terminal's
    /// harness transcript may come later): caps are checked against it.
    expected: Measures,
    default_cap: Cap,
    accounts: BTreeMap<String, Account>,
    /// Account ids in the order they were opened, to drop the oldest.
    order: VecDeque<String>,
    pending: VecDeque<Pending>,
    dirty: BTreeSet<String>,
}

struct Shared {
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
}

/// One share's guest accounts.
#[derive(Clone)]
pub(crate) struct Ledger(Arc<Shared>);

/// A guest's usage that changed, for the relay and the supervisor.
pub(crate) struct Changed {
    pub(crate) guest: String,
    pub(crate) who: String,
    pub(crate) usage: GuestUsage,
    /// It reached its cap just now.
    pub(crate) reached: bool,
    /// Its usage became unknown just now: a prompt's turn was never found.
    pub(crate) lost: bool,
}

impl Ledger {
    pub(crate) fn new(default_cap: Cap) -> Self {
        Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                default_cap,
                ..Inner::default()
            }),
            changed: watch::channel(0).0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn weak(&self) -> Weak<Shared> {
        Arc::downgrade(&self.0)
    }

    fn bump(&self) {
        self.0.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Wakes when some guest's usage changed; see [`Self::take_changes`].
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    /// What the source measures, from now on.
    pub(crate) fn set_measures(&self, measures: Measures) {
        let mut inner = self.lock();
        inner.measures = measures;
        inner.expected = measures;
        let ids: Vec<String> = inner.accounts.keys().cloned().collect();
        inner.dirty.extend(ids);
        drop(inner);
        self.bump();
    }

    /// What the source will measure once it finds its record; until
    /// then usage is unknown.
    pub(crate) fn expect(&self, measures: Measures) {
        self.lock().expected = measures;
    }

    /// Refuse a cap on something this session cannot measure: it would
    /// refuse every prompt, and the person should hear why now.
    pub(crate) fn measurable(&self, cap: &Cap) -> Result<(), String> {
        let measures = self.lock().expected;
        if cap.tokens.is_some() && !measures.tokens {
            return Err(
                "this session does not report token usage, so a token cap cannot \
                        apply: guests' prompts would all be refused"
                    .into(),
            );
        }
        if cap.cost_micros.is_some() && !measures.cost {
            return Err(
                "this session reports no cost, so a cost cap cannot apply; set a \
                        token cap instead"
                    .into(),
            );
        }
        Ok(())
    }

    /// Set the cap of one guest (by id), or the share's default with none.
    /// An empty cap removes it: the guest falls back to the default.
    pub(crate) fn set_cap(&self, guest: Option<&Guest>, cap: Cap) -> Result<(), String> {
        self.measurable(&cap)?;
        let mut inner = self.lock();
        match guest {
            None => {
                inner.default_cap = cap;
                let ids: Vec<String> = inner.accounts.keys().cloned().collect();
                inner.dirty.extend(ids);
            },
            Some(guest) => {
                let account = inner.account(guest);
                account.cap = (!cap.is_none()).then_some(cap);
                inner.dirty.insert(guest.id.clone());
            },
        }
        for account in inner.accounts.values_mut() {
            account.told = false;
        }
        drop(inner);
        self.bump();
        Ok(())
    }

    /// The cap `guest` is held to now (its own, else the share's), or the
    /// share's with no guest.
    pub(crate) fn cap(&self, guest: Option<&Guest>) -> Cap {
        let inner = self.lock();
        guest
            .and_then(|guest| inner.accounts.get(&guest.id))
            .and_then(|account| account.cap)
            .unwrap_or(inner.default_cap)
    }

    /// Whether `guest` may still send input, and its usage. Input with no
    /// guest (older relays name none) falls under the share's cap, on
    /// usage duet cannot charge to anyone: unknown, so a cap refuses it.
    pub(crate) fn budget(&self, guest: Option<&Guest>) -> (Budget, GuestUsage) {
        let mut inner = self.lock();
        inner.expire();
        let usage = inner.usage_of(guest);
        (usage.budget(), usage)
    }

    /// Admit `input` from `guest` against its cap, right before it is
    /// delivered, and record a prompt as delivered in the same step: two
    /// prompts sent at once cannot both pass before either is counted.
    /// `written` is the prompt as the sink writes it (`Sink::written`):
    /// its turn is matched against those words, frame and all.
    /// On a refusal, the guest's usage and the supervisor's note.
    pub(crate) fn admit(
        &self,
        guest: Option<&Guest>,
        input: &Input,
        form: Form,
        written: &str,
    ) -> Result<(), (GuestUsage, String)> {
        let mut inner = self.lock();
        inner.expire();
        let usage = inner.usage_of(guest);
        if let Some(note) = refusal_note(guest, usage.budget_for(input), &usage) {
            return Err((usage, note));
        }
        if let (Some(guest), Input::Prompt { .. }) = (guest, input) {
            inner.record(guest, written, form);
        }
        drop(inner);
        self.bump();
        Ok(())
    }

    /// Take back what [`Self::admit`] recorded: the delivery failed.
    pub(crate) fn withdraw(&self, guest: Option<&Guest>, input: &Input, written: &str) {
        let (Some(guest), Input::Prompt { .. }) = (guest, input) else {
            return;
        };
        let mut inner = self.lock();
        if let Some(index) = inner
            .pending
            .iter()
            .rposition(|p| p.guest == guest.id && p.text == written)
        {
            inner.pending.remove(index);
        }
        if let Some(account) = inner.accounts.get_mut(&guest.id) {
            account.prompts = account.prompts.saturating_sub(1);
        }
        inner.dirty.insert(guest.id.clone());
        drop(inner);
        self.bump();
    }

    /// A prompt of `guest`'s reached the agent, in `form`, with no cap
    /// check: [`Self::admit`] without the check, for tests.
    #[cfg(test)]
    pub(crate) fn delivered(&self, guest: Option<&Guest>, text: &str, form: Form) {
        let Some(guest) = guest else {
            return;
        };
        self.lock().record(guest, text, form);
        self.bump();
    }

    /// The words a message sink writes for `guest`'s `text`, for tests.
    #[cfg(test)]
    pub(crate) fn framed(guest: &Guest, text: &str) -> String {
        crate::framing::block(&who(Some(guest)), text)
    }

    /// The same, as a fixture's JSON string body (quotes and line breaks
    /// escaped), for tests reading recorded sources.
    #[cfg(test)]
    pub(crate) fn framed_json(guest: &Guest, text: &str) -> String {
        let quoted = serde_json::to_string(&Self::framed(guest, text)).unwrap_or_default();
        quoted.trim_matches('"').to_owned()
    }

    /// Make every pending delivery `by` older, for tests of expiry.
    #[cfg(test)]
    pub(crate) fn age(&self, by: Duration) {
        for pending in &mut self.lock().pending {
            pending.at = pending.at.checked_sub(by).unwrap_or(pending.at);
        }
    }

    /// The guest whose delivered prompt `turn` is, if any: a prompt
    /// framed by duet with the guest's words after the frame, or one typed
    /// into a terminal exactly as sent. Each delivery is claimed once.
    fn claim(&self, turn: &str) -> Option<String> {
        let mut inner = self.lock();
        inner.expire();
        let index = inner
            .pending
            .iter()
            .position(|pending| is_turn_of(turn, &pending.text, &pending.form))?;
        inner.pending.remove(index).map(|pending| pending.guest)
    }

    /// A guest the source itself names (a Sheprd chat), if it has an
    /// account: one that sent prompts through this share.
    /// It also takes the guest's oldest Sheprd delivery as seen: its
    /// turn started.
    fn known(&self, id: &str) -> Option<String> {
        let mut inner = self.lock();
        if let Some(index) = inner
            .pending
            .iter()
            .position(|pending| matches!(&pending.form, Form::Named(source) if source == id))
        {
            return inner.pending.remove(index).map(|pending| pending.guest);
        }
        inner.accounts.contains_key(id).then(|| id.to_owned())
    }

    /// Charge what a turn of `guest`'s spent.
    fn spend(&self, guest: &str, spent: Spent) {
        let mut inner = self.lock();
        let Some(account) = inner.accounts.get_mut(guest) else {
            return;
        };
        account.tokens = account.tokens.saturating_add(spent.tokens);
        match spent.cost_micros {
            Some(cost) => account.cost_micros = account.cost_micros.saturating_add(cost),
            None => account.unpriced = true,
        }
        inner.dirty.insert(guest.to_owned());
        drop(inner);
        self.bump();
    }

    /// Guests whose usage changed since the last call.
    pub(crate) fn take_changes(&self) -> Vec<Changed> {
        let mut inner = self.lock();
        let dirty = std::mem::take(&mut inner.dirty);
        dirty
            .into_iter()
            .filter_map(|id| {
                let usage = inner.usage(&id);
                let account = inner.accounts.get_mut(&id)?;
                let reached = usage.budget() == Budget::Reached && !account.told;
                account.told |= reached;
                let lost = account.lost && !account.told_lost;
                account.told_lost |= lost;
                Some(Changed {
                    who: account.who.clone(),
                    guest: id,
                    usage,
                    reached,
                    lost,
                })
            })
            .collect()
    }

    /// Whether a guest has a cap it can no longer send under: reached,
    /// or on usage duet cannot count for it.
    pub(crate) fn at_cap(&self, id: &str) -> bool {
        let inner = self.lock();
        inner.accounts.contains_key(id)
            && matches!(
                inner.usage(id).budget(),
                Budget::Reached | Budget::Unmeasured
            )
    }

    /// One guest's usage, as one line, if it has an account.
    pub(crate) fn describe(&self, id: &str) -> Option<String> {
        let inner = self.lock();
        inner
            .accounts
            .contains_key(id)
            .then(|| inner.usage(id).describe())
    }

    /// Every guest's usage, for `share_status`.
    pub(crate) fn report(&self) -> String {
        let inner = self.lock();
        let mut lines = vec![format!(
            "Guest usage, counted as {}.",
            inner.measures.describe()
        )];
        if inner.expected != inner.measures {
            lines.push(
                "The agent's transcript is not found yet: usage is unknown until it is.".into(),
            );
        }
        if let Some(cap) = describe_cap(&inner.default_cap) {
            lines.push(format!(
                "Each guest's cap: {cap}; past it, their prompts are refused."
            ));
        }
        if inner.accounts.is_empty() {
            lines.push("No guest prompts yet.".into());
        }
        lines.extend(
            inner
                .accounts
                .iter()
                .map(|(id, account)| format!("- {}: {}", account.who, inner.usage(id).describe())),
        );
        lines.join("\n")
    }
}

impl Inner {
    /// Drop deliveries never seen in the source: their guests' spending
    /// is unknown from now on, since their turns were not counted.
    fn expire(&mut self) {
        let now = Instant::now();
        let (kept, expired): (VecDeque<Pending>, VecDeque<Pending>) =
            std::mem::take(&mut self.pending)
                .into_iter()
                .partition(|pending| {
                    let lasts = match pending.form {
                        Form::Named(_) => NAMED_FOR,
                        _ => PENDING_FOR,
                    };
                    now.duration_since(pending.at) < lasts
                });
        self.pending = kept;
        for pending in expired {
            self.lose(&pending.guest);
        }
    }

    /// Count a delivered prompt, and wait for its turn unless untracked.
    fn record(&mut self, guest: &Guest, text: &str, form: Form) {
        self.account(guest).prompts += 1;
        if form != Form::Untracked {
            let own: Vec<usize> = (0..self.pending.len())
                .filter(|&index| self.pending[index].guest == guest.id)
                .collect();
            if own.len() >= MAX_PENDING_PER_GUEST {
                self.pending.remove(own[0]);
                self.lose(&guest.id);
            }
            self.pending.push_back(Pending {
                guest: guest.id.clone(),
                text: text.to_owned(),
                form,
                at: Instant::now(),
            });
        }
        self.dirty.insert(guest.id.clone());
    }

    fn lose(&mut self, id: &str) {
        if let Some(account) = self.accounts.get_mut(id) {
            account.lost = true;
            self.dirty.insert(id.to_owned());
        }
    }

    /// What an account with nothing spent reports here.
    fn blank(&self) -> GuestUsage {
        GuestUsage {
            prompts: 0,
            tokens: self.measures.tokens.then(Tokens::default),
            cost_micros: self.measures.cost.then_some(0),
            cap: self.default_cap,
            waiting: false,
        }
    }

    /// A guest's usage; with no guest, nothing can be counted for it.
    fn usage_of(&self, guest: Option<&Guest>) -> GuestUsage {
        match guest {
            Some(guest) => self.usage(&guest.id),
            None => GuestUsage {
                tokens: None,
                cost_micros: None,
                ..self.blank()
            },
        }
    }

    fn usage(&self, id: &str) -> GuestUsage {
        let Some(account) = self.accounts.get(id) else {
            return self.blank();
        };
        let known = !account.lost;
        GuestUsage {
            prompts: account.prompts,
            tokens: (known && self.measures.tokens).then_some(account.tokens),
            cost_micros: (known && self.measures.cost && !account.unpriced)
                .then_some(account.cost_micros),
            cap: account.cap.unwrap_or(self.default_cap),
            waiting: self.pending.iter().any(|pending| pending.guest == id),
        }
    }

    fn account(&mut self, guest: &Guest) -> &mut Account {
        if !self.accounts.contains_key(&guest.id) {
            if self.order.len() == MAX_ACCOUNTS
                && let Some(oldest) = self.order.pop_front()
            {
                self.accounts.remove(&oldest);
            }
            self.order.push_back(guest.id.clone());
        }
        let account = self.accounts.entry(guest.id.clone()).or_default();
        account.who = who(Some(guest));
        account
    }
}

/// Whether the host refuses `input` for its guest's cap: the guest's
/// usage, and the note for the supervisor (see `GuestUsage::budget_for`).
pub(crate) fn refusal(
    input: &Input,
    guest: Option<&Guest>,
    ledger: &Ledger,
) -> Option<(GuestUsage, String)> {
    let (_, usage) = ledger.budget(guest);
    refusal_note(guest, usage.budget_for(input), &usage).map(|note| (usage, note))
}

/// What the supervisor reads when a guest is refused for its cap.
fn refusal_note(guest: Option<&Guest>, budget: Budget, usage: &GuestUsage) -> Option<String> {
    let (who, named) = (who(guest), guest.is_some());
    let cap = describe_cap(&usage.cap).unwrap_or_default();
    Some(match budget {
        Budget::Within => return None,
        Budget::Unmeasured if !named => format!(
            "refused {who}'s input: the share has a cap of {cap}, and the relay names no \
             guest, so duet cannot count it (update the relay, or lift the cap)"
        ),
        Budget::Unmeasured => {
            format!("refused {who}'s input: its cap of {cap} is on usage duet cannot count for it")
        },
        Budget::Reached => format!(
            "refused {who}'s input: it reached its cap of {cap} ({})",
            usage.describe()
        ),
        Budget::Waiting => format!(
            "refused {who}'s input: under its cap of {cap}, its last prompt is not counted yet"
        ),
        Budget::Uncountable => {
            format!("refused {who}'s keys: under its cap of {cap}, only prompts can be counted")
        },
    })
}

/// Whether going from cap `old` to `new` lets a guest spend more: a limit
/// removed or raised. Such a change asks the person first, since a
/// guest's prompt may have asked the host's agent for it.
pub(crate) fn loosens(old: &Cap, new: &Cap) -> bool {
    let looser = |old: Option<u64>, new: Option<u64>| match (old, new) {
        (Some(_), None) => true,
        (Some(old), Some(new)) => new > old,
        (None, _) => false,
    };
    looser(old.tokens, new.tokens) || looser(old.cost_micros, new.cost_micros)
}

/// A cap given in dollars, as millionths: `None` unless positive.
pub(crate) fn dollars_to_micros(dollars: f64) -> Option<u64> {
    micros(dollars).filter(|micros| *micros > 0)
}

/// Whether a user turn in the source is the prompt duet delivered as
/// `sent`, the words the sink wrote, frame and all (a Claude Code channel
/// message wraps them in its tag). The frame names the guest, and guest
/// text inside is defused so it cannot hold a frame of its own: no guest
/// can write words that read as another's delivery, or hide its own.
fn is_turn_of(turn: &str, sent: &str, form: &Form) -> bool {
    let (turn, sent) = (turn.trim(), sent.trim());
    if sent.is_empty() {
        return false;
    }
    match form {
        Form::Untracked | Form::Named(_) => false,
        Form::Typed => turn == sent,
        Form::Framed => {
            let turn = match turn.strip_prefix("<channel ") {
                Some(tagged) => tagged
                    .split_once('>')
                    .map(|(_, inner)| inner.trim())
                    .and_then(|inner| inner.strip_suffix("</channel>"))
                    .unwrap_or_default()
                    .trim(),
                None => turn,
            };
            turn == sent
        },
    }
}

#[cfg(test)]
mod tests;
