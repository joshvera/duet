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
    fn contains_invite(&self, package: &Package) -> bool {
        let unsafe_text = |text: &str| self.mask_text(text.to_owned()) != text;
        unsafe_text(&package.from)
            || unsafe_text(&package.note)
            || unsafe_text(&package.conversation)
            || package.git.as_ref().is_some_and(|git| {
                // Inspect the wire fields directly. Rendering can encode
                // patch lines or normalize text before the check.
                unsafe_text(&git.committed)
                    || unsafe_text(&git.uncommitted)
                    || unsafe_text(&git.head)
                    || git.branch.as_deref().is_some_and(unsafe_text)
                    || git.pushed.as_deref().is_some_and(unsafe_text)
                    || git
                        .base
                        .as_ref()
                        .is_some_and(|base| unsafe_text(&base.name) || unsafe_text(&base.commit))
                    || git
                        .commits
                        .iter()
                        .any(|commit| unsafe_text(&commit.sha) || unsafe_text(&commit.subject))
                    || git.withheld.iter().any(|path| unsafe_text(path))
            })
    }

    pub(super) async fn on_handoff(&mut self, ask: Ask) -> anyhow::Result<()> {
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
                // Reject the whole package. Editing a patch would corrupt it.
                if self.contains_invite(&package) {
                    let _ = kept.send(false);
                    return Ok(());
                }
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
                // Every guest, those with a mode of their own too (#23),
                // even when the share's was read-only already: the same
                // mode takes guests' own modes back too.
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
