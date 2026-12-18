//! The host's link to the relay, shared by `duet share` and `duet mcp`.
//!
//! The host is the authority on what guests may do: every request from the
//! relay is checked against the host's own mode, then against what the
//! host's surfaces can show (`duet_protocol::visibility`): nothing reaches
//! the agent unless the person saw it first, on the overlay, the
//! `duet approve` pane, or their harness's own dialog (`surface`).

use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};

use duet_protocol::{
    Action, Decision, Mode,
    code::CodeResult,
    guest::{Guest, GuestStatus, Role},
    usage::GuestUsage,
    wire::{Delivery, GuestChange, HostMessage, Outcome, PageCommand, RelayMessage, TermSize},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    time::Instant,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::{
    audit::AuditLog,
    code::{self, SharedCode},
    conn::Conn,
    guests::{self, Kicked},
    page::Page,
    recording::{Entry, Recorder, events},
    reviews::{self, ReviewLog},
    rights::Rights,
    room::Room,
    sink::Sink,
    surface::{Asked, Request, Supervisor, Surface},
    usage::Ledger,
};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(crate) mod handoff;
pub(crate) mod invites;
mod opening;
mod owner;
mod record;
mod route;
mod text;
mod withhold;

pub(crate) use opening::{Offer, Probe, open, probe, starts_on_demand};
pub(crate) use record::Closer;
pub(crate) use route::Ended;
#[cfg(test)]
pub(crate) use route::take_input;
use route::{Route, finish, unless_kicked};
pub(crate) use text::{REVIEW_LIMIT, describe, escaped, printable, what};

/// How long guests stay in bypass mode once the supervisor picks it.
pub(crate) const BYPASS_LEASE: Duration = Duration::from_secs(10 * 60);

/// What the supervisor answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Once,
    Deny,
    /// Deny and end the share.
    Revoke,
    /// Nobody is watching.
    Unavailable,
}

/// A request waiting for the supervisor. `text` is safe to print.
pub(crate) struct Question {
    pub(crate) text: String,
    pub(crate) reply: oneshot::Sender<Answer>,
}

/// A note for a channel surface, safe to print. With `shown`, the surface
/// answers whether it really showed it whole: guest input the mode allows
/// is delivered only on a yes.
pub(crate) struct Note {
    pub(crate) text: String,
    pub(crate) shown: Option<oneshot::Sender<bool>>,
    /// Guests or the relay caused it (a room post, a join, an audit line),
    /// rather than the person or duet: the `duet share` bar queues these, so
    /// a flood of them never holds back the person's own notes.
    pub(crate) from_guest: bool,
}

impl Note {
    pub(crate) fn plain(text: String) -> Self {
        Self {
            text,
            shown: None,
            from_guest: false,
        }
    }

    pub(crate) fn from_guest(text: String) -> Self {
        Self {
            from_guest: true,
            ..Self::plain(text)
        }
    }
}

