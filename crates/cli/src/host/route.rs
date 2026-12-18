//! A guest's input, handled in its own task: decided, shown or asked,
//! and delivered (`Route::run`).

use duet_protocol::{
    Action, Decision, Input, Mode,
    guest::Guest,
    visibility::{self, Gate},
    wire::{Delivery, Outcome},
};
use std::sync::Arc;

use futures_util::{FutureExt, future::BoxFuture};
use tokio::sync::{mpsc, watch};

use super::{Answer, Event, printable};
use crate::{
    guests::{self, Kicked},
    rights::Rights,
    sheprd::GuestAck,
    sink::Sink,
    surface::{Asked, Request, Supervisor},
    usage::{self, Form, Ledger},
};

/// What a guest request handled in its own task needs from the link.
#[derive(Clone)]
pub(super) struct Route {
    pub(super) sink: Sink,
    pub(super) events: mpsc::Sender<Event>,
    pub(super) supervisor: Supervisor,
    pub(super) kicked: Kicked,
    pub(super) rights: Rights,
    pub(super) ledger: Ledger,
    pub(super) ended: Ended,
}

/// Whether the share is over, for the tasks it spawned: a request still
/// waiting on the person is withdrawn when it ends (expired, stopped, or
/// ended from a surface), and nothing is delivered after.
#[derive(Clone)]
pub(crate) struct Ended {
    over: watch::Receiver<bool>,
    invite: Option<duet_relay::local::LocalInvite>,
    connection_bound: bool,
    /// Keeps a share that never ends open: forwards and tests outside a
    /// link.
    _open: Option<Arc<watch::Sender<bool>>>,
}

impl Default for Ended {
    /// A share that never ends.
    fn default() -> Self {
        let (open, over) = watch::channel(false);
        Self {
            over,
            invite: None,
            connection_bound: true,
            _open: Some(Arc::new(open)),
        }
    }
}

impl Ended {
    /// Over once `link` says so, or is gone.
    pub(super) fn of(link: &watch::Sender<bool>) -> Self {
        Self {
            over: link.subscribe(),
            invite: None,
            connection_bound: true,
            _open: None,
        }
    }

    pub(super) fn for_guest(mut self, rights: &Rights, guest: Option<&Guest>) -> Self {
        self.invite = guest.and_then(|g| rights.invite(&g.id));
        // A disconnect can race the lookup after the initial mode check.
        if self.invite.is_none()
            && rights
                .identity(guest.map_or("", |g| g.id.as_str()))
                .is_none()
        {
            self.over = watch::channel(true).1;
        }
        self
    }

    /// Admitted input follows the invite account across pairing redials.
    pub(super) fn for_input(mut self, rights: &Rights, guest: Option<&Guest>) -> Self {
        self.connection_bound = false;
        self.for_guest(rights, guest)
    }

    pub(super) fn invite(&self) -> Option<duet_relay::local::LocalInvite> {
        self.invite.clone()
    }

    pub(crate) fn is_over(&self) -> bool {
        self.invite.as_ref().is_some_and(|i| {
            if self.connection_bound {
                !i.live()
            } else {
                i.revoked()
            }
        }) || *self.over.borrow()
            || self.over.has_changed().is_err()
    }

    /// Wait until the share is over.
    pub(crate) async fn over(&self) {
        let mut over = self.over.clone();
        let wait = over.wait_for(|over| *over);
        if let Some(invite) = &self.invite {
            if self.connection_bound {
                tokio::select! { _ = wait => {}, () = invite.cancelled() => {} }
            } else {
                tokio::select! { _ = wait => {}, () = invite.wait_revoked() => {} }
            }
        } else {
            let _ = wait.await;
        }
    }

    /// The person's answer, unless the share ends first: then `None`, and
    /// dropping the question withdraws it from every surface.
    pub(crate) async fn answer(&self, answer: BoxFuture<'static, Answer>) -> Option<Answer> {
        tokio::select! {
            biased;
            () = self.over() => None,
            answer = answer => Some(answer),
        }
    }
}

impl Route {
    /// Handle a guest's input in its own task. The sink is bound to where
    /// the input can go as it arrives (`Sink::for_request`), and the task
    /// runs inside that binding's scope (`Sink::scoped`), so a surface
    /// asked about it knows it too (`duet acp`'s client dialog).
    pub(super) fn spawn(
        self,
        request_id: u64,
        decision: Decision,
        guest: Option<Guest>,
        input: Input,
    ) {
        let sink = self.sink.for_request();
        let route = Self {
            sink: sink.clone(),
            ..self
        };
        tokio::spawn(sink.scoped(route.run(request_id, decision, guest, input)));
    }
}

/// A guest's input taken as the host takes it from the relay, through
/// [`Route::spawn`]: what it reports comes on `events`.
#[cfg(test)]
pub(crate) fn take_input(
    sink: Sink,
    supervisor: Supervisor,
    events: mpsc::Sender<Event>,
    decision: Decision,
    guest: Option<Guest>,
    input: Input,
) {
    let route = Route {
        sink,
        events,
        supervisor,
        kicked: Kicked::default(),
        rights: Rights::new(Mode::Ask),
        ledger: Ledger::new(duet_protocol::usage::Cap::default()),
        ended: Ended::default(),
    };
    route.spawn(1, decision, guest, input);
}

