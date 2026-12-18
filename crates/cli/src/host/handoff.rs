//! The link's side of a handoff (`crate::handoff`): the conversation it
//! hands over, the offer it sends, and what it does once a guest takes it.

use duet_protocol::{Mode, guest::Guest, handoff::Package, wire::HostMessage};
use tokio::sync::{mpsc, oneshot};

use super::{Event, Link};
use crate::{guests, handoff::Then, surface::Supervisor};

/// What a handoff asks of the link.
pub(crate) enum Ask {
    /// The conversation the share shows now.
    Snapshot(oneshot::Sender<String>),
    /// Confirm removal only after the relay acknowledges it.
    Withdraw(oneshot::Sender<()>),
    /// Offer the person-approved handoff, then do `then` once it is taken.
    /// `kept` hears whether the relay kept it; a relay that predates
    /// handoffs never says.
    Offer {
        guest: Option<String>,
        package: Box<Package>,
        then: Then,
        kept: oneshot::Sender<bool>,
    },
}

/// The link's handoff state.
#[derive(Default)]
pub(crate) struct State {
    /// The last conversation sent, for a handoff.
    pub(super) conversation: String,
    /// What to do once the offered handoff is taken.
    pub(super) after: Option<Then>,
    /// A stop on take must precede every queued event, even on a full queue.
    pub(super) stopping: bool,
    /// Waits for the relay to say it kept the handoff.
    offered: Option<oneshot::Sender<bool>>,
    /// A take queued before the offer reply belongs to the previous offer.
    previous: Option<Then>,
    withdrawal_id: u64,
    withdrawing: Option<oneshot::Sender<()>>,
}

impl Link {
    pub(super) async fn refuses_raise(&mut self, mode: Mode, supervisor: &Supervisor) -> bool {
        if (!self.handoff.stopping && self.handoff.after.is_none()) || mode.allowed_during_handoff()
        {
            return false;
        }
        self.note(crate::handoff::RAISE_REFUSED, supervisor).await;
        true
    }

    pub(super) async fn on_handoff(
        &mut self,
        ask: Ask,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        match ask {
            Ask::Snapshot(reply) => {
                let _ = reply.send(self.handoff.conversation.clone());
            },
            Ask::Withdraw(reply) => {
                self.handoff.withdrawal_id += 1;
                self.handoff.withdrawing = Some(reply);
                self.conn
                    .send(&HostMessage::HandoffWithdraw {
                        request_id: self.handoff.withdrawal_id,
                    })
                    .await?;
            },
            Ask::Offer {
                guest,
                package,
                then,
                kept,
            } => {
                // A guest can take the package as soon as the relay sees it.
                // HandoffTaken is best effort, even for a stop request.
                self.set_mode(Mode::ReadOnly, events_tx, supervisor).await?;
                // Replies to offers have no ids. Only one may be in flight.
                if self.handoff.offered.is_some() {
                    self.note(
                        "Still awaiting the previous handoff reply. Withdraw it first.",
                        supervisor,
                    )
                    .await;
                    return Ok(());
                }
                self.handoff.withdrawing = None;
                self.handoff.previous = self.handoff.after.replace(then);
                self.handoff.offered = Some(kept);
                self.conn
                    .send(&HostMessage::Handoff { guest, package })
                    .await?;
            },
        }
        Ok(())
    }

    /// The relay's answer to the offer. Recorded as events only: the
    /// package (the host's patches) never goes into a recording.
    pub(super) async fn handoff_offered(&mut self, kept: bool, supervisor: &Supervisor) {
        let Some(offered) = self.handoff.offered.take() else {
            return;
        };
        self.handoff.previous = None;
        if kept {
            self.note(
                "handoff offered; it waits for the guest to take it",
                supervisor,
            )
            .await;
        } else {
            self.handoff.after = None;
            self.note(
                "the relay refused the handoff as over its limits",
                supervisor,
            )
            .await;
        }
        let _ = offered.send(kept);
    }

    pub(super) async fn withdrawn(&mut self, request_id: u64, supervisor: &Supervisor) {
        if request_id != self.handoff.withdrawal_id {
            return;
        }
        let Some(reply) = self.handoff.withdrawing.take() else {
            return;
        };
        self.handoff.after = None;
        self.handoff.previous = None;
        self.handoff.offered = None;
        self.note("handoff withdrawn", supervisor).await;
        let _ = reply.send(());
    }

    /// `guest` took the handoff: do what the host chose.
    pub(super) async fn took(
        &mut self,
        guest: Guest,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        let took = format!("{} took the handoff", guests::who(Some(&guest)));
        self.note(took, supervisor).await;
        let after = if self.handoff.offered.is_some() {
            self.handoff.previous.take()
        } else {
            self.handoff.after.take()
        };
        match after {
            Some(Then::ReadOnly) => {
                self.set_mode(Mode::ReadOnly, events_tx, supervisor).await?;
            },
            Some(Then::Stop) => {
                self.handoff.stopping = true;
            },
            None => {},
        }
        Ok(())
    }
}
