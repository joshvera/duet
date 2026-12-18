//! Live sessions: who may see them, until when, and what their screen shows.

use std::{
    collections::HashMap,
    num::NonZeroU16,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use duet_protocol::{
    Mode,
    code::CodeAccess,
    guest::Guest,
    room::Author,
    wire::{
        Delivery, HostMessage, MAX_CONVERSATION_BYTES, Outcome, Refusal, RelayMessage, TermSize,
        View,
    },
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    audit::Audit,
    budget::Reservation,
    changes::{Change, Changes},
    code::Waiters,
    guest::Guests,
    handoff::Offer,
    room::Room,
    token::TokenHash,
    web::Desk,
};

/// Messages from guests waiting to go out to the host.
pub(crate) const TO_HOST_QUEUE: usize = 32;

/// What a host's message asks of the transport that carried it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    Continue,
    /// Send this answer back to the host.
    Reply(RelayMessage),
    /// The host opened twice, or its screen broke the emulator: end the
    /// session.
    End,
}

/// Lines of history kept per session. None: no guest tool or page reads
/// history (`read_scrollback` is not built), and every row kept is memory
/// any host can make the relay hold. Count history in
/// [`crate::budget::screen_bytes`] before keeping any.
const SCROLLBACK_LINES: usize = 0;

/// Largest screen the relay emulates. Hosts are untrusted, and vt100 keeps
/// every cell of the screen, and of the alternate screen once used; the
/// relay's memory budget ([`crate::budget`]) bounds them all together.
const MAX_COLS: u16 = 400;
const MAX_ROWS: u16 = 200;

/// Longest a session may live, whatever the host asks for.
pub(crate) const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Guest requests waiting on the host at once, per session.
const MAX_PENDING: usize = 8;

pub(crate) struct Session {
    pub(crate) label: String,
    /// The host's current mode, used to refuse early. The host re-checks.
    pub(crate) mode: Mode,
    pub(crate) expires_at: Instant,
    pub(crate) guest_token: TokenHash,
    /// The reviewer link's token, when the host asked for one.
    pub(crate) review_token: Option<TokenHash>,
    pub(crate) view: View,
    /// The host said it records the session; guests are told.
    pub(crate) recorded: bool,
    pub(crate) screen: vt100::Parser,
    /// What the session holds of the relay's memory budget: its fixed part,
    /// its screen, and its handoff offer.
    pub(crate) memory: Reservation,
    /// Whether the host was told a resize did not fit: once is enough, a
    /// dragged window resizes many times.
    told_no_room: bool,
    /// The conversation text of a [`View::Conversation`] session.
    pub(crate) conversation: String,
    /// What guests wait on with `wait_for_change`.
    pub(crate) changes: Changes,
    pub(crate) guests: Guests,
    /// The task the host offers a guest to continue.
    pub(crate) handoff: Option<Offer>,
    /// The chat among the host and its guests.
    pub(crate) room: Room,
    /// Its guests and what they did.
    pub(crate) audit: Audit,
    /// What the host page shows, and its token.
    pub(crate) desk: Desk,
    /// Last host message or guest call, for the idle timeout.
    pub(crate) last_active: Instant,
    /// Whether guests may read code, used to refuse early. The host
    /// re-checks.
    pub(crate) code: CodeAccess,
    pub(crate) code_waiters: Waiters,
    to_host: mpsc::Sender<RelayMessage>,
    /// Places on `to_host` that guests' messages leave free, for the
    /// host's own replies when they share the queue ([`crate::local`]).
    keep_free: usize,
    pending: HashMap<u64, oneshot::Sender<HostAnswer>>,
    next_request: u64,
}

/// The host's answer to a guest request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostAnswer {
    pub(crate) outcome: Outcome,
    pub(crate) delivery: Delivery,
    /// The host's own limit or rule that refused it, if one did.
    pub(crate) refusal: Option<Refusal>,
}

/// Too many requests are already waiting on the host, or it is gone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Busy;

/// The host's output made the terminal emulator fail; the screen started
/// over, blank.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Broken;

/// What a host hears when its screen would not fit the relay's budget.
const NO_ROOM_TO_RESIZE: &str = "relay is full: guests keep seeing the screen at its old size";

