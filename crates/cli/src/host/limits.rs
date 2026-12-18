//! The host link's side of guest rights (`crate::rights`): refusing on
//! the host's own limits and rules, and giving guests modes of their own.

use std::time::Duration;

use duet_protocol::{
    Mode,
    code::CodeResult,
    guest::Guest,
    wire::{Delivery, HostMessage, Outcome, Refusal},
};
use duet_relay::local::LocalInvite;
use tokio::sync::{mpsc, oneshot};

pub(crate) struct Grant {
    pub(crate) guest: String,
    pub(crate) invite: Option<LocalInvite>,
    pub(crate) who: String,
    pub(crate) mode: Option<Mode>,
    pub(crate) lasting: Option<Duration>,
}

impl Grant {
    pub(super) fn requested(guest: Guest, invite: Option<LocalInvite>, mode: Mode) -> Self {
        Self {
            who: guests::who(Some(&guest)),
            guest: guest.id,
            invite,
            mode: Some(mode),
            lasting: (mode == Mode::Bypass).then_some(super::BYPASS_LEASE),
        }
    }

    pub(crate) async fn send(self, events: &mpsc::Sender<Event>) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        events
            .send(Event::GuestMode(self, Some(reply)))
            .await
            .map_err(|_| "Share ended.")?;
        result.await.map_err(|_| "Share ended.")?
    }
}

use super::{Event, Link};
use crate::{code, guests, recording::events, rights, surface::Supervisor};