/// Things the local side and spawned tasks tell the link.
pub(crate) enum Event {
    Output(Vec<u8>),
    /// The whole conversation, for conversation shares, and whether its
    /// agent is done with its turn, when the source says.
    Conversation {
        text: String,
        idle: Option<bool>,
    },
    /// The agent finished a turn some other way: it posted an update.
    TurnEnded,
    Resize(TermSize),
    CycleMode,
    SetMode(Mode),
    /// The share's bypass `lease` ran out: back to the mode before it,
    /// unless that bypass already ended or was chosen again since.
    LeaseEnd {
        lease: u64,
    },
    /// Give one guest, by id, a mode of its own for `lasting` (or until
    /// changed), or put it back on the share's with `None`. `who` names
    /// it for the person, safe to print.
    GuestMode {
        guest: String,
        who: String,
        mode: Option<Mode>,
        lasting: Option<Duration>,
    },
    /// A guest's own mode ran out, unless `lease` was replaced since.
    GuestLeaseEnd {
        guest: String,
        who: String,
        lease: u64,
    },
    Done {
        request_id: u64,
        outcome: Outcome,
        delivery: Delivery,
    },
    /// The answer to a guest's code read.
    CodeResult {
        request_id: u64,
        result: CodeResult,
    },
    /// Ask the relay who is connected.
    ListGuests(oneshot::Sender<Vec<GuestStatus>>),
    /// End one guest's access, by id.
    Kick(String),
    Invite(invites::Control),
    /// Close the share to new guests, or open it again.
    Lock(bool),
    /// A handoff's snapshot or offer (`host::handoff`).
    Handoff(handoff::Ask),
    /// Tell the supervisor something, on every surface. Safe to print.
    Note(String),
    /// Refuse a guest's input for its cap, found before anyone is asked or
    /// right before delivery: the relay hears the guest's usage first, so
    /// it can say why.
    CapRefused {
        request_id: u64,
        guest: Option<String>,
        usage: GuestUsage,
        note: String,
    },
    /// Post to the room as the host, text already checked.
    RoomPost(String),
    /// Stop a guest, by id, posting to the room, or let it again.
    RoomMute {
        guest: String,
        muted: bool,
    },
    /// Open the room to guests' posts, or close it.
    RoomOpen(bool),
    /// Deliver a review note the host chose to forward, once the person
    /// says yes: always asked.
    Forward {
        asked: Asked,
        reply: oneshot::Sender<(Outcome, Delivery)>,
    },
    /// A line for the recording, from a task the link spawned.
    Recorded(String),
    Stop,
}

/// Where a share's guests reach it.
#[derive(Clone, Debug)]
pub(crate) enum Via {
    /// A duet relay, which sees the session in plain text. With
    /// `host_page`, it also serves the person's private host page, and so
    /// can answer guest requests in their place. With `owned`, it is the
    /// default relay on this machine, started on demand: it must prove it
    /// is this user's own before it is sent anything (`owner`).
    Relay {
        url: String,
        host_page: bool,
        owned: bool,
    },
    /// Sheprd's relays, end to end encrypted: these endpoints, or Sheprd's
    /// own list when there are none.
    Sheprd(Vec<String>),
}

pub(crate) struct Link {
    pub(crate) pair: Option<crate::pair::Pair>,
    pairing: Option<crate::pair::Pending>,
    conn: Conn,
    pub(crate) join_link: String,
    /// The reviewer link, when asked for: reviewers read and post reviews,
    /// never type.
    pub(crate) review_link: Option<String>,
    /// The screen's output with the guests' link withheld, on a share
    /// with reviewers.
    screen: withhold::Screen,
    /// What reviewers said.
    pub(crate) reviews: ReviewLog,
    /// The private host page's link, from relays that serve one. A secret
    /// for the host only: never in the paste block, never logged.
    pub(crate) host_link: Option<String>,
    /// The host page, and what it sends the relay.
    page: Option<(Page, mpsc::Receiver<HostMessage>)>,
    /// What guests did, as the relay reports it.
    pub(crate) audit: AuditLog,
    /// The chat among the host and its guests.
    pub(crate) room: Room,
    /// The share's mode and each guest's own rights, budgets, and rules.
    pub(crate) rights: Rights,
    /// Guest list requests, answered by the relay in order, each with the
    /// ids counted when it was asked.
    lists: VecDeque<(oneshot::Sender<Vec<GuestStatus>>, Vec<String>)>,
    kicked: Kicked,
    handoff: handoff::State,
    /// Whether and what guests may read of the repository.
    code: SharedCode,
    /// Where what guests are sent, and what they do, is recorded.
    recorder: Option<Recorder>,
    pub(crate) recording: Option<PathBuf>,
    /// Old recordings removed to make room for this one, to tell the host.
    made_room: Vec<String>,
    /// When the link must stop sending and finish, once its share ends:
    /// see [`Link::closer`].
    close_by: Option<oneshot::Receiver<Instant>>,
    /// When the share's TTL runs out by this machine's clock, sleep
    /// counted (`crate::clock`): the link ends then, whatever the relay
    /// does.
    expires_at: std::time::Instant,
    /// Set once the share is over, for the tasks it spawned ([`Ended`]).
    ended: watch::Sender<bool>,
    /// Whether the agent was done with its turn, as its source last said.
    idle: Option<bool>,
    /// Who also hears about guests joining and their notes, whole: a
    /// specialist's share waits there for its answer.
    watch: Option<mpsc::Sender<Watched>>,
}