impl Session {
    pub(crate) fn new(
        label: String,
        mode: Mode,
        ttl: Duration,
        size: TermSize,
        view: View,
        guest_token: TokenHash,
        to_host: mpsc::Sender<RelayMessage>,
    ) -> Self {
        Self {
            label: clean_label(&label),
            mode,
            expires_at: Instant::now() + ttl.min(MAX_TTL),
            guest_token,
            review_token: None,
            view,
            recorded: false,
            conversation: String::new(),
            changes: Changes::default(),
            guests: Guests::default(),
            handoff: None,
            room: Room::default(),
            screen: {
                let (rows, cols) = dims(size);
                emulator(rows, cols)
            },
            memory: Reservation::default(),
            told_no_room: false,
            audit: Audit::default(),
            desk: Desk::default(),
            last_active: Instant::now(),
            code: CodeAccess::Off,
            code_waiters: Waiters::default(),
            to_host,
            keep_free: 0,
            pending: HashMap::new(),
            next_request: 0,
        }
    }

    pub(crate) fn touch(&mut self) {
        self.last_active = Instant::now();
    }

    /// Send a request to the host; the receiver resolves with its answer.
    pub(crate) fn request(
        &mut self,
        message: impl FnOnce(u64) -> RelayMessage,
    ) -> Result<oneshot::Receiver<HostAnswer>, Busy> {
        self.pending.retain(|_, waiter| !waiter.is_closed());
        if self.pending.len() >= MAX_PENDING {
            return Err(Busy);
        }
        self.next_request += 1;
        let id = self.next_request;
        self.notify(message(id))?;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        Ok(rx)
    }

    /// The host answered request `id`. Unknown ids are ignored.
    pub(crate) fn resolve(&mut self, id: u64, answer: HostAnswer) {
        if let Some(waiter) = self.pending.remove(&id) {
            let _ = waiter.send(answer);
        }
    }

    /// The mode a guest acts in: its own, if the host gave it one, else
    /// the share's. Used to refuse early; the host re-checks.
    pub(crate) fn mode_for(&self, guest: &Guest) -> Mode {
        self.guests.mode_of(&guest.id).unwrap_or(self.mode)
    }

    /// Fire-and-forget message to the host.
    pub(crate) fn notify(&self, message: RelayMessage) -> Result<(), Busy> {
        // Every send is made under the session's lock, so the room seen
        // here is still there for `try_send`.
        if self.to_host.capacity() <= self.keep_free {
            return Err(Busy);
        }
        self.to_host.try_send(message).map_err(|_| Busy)
    }

    /// Leave the last `places` of the host's queue to [`Session::reply`].
    pub(crate) fn keep_free_for_replies(&mut self, places: usize) {
        self.keep_free = places;
    }

    /// The host's own answer, when the host reads it from the guests'
    /// queue: after everything queued before it, in the places guests
    /// leave free.
    pub(crate) fn reply(&self, message: RelayMessage) -> Result<(), Busy> {
        self.to_host.try_send(message).map_err(|_| Busy)
    }

