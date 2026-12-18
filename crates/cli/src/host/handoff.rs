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
    /// Waits for the relay to say it kept the handoff.
    pub(super) offered: Option<oneshot::Sender<bool>>,
}

impl Link {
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
            Ask::Offer {
                guest,
                package,
                then,
                kept,
            } => {
                // A guest can take the package as soon as the relay sees it.
                // HandoffTaken is best effort, even for a stop request.
                self.set_mode(Mode::ReadOnly, events_tx, supervisor).await?;
                self.handoff.after = Some(then);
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
        if let Some(offered) = self.handoff.offered.take() {
            let _ = offered.send(kept);
        }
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
        match self.handoff.after.take() {
            Some(Then::ReadOnly) => {
                // Take back any new grants made since the offer.
                self.set_mode(Mode::ReadOnly, events_tx, supervisor).await?;
            },
            Some(Then::Stop) => {
                let _ = events_tx.try_send(Event::Stop);
            },
            None => {},
        }
        Ok(())
    }
}