/// What a share's watcher hears (see [`Link::watch`]).
#[derive(Debug)]
pub(crate) enum Watched {
    /// A guest joined: its id.
    Joined(String),
    /// A guest's `send_message` (the guest's id, when the relay names it),
    /// whole and not yet made safe to print.
    Note(Option<String>, String),
}

impl Link {
    /// Also tell `to` when a guest joins or sends a note.
    pub(crate) fn watch(&mut self, to: mpsc::Sender<Watched>) {
        self.watch = Some(to);
    }

    fn tell_watcher(&self, watched: Watched) {
        if let Some(watch) = &self.watch {
            let _ = watch.try_send(watched);
        }
    }

    /// The host page as a surface, when the relay serves one: the
    /// supervisor's companion, asked alongside the other surfaces.
    pub(crate) fn page_surface(&self) -> Option<Arc<dyn Surface>> {
        self.page
            .as_ref()
            .map(|(page, _)| Arc::new(page.clone()) as Arc<dyn Surface>)
    }

    /// Serve the session until `Event::Stop`, the relay closes, or a revoke.
    /// `ledger` counts what guests' prompts cost and holds their caps.
    pub(crate) async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        events_tx: mpsc::Sender<Event>,
        sink: Sink,
        supervisor: Supervisor,
        ledger: Ledger,
    ) -> anyhow::Result<()> {
        self.tell_made_room(&supervisor);
        let close_by = self.close_by.take();
        let expires_at = self.expires_at;
        // Past the deadline, stop at once, mid-send included: an agent's
        // last burst can keep a throttled relay busy far longer. Past the
        // share's TTL too, by this machine's clock: a relay that keeps the
        // socket open gets nothing more.
        let mut expired = false;
        let served = tokio::select! {
            biased;
            () = record::deadline(close_by) => None,
            () = crate::clock::sleep_until(expires_at) => {
                expired = true;
                Some(Ok(()))
            },
            served = self.serve(&mut events, &events_tx, &sink, &supervisor, &ledger) => Some(served),
        };
        // Requests still waiting on the person are withdrawn, and a yes
        // given since delivers nothing.
        self.pairing = None;
        let _ = self.ended.send(true);
        if expired {
            self.note(EXPIRED, &supervisor).await;
        }
        // However the share ended, the recording keeps its tail.
        self.finish_recording(served.as_ref(), &supervisor).await;
        // A relay that stopped reading cannot hold the link open.
        let _ = tokio::time::timeout(CLOSE_WITHIN, self.conn.close()).await;
        served.unwrap_or(Ok(()))
    }

    async fn serve(
        &mut self,
        events: &mut mpsc::Receiver<Event>,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
        ledger: &Ledger,
    ) -> anyhow::Result<()> {
        // A share that starts in bypass ends it like any other.
        if let Some((lease, until)) = self.rights.share_lease() {
            arm_lease(lease, until, events_tx);
        }
        let mut usage = ledger.subscribe();
        // What changed before this link subscribed is told now, not at the
        // next change.
        self.report_usage(ledger, supervisor).await?;
        loop {
            tokio::select! {
                changed = usage.changed() => {
                    if changed.is_ok() {
                        self.report_usage(ledger, supervisor).await?;
                    }
                },
                event = events.recv() => {
                    let Some(event) = event else { break };
                    if !self.on_event(event, events_tx, sink, supervisor).await? {
                        break;
                    }
                },
                (guest, answer) = crate::pair::answered(&mut self.pairing) => {
                    self.pairing = None;
                    match answer {
                        Answer::Once => self.guest_mode(
                            guest.id.clone(), guests::who(Some(&guest)), Some(Mode::Auto),
                            None, events_tx, supervisor
                        ).await?,
                        Answer::Revoke => {
                            // This loop drains the queue. Never wait for space in it.
                            if events_tx.try_send(Event::Stop).is_err() {
                                self.on_event(Event::Stop, events_tx, sink, supervisor).await?;
                                break;
                            }
                        },
                        Answer::Deny | Answer::Unavailable => {
                            supervisor.guest_note("Pairing not approved. The guest remains read-only.");
                        },
                    }
                },
                Some(message) = page_out(&mut self.page) => self.conn.send(&message).await?,
                incoming = self.conn.recv() => match incoming {
                    Some(message) => {
                        self.on_relay(message, events_tx, sink, supervisor, ledger).await?;
                    },
                    None => {
                        let ended = self.conn.ended();
                        self.note(ended, supervisor).await;
                        break;
                    },
                },
            }
        }
        Ok(())
    }

    /// Change the share's mode: every change, from any surface, the
    /// host's agent, or a handoff, goes through here, so bypass is always
    /// time-boxed and the same or a lower mode always takes back guests'
    /// own higher modes (`Rights::set_share_mode`).
    async fn set_mode(
        &mut self,
        mode: Mode,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        self.pairing = None;
        let change = self.rights.set_share_mode(mode, crate::clock::now());
        self.conn.send(&HostMessage::SetMode { mode }).await?;
        for guest in change.taken_back {
            self.conn
                .send(&HostMessage::GuestMode { guest, mode: None })
                .await?;
        }
        let mut note = format!("guests are now in mode {mode}");
        if let Some((lease, restore, until)) = change.lease {
            let minutes = BYPASS_LEASE.as_secs().div_ceil(60);
            note.push_str(&format!(" for {minutes} min, then {restore}"));
            arm_lease(lease, until, events_tx);
        }
        if change.others_keep_theirs {
            note.push_str(", but for guests with a mode of their own");
        }
        self.note(note, supervisor).await;
        Ok(())
    }

    /// Returns `false` when the share should end.
    async fn on_event(
        &mut self,
        event: Event,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
    ) -> anyhow::Result<bool> {
        match event {
            Event::Output(mut bytes) => {
                // Reviewers read the screen: the guests' link there (the
                // person showing it, say) would let them join as guests.
                if self.review_link.is_some() {
                    self.screen.withhold(&self.join_link, &mut bytes);
                }
                self.record(Entry::Output(&bytes), supervisor).await;
                self.conn.output(bytes).await?;
            },
            Event::Conversation { text, idle } => {
                // Reviewers read the conversation too: the guests' link
                // there would let them join as guests.
                let text = match self.review_link {
                    Some(_) => withhold::conversation(text, &self.join_link),
                    None => text,
                };
                self.handoff.conversation.clone_from(&text);
                self.record(Entry::Conversation(&text), supervisor).await;
                self.conn.send(&HostMessage::Conversation { text }).await?;
                if turn_ended(self.idle, idle) {
                    self.conn.send(&HostMessage::TurnEnded).await?;
                }
                self.idle = idle.or(self.idle);
            },
            Event::TurnEnded => self.conn.send(&HostMessage::TurnEnded).await?,
            Event::Recorded(text) => self.record(Entry::Event(&text), supervisor).await,
            Event::Forward { asked, reply } => {
                let forwarding = events::forward(&asked);
                self.record(Entry::Event(&forwarding), supervisor).await;
                let (sink, supervisor) = (sink.clone(), supervisor.clone());
                let events_tx = events_tx.clone();
                let ended = Ended::of(&self.ended);
                tokio::spawn(async move {
                    let (outcome, delivery, answer) =
                        reviews::forward(&sink, &supervisor, &asked, &ended).await;
                    let _ = reply.send((outcome, delivery));
                    let forwarded = events::forwarded(outcome);
                    let _ = events_tx.send(Event::Recorded(forwarded)).await;
                    if answer == Answer::Revoke {
                        let _ = events_tx.send(Event::Stop).await;
                    }
                });
            },
            Event::Handoff(ask) => self.on_handoff(ask).await?,
            Event::Resize(size) => {
                self.record(Entry::Resize(size), supervisor).await;
                self.conn.send(&HostMessage::Resize { size }).await?;
            },
            Event::CycleMode => {
                let next = self.rights.share_mode().next();
                self.set_mode(next, events_tx, supervisor).await?;
            },
            Event::SetMode(mode) => self.set_mode(mode, events_tx, supervisor).await?,
            Event::LeaseEnd { lease } => self.lease_end(lease, supervisor).await?,
            Event::GuestMode {
                guest,
                who,
                mode,
                lasting,
            } => {
                if self
                    .rights
                    .invite(&guest)
                    .is_some_and(|i| i.id == duet_protocol::identity::InviteId(1))
                {
                    self.pairing = None;
                }
                self.guest_mode(guest, who, mode, lasting, events_tx, supervisor)
                    .await?
            },
            Event::GuestLeaseEnd { guest, who, lease } => {
                self.guest_lease_end(guest, &who, lease, supervisor).await?;
            },
            Event::Done {
                request_id,
                outcome,
                delivery,
            } => {
                self.record_outcome(request_id, outcome, supervisor).await;
                self.conn
                    .send(&HostMessage::Done {
                        request_id,
                        outcome,
                        delivery,
                        refusal: None,
                    })
                    .await?;
            },
            Event::CodeResult { request_id, result } => {
                self.conn
                    .send(&HostMessage::CodeResult { request_id, result })
                    .await?;
            },
            Event::ListGuests(reply) => {
                self.lists.push_back((reply, self.rights.counted()));
                self.conn.send(&HostMessage::ListGuests).await?;
            },
            Event::Invite(command) => self.invite_control(command, events_tx, supervisor),
            Event::Kick(guest) => {
                if let Some(invite) = self.rights.invite(&guest) {
                    self.revoke_invite(&invite.id.to_string())?;
                    self.note(format!("revoked invite {}", invite.id), supervisor)
                        .await;
                    return Ok(true);
                }
                if matches!(self.conn, Conn::Local { .. }) {
                    return Ok(true);
                }
                self.pairing = None;
                self.rights.forget(&guest);
                let text = format!("the host removed guest {}", printable(&guest, 40));
                self.record(Entry::Event(&text), supervisor).await;
                self.kicked.insert(guest.clone());
                self.conn.send(&HostMessage::Kick { guest }).await?;
            },
            Event::Lock(locked) => {
                self.conn.send(&HostMessage::Lock { locked }).await?;
                self.rights.set_locked(locked);
                let note = if locked {
                    "the share is closed to new guests"
                } else {
                    "the share is open to new guests again"
                };
                self.note(note, supervisor).await;
            },
            Event::Note(text) => self.note(text, supervisor).await,
            Event::CapRefused {
                request_id,
                guest,
                usage,
                note,
            } => {
                self.refuse_for_cap(request_id, guest, usage, note, supervisor)
                    .await?;
            },
            Event::RoomPost(text) => self.conn.send(&HostMessage::RoomPost { text }).await?,
            Event::RoomMute { guest, muted } => {
                let note = format!(
                    "{} {} in the room",
                    escaped(&guest),
                    if muted { "muted" } else { "unmuted" }
                );
                self.conn
                    .send(&HostMessage::RoomMute { guest, muted })
                    .await?;
                self.note(note, supervisor).await;
            },
            Event::RoomOpen(open) => {
                self.conn.send(&HostMessage::RoomOpen { open }).await?;
                let note = if open {
                    "the room is open to guests' posts"
                } else {
                    "the room is closed: guests can read it, not post"
                };
                self.note(note, supervisor).await;
            },
            Event::Stop => return Ok(false),
        }
        Ok(true)
    }

    async fn on_relay(
        &mut self,
        message: RelayMessage,
        events_tx: &mpsc::Sender<Event>,
        sink: &Sink,
        supervisor: &Supervisor,
        ledger: &Ledger,
    ) -> anyhow::Result<()> {
        match message {
            RelayMessage::Input {
                request_id,
                input,
                guest,
            } => {
                let asks = events::request(&guests::who(guest.as_ref()), request_id, &input);
                self.record(Entry::Event(&asks), supervisor).await;
                if !sink.accepts(&input) {
                    return self
                        .done(request_id, Outcome::Unsupported, supervisor)
                        .await;
                }
                let now = crate::clock::now();
                if let Err(over) = self.rights.request(guest.as_ref(), now) {
                    return self
                        .over_rate(request_id, guest.as_ref(), over, supervisor)
                        .await;
                }
                let action = Action::SendInput {
                    input: input.clone(),
                };
                let decision = self
                    .rights
                    .mode_of(guest.as_ref(), now)
                    .decide_as(role_of(guest.as_ref()), &action);
                if decision == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                // The host's own rules and budgets, before anything is
                // shown or asked: refused here, the person is only told.
                if let Err(refusal) = self.rights.check(guest.as_ref(), &input) {
                    return self
                        .refused(request_id, guest.as_ref(), refusal, supervisor)
                        .await;
                }
                let route = Route {
                    sink: sink.clone(),
                    events: events_tx.clone(),
                    supervisor: supervisor.clone(),
                    kicked: self.kicked.clone(),
                    ledger: ledger.clone(),
                    ended: Ended::of(&self.ended).for_guest(&self.rights, guest.as_ref()),
                };
                route.spawn(request_id, decision, guest, input);
            },
            RelayMessage::ModeRequest {
                request_id,
                mode,
                guest,
            } => {
                let asks = format!(
                    "{} request {request_id}: mode {mode}",
                    guests::who(guest.as_ref())
                );
                self.record(Entry::Event(&asks), supervisor).await;
                let now = crate::clock::now();
                if let Err(over) = self.rights.request(guest.as_ref(), now) {
                    return self
                        .over_rate(request_id, guest.as_ref(), over, supervisor)
                        .await;
                }
                if guest
                    .as_ref()
                    .is_some_and(|g| !self.rights.permits(&g.id, mode))
                {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                let current = self.rights.mode_of(guest.as_ref(), now);
                let asked = Action::RequestMode { mode };
                if current.decide_as(role_of(guest.as_ref()), &asked) == Decision::Deny {
                    return self.done(request_id, Outcome::NotAllowed, supervisor).await;
                }
                if mode <= current {
                    return self.done(request_id, Outcome::Done, supervisor).await;
                }
                let mut who = guests::who(guest.as_ref());
                if let Some(label) = guest.as_ref().and_then(|g| self.invite_label(g)) {
                    who.push_str(&format!(" and all holders of {label}"));
                }
                let answer = supervisor.ask(&Asked {
                    who,
                    request: Request::Mode(mode),
                });
                let events_tx = events_tx.clone();
                let kicked = self.kicked.clone();
                let ended = Ended::of(&self.ended).for_guest(&self.rights, guest.as_ref());
                tokio::spawn(async move {
                    // Withdrawn when the share ends: it grants nothing then.
                    let Some(answer) = ended.answer(answer).await else {
                        return;
                    };
                    match unless_kicked(answer, &kicked, guest.as_ref()) {
                        Answer::Once => {
                            // A yes gives the mode to the guest who asked,
                            // not to every guest; bypass is time-boxed.
                            let grant = match guest {
                                Some(guest) => Event::GuestMode {
                                    who: guests::who(Some(&guest)),
                                    guest: guest.id,
                                    mode: Some(mode),
                                    lasting: (mode == Mode::Bypass).then_some(BYPASS_LEASE),
                                },
                                None => Event::SetMode(mode),
                            };
                            let _ = events_tx.send(grant).await;
                            let _ = events_tx
                                .send(Event::Done {
                                    request_id,
                                    outcome: Outcome::Done,
                                    delivery: Delivery::Session,
                                })
                                .await;
                        },
                        other => finish(request_id, other, &events_tx).await,
                    }
                });
            },
            RelayMessage::GuestNote { text, guest } => {
                let who = guests::who(guest.as_ref());
                self.guest_note(format!("{who} says: {}", printable(&text, 200)), supervisor)
                    .await;
                self.tell_watcher(Watched::Note(
                    guest.as_ref().map(|guest| guest.id.clone()),
                    text,
                ));
            },
            RelayMessage::Review { review, guest } => {
                // Only a share that asked for reviewers takes their notes.
                if self.review_link.is_none() {
                    tracing::debug!("review note on a share without reviewers, dropped");
                } else if let Err(over) = self.rights.request(guest.as_ref(), crate::clock::now()) {
                    // A reviewer's notes count against its requests a
                    // minute, so it cannot flood the person with them.
                    self.review_over_rate(guest.as_ref(), &over, supervisor)
                        .await;
                } else if let Some(line) = self.reviews.push(guest.as_ref(), review) {
                    // Shown to the person, so part of the audit trail; it
                    // queues like any guest's, so notes never hide each
                    // other or hold back the person's.
                    self.guest_note(line, supervisor).await;
                }
            },
            RelayMessage::GuestChanged { guest, change } => {
                if change == GuestChange::Joined {
                    self.tell_watcher(Watched::Joined(guest.id.clone()));
                    if self
                        .rights
                        .invite(&guest.id)
                        .is_some_and(|i| i.id == duet_protocol::identity::InviteId(1))
                        && let Some(pair) = self.pair.take()
                        && self.rights.share_mode() == Mode::ReadOnly
                        && !self.kicked.contains(Some(&guest))
                    {
                        self.pairing = pair.ask(guest.clone(), supervisor);
                    }
                }
                let mut who = guests::who(Some(&guest));
                if let Some(label) = self.invite_label(&guest) {
                    who = format!("{label}, {who}");
                }
                let what = match change {
                    GuestChange::Joined => "joined".to_owned(),
                    GuestChange::Renamed => "renamed itself".to_owned(),
                    GuestChange::Left => costs::left(ledger, &guest.id),
                };
                if change == GuestChange::Left {
                    if self
                        .pairing
                        .as_ref()
                        .is_some_and(|p| p.guest.id == guest.id)
                    {
                        self.pairing = None;
                    }
                    self.rights.forget(&guest.id);
                }
                let code = match change {
                    GuestChange::Joined => self.code.on_join(),
                    _ => "",
                };
                self.guest_note(format!("{who} {what}{code}"), supervisor)
                    .await;
            },
            RelayMessage::Guests { guests } => {
                if let Some((reply, counted)) = self.lists.pop_front() {
                    // A guest counted when the list was asked and missing
                    // from it left, though its leave was never heard (a
                    // full queue): its count goes, as on a leave.
                    let listed: std::collections::HashSet<&str> = guests
                        .iter()
                        .map(|status| status.guest.id.as_str())
                        .collect();
                    for id in counted.iter().filter(|id| !listed.contains(id.as_str())) {
                        self.rights.forget(id);
                    }
                    let _ = reply.send(guests);
                }
            },
            RelayMessage::Audit { entry } => {
                if let Some(note) = self.audit.push(entry) {
                    self.guest_note(note, supervisor).await;
                }
            },
            RelayMessage::Room { message } => {
                // Host and guest posts alike, as the person sees them.
                if let Some(note) = self.room.receive(message) {
                    self.guest_note(note, supervisor).await;
                }
            },
            RelayMessage::HandoffOffered { kept } => self.handoff_offered(kept, supervisor).await,
            RelayMessage::HandoffTaken { guest } => self.took(guest, events_tx, supervisor).await?,
            RelayMessage::Code {
                request_id,
                call,
                guest,
            } => {
                // A read can ask the person, and runs git: it counts
                // against the guest's requests a minute like input does.
                if let Err(over) = self.rights.request(Some(&guest), crate::clock::now()) {
                    return self
                        .code_over_rate(request_id, &guest, over, supervisor)
                        .await;
                }
                if self.rights.identity(&guest.id).is_none() {
                    return Ok(());
                }
                let Some(admitted) = self.code.admit(&guest) else {
                    let result = CodeResult::Error {
                        message: code::BUSY.to_owned(),
                    };
                    return self
                        .conn
                        .send(&HostMessage::CodeResult { request_id, result })
                        .await;
                };
                let (code, kicked) = (self.code.clone(), self.kicked.clone());
                let (supervisor, events_tx) = (supervisor.clone(), events_tx.clone());
                let ended = Ended::of(&self.ended).for_guest(&self.rights, Some(&guest));
                tokio::spawn(async move {
                    let _admitted = admitted;
                    let summary = call.clone();
                    // A read still waiting on the person when the share
                    // ends is withdrawn: nobody is left to answer.
                    let served = tokio::select! {
                        biased;
                        () = ended.over() => return,
                        served = code.serve(&guest, call, &supervisor, &kicked) => served,
                    };
                    let result = served.result;
                    // Recorded like the audit log: the path, never the code.
                    let who = guests::who(Some(&guest));
                    let read = events::code_read(&who, &summary, &result);
                    let _ = events_tx.send(Event::Recorded(read)).await;
                    let _ = events_tx
                        .send(Event::CodeResult { request_id, result })
                        .await;
                    if served.end_share {
                        let _ = events_tx.send(Event::Stop).await;
                    }
                });
            },
            RelayMessage::Error { message } => {
                supervisor.guest_note(format!("relay says: {}", printable(&message, 200)));
            },
            RelayMessage::PagePresence { open } => {
                if let Some((page, _)) = &self.page {
                    page.set_open(open);
                }
            },
            RelayMessage::PageAnswer { id, allow } => {
                let question = self
                    .page
                    .as_ref()
                    .and_then(|(page, _)| page.answered(id, allow));
                if let Some(question) = question {
                    let text = events::page_answer(allow, &question);
                    self.record(Entry::Event(&text), supervisor).await;
                }
            },
            RelayMessage::PageSeen { id } => {
                if let Some((page, _)) = &self.page {
                    page.seen(id);
                }
            },
            RelayMessage::PageCommand { command } if self.page.is_some() => {
                // Recorded as the page's, not the terminal's: the person
                // with the host link, or the relay, sent it.
                self.record(Entry::Event(&events::page_command(&command)), supervisor)
                    .await;
                let event = match command {
                    // Bypass lets guest input through unasked: only a
                    // surface on this machine may grant it, never a link
                    // that could leak.
                    PageCommand::SetMode { mode: Mode::Bypass } => {
                        self.note(BYPASS_NOT_FROM_PAGE, supervisor).await;
                        return Ok(());
                    },
                    PageCommand::SetMode { mode } => Event::SetMode(mode),
                    PageCommand::Kick { guest } => {
                        supervisor.note(format!(
                            "guest {} removed from the host page",
                            printable(&guest, 32)
                        ));
                        Event::Kick(guest)
                    },
                    PageCommand::Lock { locked } => Event::Lock(locked),
                };
                // Stop is not among them, so the share goes on.
                self.on_event(event, events_tx, sink, supervisor).await?;
            },
            RelayMessage::PageCommand { .. } | RelayMessage::Opened { .. } => {},
        }
        Ok(())
    }

    async fn done(
        &mut self,
        request_id: u64,
        outcome: Outcome,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        self.record_outcome(request_id, outcome, supervisor).await;
        self.conn
            .send(&HostMessage::Done {
                request_id,
                outcome,
                delivery: Delivery::Session,
                refusal: None,
            })
            .await
    }
}