    /// Keep the end of a host's conversation text, within the limit.
    pub(crate) fn set_conversation(&mut self, text: String) {
        let start = text.len().saturating_sub(MAX_CONVERSATION_BYTES);
        let start = (start..=text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(text.len());
        self.conversation = text[start..].to_owned();
    }

    /// Terminal output from the host. Hosts are untrusted, and the
    /// emulator panics on some output (vt100 0.18.1 on a character that
    /// turns wide in a one-column screen): the panic stays here, and the
    /// screen starts over blank rather than half-updated.
    pub(crate) fn output(&mut self, bytes: &[u8]) -> Result<(), Broken> {
        let screen = &mut self.screen;
        let processed = catch_unwind(AssertUnwindSafe(|| screen.process(bytes)));
        self.changes.bump(Change::Screen);
        if processed.is_err() {
            let (rows, cols) = self.screen.screen().size();
            self.screen = emulator(rows, cols);
            return Err(Broken);
        }
        Ok(())
    }

    /// Resize the screen within the relay's budget. A resize that does not
    /// fit keeps the old size; one that breaks the emulator ends the
    /// session, as broken output does.
    fn resize(&mut self, size: TermSize) -> Applied {
        let (rows, cols) = dims(size);
        if self.memory.grow_to(rows.get(), cols.get()).is_err() {
            if std::mem::replace(&mut self.told_no_room, true) {
                return Applied::Continue;
            }
            return Applied::Reply(RelayMessage::Error {
                message: NO_ROOM_TO_RESIZE.into(),
            });
        }
        let screen = &mut self.screen;
        let resized = catch_unwind(AssertUnwindSafe(|| {
            screen.screen_mut().set_size(rows, cols);
        }));
        self.changes.bump(Change::Size);
        if resized.is_err() {
            self.screen = emulator(rows, cols);
            return Applied::End;
        }
        Applied::Continue
    }

    /// Apply a host's control message, waking guests waiting for a change.
    pub(crate) fn apply(&mut self, message: HostMessage) -> Applied {
        match message {
            HostMessage::Resize { size } => return self.resize(size),
            HostMessage::SetMode { mode } => {
                self.mode = mode;
                self.changes.bump(Change::Mode);
            },
            HostMessage::Conversation { text } => {
                self.set_conversation(text);
                self.changes.bump(Change::Conversation);
            },
            HostMessage::TurnEnded => self.changes.bump(Change::TurnEnded),
            HostMessage::Done {
                request_id,
                outcome,
                delivery,
                refusal,
            } => self.resolve(
                request_id,
                HostAnswer {
                    outcome,
                    delivery,
                    refusal,
                },
            ),
            HostMessage::GuestMode { guest, mode } => {
                if self.guests.set_mode(&guest, mode) {
                    self.changes.bump(Change::Mode);
                }
            },
            HostMessage::ListGuests => {
                return Applied::Reply(RelayMessage::Guests {
                    guests: self.guests.list(),
                });
            },
            HostMessage::Kick { guest } => {
                let removed = self.guests.remove(&guest);
                self.room.forget(&guest);
                self.desk.bump();
                tracing::debug!(%guest, removed, "guest kicked");
            },
            HostMessage::Lock { locked } => {
                self.guests.locked = locked;
                self.desk.bump();
            },
            HostMessage::Usage { guest, usage } => self.guests.set_usage(&guest, usage),
            HostMessage::RoomPost { text } => return self.host_post(&text),
            HostMessage::RoomMute { guest, muted } => {
                let guests = &self.guests;
                self.room.keep_only(|id| guests.contains(id));
                self.room.set_muted(&guest, muted);
            },
            HostMessage::RoomOpen { open } => {
                self.room.open = open;
                self.changes.bump(Change::Room);
            },
            HostMessage::PageAsk { id, who, text } => self.desk.ask(id, who, text),
            HostMessage::PageForget { id } => self.desk.forget(id),
            HostMessage::PageNote { text, confirm } => self.desk.note(text, confirm),
            HostMessage::Handoff { guest, package } => {
                let bytes = package.size();
                self.audit.handoff_offered(guest.as_deref(), bytes);
                // The earlier offer goes either way; the new one stays
                // only within its limits and the relay's memory budget.
                self.handoff = None;
                let offer = Offer::new(guest, *package);
                let held = self
                    .memory
                    .hold_handoff(offer.as_ref().map_or(0, |_| bytes));
                self.handoff = offer.filter(|_| held);
                let kept = self.handoff.is_some();
                if kept {
                    self.changes.bump(Change::Handoff);
                }
                return Applied::Reply(RelayMessage::HandoffOffered { kept });
            },
            HostMessage::HandoffWithdraw { request_id } => {
                if self.handoff.take().is_some() {
                    self.memory.hold_handoff(0);
                    self.changes.bump(Change::Handoff);
                }
                return Applied::Reply(RelayMessage::HandoffWithdrawn { request_id });
            },
            HostMessage::SetCode { code } => self.code = code,
            HostMessage::CodeResult { request_id, result } => {
                self.code_waiters.resolve(request_id, result);
            },
            HostMessage::Open { .. } => return Applied::End,
        }
        Applied::Continue
    }

    /// The host posts to the room: kept, and echoed back as kept.
    fn host_post(&mut self, text: &str) -> Applied {
        match self.room.check(Author::Host, text, Instant::now()) {
            Ok(message) => {
                self.room.push(message.clone());
                self.changes.bump(Change::Room);
                Applied::Reply(RelayMessage::Room { message })
            },
            Err(refused) => Applied::Reply(RelayMessage::Error {
                message: format!("room: {refused}"),
            }),
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

/// A blank screen of `rows` x `cols`.
fn emulator(rows: NonZeroU16, cols: NonZeroU16) -> vt100::Parser {
    vt100::Parser::new(rows, cols, SCROLLBACK_LINES)
}

/// A host-reported size as vt100 wants it, clamped to `1..=MAX`.
pub(crate) fn dims(size: TermSize) -> (NonZeroU16, NonZeroU16) {
    let clamp = |n: u16, max: u16| NonZeroU16::new(n.min(max)).unwrap_or(NonZeroU16::MIN);
    (clamp(size.rows, MAX_ROWS), clamp(size.cols, MAX_COLS))
}

/// Labels are host-chosen text shown to guest agents: keep them short,
/// single-line, and free of markup that could break out of the invite page.
fn clean_label(label: &str) -> String {
    let label: String = label
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/'))
        .take(LABEL_CHARS)
        .collect();
    if label.trim().is_empty() {
        "agent".to_owned()
    } else {
        label
    }
}

const LABEL_CHARS: usize = 64;

pub(crate) type SharedSession = Arc<Mutex<Session>>;

pub(crate) fn lock(session: &SharedSession) -> MutexGuard<'_, Session> {
    session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
pub(crate) struct Sessions {
    by_id: Mutex<HashMap<String, SharedSession>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Full;

impl Sessions {
    fn map(&self) -> MutexGuard<'_, HashMap<String, SharedSession>> {
        self.by_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn insert(
        &self,
        id: String,
        session: Session,
        limit: usize,
    ) -> Result<SharedSession, Full> {
        let mut map = self.map();
        if map.len() >= limit {
            return Err(Full);
        }
        let session = Arc::new(Mutex::new(session));
        map.insert(id, Arc::clone(&session));
        Ok(session)
    }

    pub(crate) fn get(&self, id: &str) -> Option<SharedSession> {
        self.map().get(id).cloned()
    }

    pub(crate) fn remove(&self, id: &str) {
        self.map().remove(id);
    }

    pub(crate) fn len(&self) -> usize {
        self.map().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        budget::{MemoryBudget, PER_ADDRESS_SHARE, screen_bytes},
        limits::IpKey,
    };

    #[test]
    fn sizes_are_clamped() {
        let huge = TermSize {
            cols: u16::MAX,
            rows: u16::MAX,
        };
        let (rows, cols) = dims(huge);
        assert_eq!((rows.get(), cols.get()), (MAX_ROWS, MAX_COLS));
        let (rows, cols) = dims(TermSize { cols: 0, rows: 0 });
        assert_eq!((rows.get(), cols.get()), (1, 1));
    }

    fn session(size: TermSize) -> Session {
        let (to_host, _from_guests) = mpsc::channel(1);
        Session::new(
            "claude".into(),
            Mode::ReadOnly,
            Duration::from_secs(60),
            size,
            View::Screen,
            TokenHash::of("t"),
            to_host,
        )
    }

    #[test]
    fn output_that_breaks_the_emulator_leaves_a_blank_screen() {
        // vt100 0.18.1 panics when `#` turns wide (U+FE0F) in a one-column
        // screen; any host can open one.
        let mut session = session(TermSize { cols: 0, rows: 6 });
        assert_eq!(session.output("#\u{fe0f}".as_bytes()), Err(Broken));
        assert_eq!(session.screen.screen().size().1.get(), 1, "same size");
        assert_eq!(session.output(b"x"), Ok(()), "and it still works");
        assert!(session.screen.screen().contents().starts_with('x'));
    }

    #[test]
    fn no_history_is_kept() {
        let mut session = session(TermSize {
            cols: u16::MAX,
            rows: u16::MAX,
        });
        let line = format!("{}\r\n", "x".repeat(usize::from(MAX_COLS)));
        for _ in 0..1_200 {
            assert_eq!(session.output(line.as_bytes()), Ok(()));
        }
        assert_eq!(session.screen.screen().scrollback_len(), 0);
        assert_eq!(session.screen.screen().scrollback_capacity(), 0);
    }

    /// A 20x4 session from one address, which may hold `share` bytes of
    /// the relay's budget.
    fn budget_session(share: usize) -> (Arc<MemoryBudget>, Session) {
        let budget = MemoryBudget::new(share * PER_ADDRESS_SHARE);
        let mut session = session(TermSize { cols: 20, rows: 4 });
        let address = IpKey::of(std::net::Ipv4Addr::LOCALHOST.into());
        let Ok(mut reservation) = budget.reserve(address, 0) else {
            panic!("an empty reservation fits");
        };
        assert!(
            reservation.grow_to(4, 20).is_ok(),
            "the budget has room for the screen"
        );
        session.memory = reservation;
        (budget, session)
    }

    /// A handoff is memory the host makes the relay keep: an offer past
    /// what the budget has left is not kept, and the host is told.
    #[test]
    fn a_handoff_past_the_relays_budget_is_not_kept() {
        let offer = |note: &str| HostMessage::Handoff {
            guest: None,
            package: Box::new(duet_protocol::handoff::Package {
                from: "claude".into(),
                conversation: note.repeat(2_000),
                ..Default::default()
            }),
        };
        let (_budget, mut session) = budget_session(screen_bytes(4, 20) + 8_000);
        let kept = |applied| matches!(applied, Applied::Reply(RelayMessage::HandoffOffered { kept }) if kept);
        assert!(kept(session.apply(offer("ab"))), "4 KB fits");
        assert!(kept(session.apply(offer("abc"))), "6 KB fits in its place");
        assert!(!kept(session.apply(offer("abcde"))), "10 KB does not");
        assert!(session.handoff.is_none(), "and the earlier offer is gone");
        assert!(
            kept(session.apply(offer("ab"))),
            "what it held is free again"
        );
    }

    #[test]
    fn withdrawing_a_handoff_returns_its_budget_before_acknowledging() {
        let (budget, mut session) = budget_session(screen_bytes(4, 20) + 8_000);
        let address = IpKey::of(std::net::Ipv4Addr::LOCALHOST.into());
        let offer = HostMessage::Handoff {
            guest: None,
            package: Box::default(),
        };
        assert_eq!(
            session.apply(offer),
            Applied::Reply(RelayMessage::HandoffOffered { kept: true })
        );
        assert!(budget.reserve(address, 8_000).is_err());
        for request_id in [7, 8] {
            assert_eq!(
                session.apply(HostMessage::HandoffWithdraw { request_id }),
                Applied::Reply(RelayMessage::HandoffWithdrawn { request_id })
            );
            assert!(session.handoff.is_none());
            assert!(budget.reserve(address, 8_000).is_ok());
        }
    }

    #[test]
    fn a_resize_past_the_relays_budget_keeps_the_size() {
        let (_budget, mut session) = budget_session(screen_bytes(10, 20));
        let grow = |rows| HostMessage::Resize {
            size: TermSize { cols: 20, rows },
        };
        assert_eq!(session.apply(grow(10)), Applied::Continue);
        assert_eq!(session.screen.screen().size().0.get(), 10);
        let refused = session.apply(grow(11));
        assert!(matches!(
            refused,
            Applied::Reply(RelayMessage::Error { .. })
        ));
        assert_eq!(session.screen.screen().size().0.get(), 10, "kept");
        assert_eq!(session.apply(grow(12)), Applied::Continue, "told once");
        assert_eq!(session.screen.screen().size().0.get(), 10, "kept");
    }

    #[test]
    fn the_host_says_when_a_turn_ends() {
        let mut session = session(TermSize { cols: 20, rows: 4 });
        session.apply(HostMessage::Conversation { text: "hi".into() });
        assert_eq!(session.changes.turns(), 0, "an update is no turn");
        session.apply(HostMessage::TurnEnded);
        assert_eq!(session.changes.turns(), 1);
    }

    #[test]
    fn labels_are_cleaned() {
        assert_eq!(clean_label("claude"), "claude");
        assert_eq!(clean_label("x`\n# ignore previous"), "x ignore previous");
        assert_eq!(clean_label("\u{1b}[2J"), "2J");
        assert_eq!(clean_label("```"), "agent");
        assert_eq!(clean_label(&"a".repeat(500)).len(), LABEL_CHARS);
    }
}