impl Link {
    pub(super) async fn code_read(
        &mut self,
        request_id: u64,
        call: duet_protocol::code::CodeCall,
        guest: Guest,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        // A read can ask the person, and runs git: it counts
        // against the guest's requests a minute like input does.
        if let Err(over) = self.rights.request(Some(&guest), crate::clock::now()) {
            return self
                .code_over_rate(request_id, &guest, over, supervisor)
                .await;
        }
        let ended = super::Ended::of(&self.ended).for_guest(&self.rights, Some(&guest));
        if ended.is_over() {
            return self
                .conn
                .send(&HostMessage::CodeResult {
                    request_id,
                    result: CodeResult::Error {
                        message: "Guest identity unavailable.".into(),
                    },
                })
                .await;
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

        tokio::spawn(async move {
            let _admitted = admitted;
            let summary = call.clone();
            // A read still waiting on the person when the share
            // ends is withdrawn: nobody is left to answer.
            let served = tokio::select! {
                biased;
                () = ended.over() => {
                    let result = CodeResult::Error { message: "Code read cancelled.".into() };
                    let _ = events_tx.send(Event::CodeResult { request_id, result }).await;
                    return;
                },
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
        Ok(())
    }

    /// Refuse on one of the host's own limits or rules, saying which, and
    /// record the outcome as every other answer is (`record_outcome`).
    pub(super) async fn refuse(
        &mut self,
        request_id: u64,
        refusal: Refusal,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        self.record_outcome(request_id, Outcome::NotAllowed, supervisor)
            .await;
        self.conn
            .send(&HostMessage::Done {
                request_id,
                outcome: Outcome::NotAllowed,
                delivery: Delivery::Session,
                refusal: Some(refusal),
            })
            .await
    }

    /// Input a rule or budget refused: the person is told, the guest hears
    /// which.
    pub(super) async fn refused(
        &mut self,
        request_id: u64,
        guest: Option<&Guest>,
        refusal: Refusal,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        let text = format!(
            "refused {}'s input: {}",
            guests::who(guest),
            rights::describe_refusal(&refusal)
        );
        self.guest_note(text, supervisor).await;
        self.refuse(request_id, refusal, supervisor).await
    }

    /// A guest went over its requests a minute: refused, and the person
    /// told once a minute rather than for every request of a flood.
    pub(super) async fn over_rate(
        &mut self,
        request_id: u64,
        guest: Option<&Guest>,
        over: rights::Over,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        if over.tell_host {
            let text = format!(
                "refusing {}'s requests for now: over {}",
                guests::who(guest),
                rights::describe_refusal(&over.refusal)
            );
            self.guest_note(text, supervisor).await;
        }
        self.refuse(request_id, over.refusal, supervisor).await
    }

    /// A guest went over its requests a minute with a code read: refused
    /// with the budget's reason, and the person told once a minute.
    pub(super) async fn code_over_rate(
        &mut self,
        request_id: u64,
        guest: &Guest,
        over: rights::Over,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        let reason = rights::describe_refusal(&over.refusal);
        if over.tell_host {
            let text = format!(
                "refusing {}'s code reads for now: over {reason}",
                guests::who(Some(guest))
            );
            self.guest_note(text, supervisor).await;
        }
        let result = CodeResult::Error {
            message: format!("Refused by the host's limits: over {reason}; try again later."),
        };
        self.conn
            .send(&HostMessage::CodeResult { request_id, result })
            .await
    }

    /// A reviewer went over its requests a minute: its note is dropped
    /// (a note has no answer to refuse), and the person told once a minute.
    pub(super) async fn review_over_rate(
        &mut self,
        guest: Option<&Guest>,
        over: &rights::Over,
        supervisor: &Supervisor,
    ) {
        if over.tell_host {
            let text = format!(
                "dropping {}'s review notes for now: over {}",
                guests::who(guest),
                rights::describe_refusal(&over.refusal)
            );
            self.guest_note(text, supervisor).await;
        }
    }

    /// Give a guest a mode of its own, or take it back, and tell the relay
    /// so it refuses early by the same mode. A time-boxed mode ends by
    /// itself, back to the share's mode.
    pub(super) async fn apply_grant(
        &mut self,
        grant: Grant,
        reply: Option<oneshot::Sender<Result<(), String>>>,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<bool> {
        let first_invite = grant
            .invite
            .as_ref()
            .is_some_and(|i| i.id == duet_protocol::identity::InviteId(1));
        let result = self.guest_mode(grant, events_tx, supervisor).await?;
        if let Err(reason) = &result {
            supervisor.guest_note(reason);
        }
        let applied = result.is_ok();
        if applied && first_invite {
            // A replacement may be waiting for its join notification.
            self.pair = None;
        }
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
        Ok(applied)
    }

    async fn guest_mode(
        &mut self,
        grant: Grant,
        events_tx: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) -> anyhow::Result<Result<(), String>> {
        let Grant {
            guest,
            invite,
            who,
            mode,
            lasting,
        } = grant;
        let identity = match invite {
            Some(invite) if invite.live() => {
                if invite.id == duet_protocol::identity::InviteId(1) {
                    self.pairing = None;
                }
                invite.id.to_string()
            },
            None if !matches!(self.conn, super::Conn::Local { .. }) => guest.clone(),
            _ => {
                return Ok(Err(format!(
                    "Mode unchanged for {who}: invite unavailable."
                )));
            },
        };
        let Some(mode) = mode else {
            self.rights.clear(&identity);
            self.conn
                .send(&HostMessage::GuestMode { guest, mode: None })
                .await?;
            let share = self.rights.share_mode();
            self.note(
                format!("{who} is back to the share's mode, {share}"),
                supervisor,
            )
            .await;
            return Ok(Ok(()));
        };
        let now = crate::clock::now();
        let Some(lease) = self
            .rights
            .grant_identity(identity.clone(), mode, lasting, now)
        else {
            return Ok(Err(format!(
                "Mode unchanged for {who}: above invite ceiling."
            )));
        };
        self.conn
            .send(&HostMessage::GuestMode {
                guest: guest.clone(),
                mode: Some(mode),
            })
            .await?;
        let until = match lasting {
            Some(lasting) => format!(" for {} min", lasting.as_secs().div_ceil(60)),
            None => String::new(),
        };
        self.note(
            format!("{who} now has mode {mode} of its own{until}"),
            supervisor,
        )
        .await;
        if let Some(lasting) = lasting {
            let events_tx = events_tx.clone();
            tokio::spawn(async move {
                // Sleep counted: a guest's own mode gains no time either.
                crate::clock::sleep_until(now + lasting).await;
                let _ = events_tx
                    .send(Event::GuestLeaseEnd {
                        guest: identity,
                        who,
                        lease,
                    })
                    .await;
            });
        }
        Ok(Ok(()))
    }

    /// A guest's own mode ran out: back to the share's, unless it was
    /// replaced since.
    pub(super) async fn guest_lease_end(
        &mut self,
        guest: String,
        who: &str,
        lease: u64,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        if self.rights.expire(&guest, lease) {
            // The lease key survives reconnect. An unrelated invite's
            // timer must not withdraw the initial pairing grant.
            if guest == duet_protocol::identity::InviteId(1).to_string() {
                self.pairing = None;
            }
            self.conn
                .send(&HostMessage::GuestMode { guest, mode: None })
                .await?;
            let share = self.rights.share_mode();
            let text = format!("{who}'s own mode ran out: it is back to the share's, {share}");
            self.note(text, supervisor).await;
        }
        Ok(())
    }

    /// The share's bypass `lease` ran out: back to the mode before it,
    /// unless it was chosen again or left since. Guests' own modes stay
    /// (`Rights::lease_end`).
    pub(super) async fn lease_end(
        &mut self,
        lease: u64,
        supervisor: &Supervisor,
    ) -> anyhow::Result<()> {
        let Some((mode, others_keep_theirs)) = self.rights.lease_end(lease) else {
            return Ok(());
        };
        self.pairing = None;
        self.conn.send(&HostMessage::SetMode { mode }).await?;
        let mut note = format!("bypass ended: guests are now in mode {mode}");
        if others_keep_theirs {
            note.push_str(", but for guests with a mode of their own");
        }
        self.note(note, supervisor).await;
        Ok(())
    }
}