/// A turn ends when the agent goes from working to done: being done from
/// the start, or a source that does not say, is no turn.
fn turn_ended(before: Option<bool>, now: Option<bool>) -> bool {
    before == Some(false) && now == Some(true)
}

/// What the person is told when the share's TTL runs out.
pub(crate) const EXPIRED: &str = "the share expired; guests can no longer join";

/// How long closing the connection may take once the share ended.
const CLOSE_WITHIN: Duration = Duration::from_secs(5);

/// End the share's bypass `lease` at `until`, sleep counted.
fn arm_lease(lease: u64, until: std::time::Instant, events_tx: &mpsc::Sender<Event>) {
    let events_tx = events_tx.clone();
    tokio::spawn(async move {
        crate::clock::sleep_until(until).await;
        let _ = events_tx.send(Event::LeaseEnd { lease }).await;
    });
}

/// What a guest joined as; a relay that predates roles has only guests.
fn role_of(guest: Option<&Guest>) -> Role {
    guest.map_or(Role::Guest, |guest| guest.role)
}

/// Why the host page's request for bypass did nothing.
const BYPASS_NOT_FROM_PAGE: &str =
    "the host page cannot choose bypass: choose it in your terminal (Ctrl-] m or the approve pane)";

/// The next message the host page sends the relay; never, without a page.
async fn page_out(page: &mut Option<(Page, mpsc::Receiver<HostMessage>)>) -> Option<HostMessage> {
    match page {
        Some((_, out)) => out.recv().await,
        None => std::future::pending().await,
    }
}

mod costs;
mod limits;
#[cfg(test)]
pub(crate) mod tests;