/// A yes to a guest kicked while the question waited becomes a no: the
/// mode applies to every guest, so a kicked guest's request must not
/// raise it.
pub(super) fn unless_kicked(answer: Answer, kicked: &Kicked, guest: Option<&Guest>) -> Answer {
    if answer == Answer::Once && kicked.contains(guest) {
        Answer::Deny
    } else {
        answer
    }
}

pub(super) async fn finish(request_id: u64, answer: Answer, events_tx: &mpsc::Sender<Event>) {
    let outcome = match answer {
        Answer::Unavailable => Outcome::NoSupervisor,
        _ => Outcome::Denied,
    };
    let _ = events_tx
        .send(Event::Done {
            request_id,
            outcome,
            delivery: Delivery::Session,
        })
        .await;
    if answer == Answer::Revoke {
        let _ = events_tx.send(Event::Stop).await;
    }
}

impl Route {
    /// Recheck the live guest mode without charging the input budget twice.
    fn input_decision(mode: Mode, guest: Option<&Guest>, input: &Input) -> Decision {
        let action = Action::SendInput {
            input: input.clone(),
        };
        mode.decide_as(super::role_of(guest), &action)
    }

    /// A successful show alone cannot satisfy a newly required approval.
    /// Sheprd supplies its own approval gate before delivery.
    fn still_allowed(
        &self,
        account: Option<&Guest>,
        guest: Option<&Guest>,
        input: &Input,
        has_approval_gate: bool,
    ) -> bool {
        let mode = self.rights.account_mode(account, crate::clock::now());
        match Self::input_decision(mode, guest, input) {
            Decision::Allow => true,
            Decision::AskSupervisor if has_approval_gate => true,
            Decision::Deny | Decision::AskSupervisor => {
                self.supervisor.note(format!(
                    "not delivered for {}: guest rights changed while input was pending",
                    guests::who(guest)
                ));
                false
            },
        }
    }

    /// Decide where a guest's input goes, show it or wait for whoever
    /// approves it, and deliver it. `decision` is the host's, already not
    /// `Deny`.
    pub(super) async fn run(
        self,
        request_id: u64,
        decision: Decision,
        guest: Option<Guest>,
        input: Input,
    ) {
        if self.ended.is_over() {
            return self.done(request_id, Outcome::Denied).await;
        }
        // Keep the connection id for delivery and named turn attribution.
        // The account follows the authenticated invite across redials.
        let mut account = guest.clone();
        if let (Some(account), Some(invite)) = (&mut account, &self.ended.invite) {
            account.id = invite.id.to_string();
        }
        // Past its cap, nobody is asked: the guest is refused.
        if let Some((usage, note)) = usage::refusal(&input, account.as_ref(), &self.ledger) {
            return self.refuse_for_cap(request_id, account, usage, note).await;
        }
        // A Sheprd chat asks the person itself, on desktop and phone, for
        // every guest prompt: its approval stands in for duet's supervisor.
        // An older chat answers `unsupported`, and duet's own approval runs.
        let mut who = guests::who(guest.as_ref());
        if let Some(invite) = &self.ended.invite {
            who = format!("invite {}, {who}", invite.id);
        }
        let asked = Asked {
            who,
            request: Request::Input(input.clone()),
        };
        if let (Sink::Sheprd(chat), Input::Prompt { text }) = (&self.sink, &input)
            && chat.takes_guests()
        {
            // Sheprd asks and delivers itself, and its protocol (revision
            // 6) has no way to withdraw a guest prompt: a share already
            // over sends nothing.
            let revoked = self.rights.input_revoked(account.as_ref(), &input);
            if self.ended.is_over()
                || !self.still_allowed(account.as_ref(), guest.as_ref(), &input, true)
            {
                return self.done(request_id, Outcome::Denied).await;
            }
            // Sheprd's dialog is its own, so a flagged prompt is marked in
            // a note beside it.
            if let Some(warning) = asked.warning() {
                let who = &asked.who;
                self.supervisor.note(format!(
                    "WARNING {warning}: {who} sent Sheprd a prompt to approve"
                ));
            }
            // Checked and recorded at once, as below; the chat names the
            // guest on the turn, which counts it as seen.
            if let Err((usage, note)) = self.ledger.admit(
                account.as_ref(),
                &input,
                Form::Named(guest.as_ref().map(|g| g.id.clone()).unwrap_or_default()),
                text,
            ) {
                return self.refuse_for_cap(request_id, account, usage, note).await;
            }
            let mut delivery =
                std::pin::pin!(guests::to_sheprd(chat, guest.as_ref(), text, &self.kicked));
            let mut started = false;
            let result = tokio::select! {
                biased;
                () = self.ended.over() => Err("the share ended"),
                () = revoked => Err("guest rights changed"),
                outcome = async {
                    started = true;
                    delivery.as_mut().await
                } => Ok(outcome),
            };
            // Never start a send after cancellation. Only a pending
            // send can still need the person's decision in Sheprd.
            let (reply, cancelled) = match result {
                Ok(reply) => (Some(reply), None),
                Err(reason) if !started => (None, Some(reason)),
                Err(reason) => {
                    let reply = delivery.now_or_never();
                    if reply.is_none() {
                        self.supervisor.note(format!(
                            "{reason}; {}'s prompt still waits in Sheprd: deny it there, \
                             as allowing it still sends it to the agent",
                            asked.who
                        ));
                    }
                    (reply, Some(reason))
                },
            };
            // Confirmed delivery keeps its charge even after cancellation.
            if matches!(reply, Some(Ok(GuestAck::Answered(Outcome::Done)))) {
                return self.done(request_id, Outcome::Done).await;
            }
            // A lease can expire before the link handles its timer.
            let expired = cancelled.is_none()
                && Self::input_decision(
                    self.rights
                        .account_mode(account.as_ref(), crate::clock::now()),
                    guest.as_ref(),
                    &input,
                ) == Decision::Deny;
            let outcome = match reply {
                None => Some(Outcome::Denied),
                Some(Err(_)) => {
                    if let Some(reason) = cancelled.or(expired.then_some("guest rights changed")) {
                        self.supervisor.note(format!(
                            "{reason}; could not confirm delivery of {}'s prompt. \
                             Check Sheprd for a pending request",
                            asked.who
                        ));
                    }
                    Some(Outcome::Failed)
                },
                Some(Ok(ack)) => {
                    if expired {
                        self.supervisor.note(format!(
                            "guest rights changed; {}'s prompt was not delivered",
                            asked.who
                        ));
                    }
                    match ack {
                        GuestAck::Answered(outcome) => Some(outcome),
                        GuestAck::Unsupported if cancelled.is_none() && !expired => None,
                        GuestAck::Unsupported => Some(Outcome::Denied),
                    }
                },
            };
            self.ledger.withdraw(account.as_ref(), &input, text);
            if let Some(outcome) = outcome {
                return self.done(request_id, outcome).await;
            }
        }
        // The person must see exactly what reaches the agent: never a
        // shortened version, so input too long to show whole is refused.
        let Some(delivering) = asked.delivering() else {
            return self.done(request_id, Outcome::TooLong).await;
        };
        // Bound to where it can still go (an ACP session the person has
        // since left cannot take it): never asked or shown about at all.
        if !self.sink.current() {
            return self.done(request_id, Outcome::Failed).await;
        }
        let mut ask = match visibility::gate(decision, self.supervisor.reach()) {
            Gate::NotAllowed => return self.done(request_id, Outcome::NotAllowed).await,
            Gate::NoSurface => return self.done(request_id, Outcome::NoSupervisor).await,
            Gate::Ask => true,
            Gate::Show => false,
        };
        if !ask {
            if self.kicked.contains(guest.as_ref()) {
                return self.done(request_id, Outcome::Denied).await;
            }
            // Shown right before delivery, and only a surface's own word
            // that it showed it whole counts. Otherwise ask; with nothing
            // to ask either, nobody saw it, so it is refused.
            if !self.supervisor.show(&delivering).await {
                if !self.supervisor.reach().asks {
                    return self.done(request_id, Outcome::NoSupervisor).await;
                }
                ask = true;
            }
        }
        if ask {
            let Some(answer) = self.ended.answer(self.supervisor.ask(&asked)).await else {
                return self.done(request_id, Outcome::Denied).await;
            };
            if answer != Answer::Once {
                return finish(request_id, answer, &self.events).await;
            }
        }
        // The share may have ended, or the guest been kicked, while the
        // question waited: a yes then delivers nothing.
        if self.ended.is_over()
            || self.kicked.contains(guest.as_ref())
            || !self.still_allowed(account.as_ref(), guest.as_ref(), &input, ask)
        {
            return self.done(request_id, Outcome::Denied).await;
        }
        // Checked again now, the approval may have taken a while, and
        // recorded in the same step, as the words the agent will read, so
        // prompts sent at once cannot all pass the cap before one is
        // counted.
        let written = self.sink.written(&input, &asked.who);
        if let Err((usage, note)) =
            self.ledger
                .admit(account.as_ref(), &input, self.sink.form(), &written)
        {
            return self.refuse_for_cap(request_id, account, usage, note).await;
        }
        if let Err(error) = self.sink.deliver(&input, &asked.who).await {
            self.ledger.withdraw(account.as_ref(), &input, &written);
            // Every surface's record says so, not just the guest's answer.
            let why = printable(&format!("{error:#}"), 200);
            self.supervisor
                .note(format!("not delivered for {}: {why}", asked.who));
            return self.done(request_id, Outcome::Failed).await;
        }
        self.answer(request_id, Outcome::Done, self.sink.delivery())
            .await;
    }

    async fn done(&self, request_id: u64, outcome: Outcome) {
        self.answer(request_id, outcome, Delivery::Session).await;
    }

    async fn answer(&self, request_id: u64, outcome: Outcome, delivery: Delivery) {
        let _ = self
            .events
            .send(Event::Done {
                request_id,
                outcome,
                delivery,
            })
            .await;
    }
}
