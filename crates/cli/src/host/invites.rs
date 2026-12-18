//! Host-only invite controls. Keep credentials out of shared tool replies.
use super::{Answer, Conn, Event, Link, Supervisor, escaped, route::Ended};
use crate::{invite::OwnerFile, rights::tools::ask_grant};
use duet_protocol::{
    guest::Guest,
    identity::{InviteId, StableNodeId},
};
use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::{mpsc, oneshot};

type Reply = oneshot::Sender<Result<String, String>>;

pub(crate) enum Control {
    Ask(String, Option<StableNodeId>, Reply),
    Issue(String, Option<StableNodeId>, duet_protocol::Mode, Reply),
    Published(InviteId, bool, Reply),
    Revoke(String, Reply),
}

pub(crate) fn handle(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 64
        || name.chars().any(char::is_control)
        || name
            .strip_prefix('i')
            .is_some_and(|n| n.parse::<u8>().is_ok())
    {
        return Err(
            "Use 1 to 64 bytes without control characters. Invite ids like i1 are reserved.".into(),
        );
    }
    Ok(name.to_owned())
}

pub(crate) async fn control(
    events: &mpsc::Sender<Event>,
    issue: bool,
    name: &str,
    pin: Option<StableNodeId>,
) -> Result<String, String> {
    let (reply, rx) = oneshot::channel();
    let command = if issue {
        Control::Ask(handle(name)?, pin, reply)
    } else {
        Control::Revoke(name.trim().into(), reply)
    };
    events
        .send(Event::Invite(command))
        .await
        .map_err(|_| "Share ended.")?;
    rx.await.map_err(|_| "Share ended.")?
}

impl Link {
    /// Store the file now so the host can run while the person reads the dialog.
    pub(crate) fn first_file(
        &mut self,
        supervisor: &Supervisor,
        file: &mut Option<OwnerFile>,
    ) -> anyhow::Result<BoxFuture<'static, ()>> {
        let Conn::Local { hosted, .. } = &mut self.conn else {
            return Ok(Box::pin(std::future::ready(())));
        };
        let file = file
            .take()
            .ok_or_else(|| anyhow::anyhow!("Missing private invite file"))?;
        let label = hosted
            .label(InviteId(1))
            .ok_or_else(|| anyhow::anyhow!("Missing first invite"))?;
        let delivery = notify(supervisor, InviteId(1), &label, &file)?;
        hosted.files.insert(InviteId(1), file);
        Ok(delivery)
    }

    pub(super) fn invite_control(
        &mut self,
        command: Control,
        events: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) {
        let Conn::Local { hosted, .. } = &mut self.conn else {
            let reply = match command {
                Control::Ask(_, _, r)
                | Control::Issue(_, _, _, r)
                | Control::Published(_, _, r)
                | Control::Revoke(_, r) => r,
            };
            let _ = reply.send(Err("Invites require a Sheprd or tailnet share.".into()));
            return;
        };
        match command {
            Control::Ask(name, _, reply) | Control::Issue(name, _, _, reply)
                if !can_notify(supervisor, &escaped(&name)) =>
            {
                let _ = reply.send(Err(NO_DISPLAY.into()));
            },
            Control::Ask(name, pin, mut reply) => {
                if pin.is_some() && !hosted.tailnet() {
                    let _ = reply.send(Err("Node pins require tailnet.".into()));
                    return;
                }
                let holders = if hosted.tailnet() {
                    pin.as_ref().map_or_else(
                        || "First authenticated node binds this invite".into(),
                        |id| format!("Restricted to {id}"),
                    )
                } else {
                    "Anyone holding it can join".to_owned()
                };
                let Ok(permit) = hosted.approval.clone().try_acquire_owned() else {
                    let _ = reply.send(Err("Another invite is awaiting approval.".into()));
                    return;
                };
                let mode = self.rights.share_mode();
                let question = format!(
                    "issue reusable invite {} to this share (mode {}). {holders}",
                    escaped(&name),
                    mode
                );
                let request = ask_grant("duet invite", question, false);
                let answer = supervisor.clone().with_companion(None).ask(&request);
                let ended = Ended::of(&self.ended);
                let events = events.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let decision = tokio::select! {
                        () = reply.closed() => return,
                        decision = ended.answer(answer) => decision,
                    };
                    match decision {
                        Some(Answer::Once) => {
                            let _ = events
                                .send(Event::Invite(Control::Issue(name, pin, mode, reply)))
                                .await;
                        },
                        Some(Answer::Revoke) => {
                            let _ = events.send(Event::Stop).await;
                        },
                        _ => {
                            let _ =
                                reply.send(Err("Issuing an invite needs local approval.".into()));
                        },
                    }
                });
            },
            Control::Issue(name, pin, mode, reply) => {
                if reply.is_closed() {
                    return;
                }
                if self.rights.share_mode() != mode {
                    let _ =
                        reply.send(Err("Share mode changed. Ask again for the new mode.".into()));
                    return;
                }
                let issued = hosted.issue_pinned(name, pin).and_then(|(id, invite)| {
                    let secret = SecretString::from(invite.to_string());
                    let file = match OwnerFile::guest_block(secret.expose_secret()) {
                        Ok(file) => file,
                        Err(error) => {
                            hosted.revoke(&id.to_string())?;
                            return Err(error);
                        },
                    };
                    self.room.protect(secret.clone());
                    self.screen.add(secret);
                    hosted.files.insert(id, file);
                    Ok(id)
                });
                let id = match issued {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        return;
                    },
                };
                let published = hosted.publication(id);
                let events = events.clone();
                tokio::spawn(async move {
                    let ready = published.await;
                    let _ = events
                        .send(Event::Invite(Control::Published(id, ready, reply)))
                        .await;
                });
            },
            Control::Published(id, ready, reply) => {
                // A revoke can win while the listener is catching up.
                let Some(file) = hosted.files.get(&id) else {
                    let _ = reply.send(Err(format!("Invite {id} was revoked.")));
                    return;
                };
                let result = if ready && !reply.is_closed() {
                    hosted
                        .label(id)
                        .zip(hosted.by_identity(&id.to_string()))
                        .ok_or_else(|| format!("Missing invite {id}."))
                        .and_then(|(label, invite)| {
                            notify(supervisor, id, &label, file)
                                .map(|delivery| (delivery, invite))
                                .map_err(|error| error.to_string())
                        })
                } else {
                    Err(format!("Invite {id} publication unconfirmed or cancelled."))
                };
                match result {
                    Ok((delivery, invite)) => {
                        // Keep servicing the share while the person reads the dialog.
                        let ended = Ended::of(&self.ended);
                        tokio::spawn(async move {
                            let result = tokio::select! {
                                biased;
                                () = ended.over() => Err("Share ended.".into()),
                                () = invite.cancelled() => Err(format!("Invite {id} was revoked.")),
                                () = delivery => Ok(format!("Invite {id} issued. The person was told locally.")),
                            };
                            let _ = reply.send(result);
                        });
                    },
                    Err(reason) => {
                        let message = match self.revoke_invite(&id.to_string()) {
                            Ok(_) => format!("{reason} Revoked locally."),
                            Err(error) => format!("{reason} Revocation failed: {error}"),
                        };
                        let _ = reply.send(Err(message));
                    },
                }
            },
            Control::Revoke(query, reply) => {
                let id = match self.revoke_invite(&query) {
                    Ok(id) => id,
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        return;
                    },
                };
                if let Conn::Local { hosted, .. } = &self.conn {
                    if hosted.tailnet() {
                        let _ =
                            reply.send(Ok(format!("Revoked invite {id}. Tunnels closed locally.")));
                        return;
                    }
                    let published = hosted.publication(id);
                    tokio::spawn(async move {
                        let status = if published.await {
                            "relays acknowledged"
                        } else {
                            "relay acknowledgment unconfirmed"
                        };
                        let _ = reply.send(Ok(format!(
                            "Revoked invite {id}. Tunnels closed locally, {status}."
                        )));
                    });
                }
            },
        }
    }

    pub(super) fn revoke_invite(&mut self, query: &str) -> anyhow::Result<InviteId> {
        let Conn::Local { hosted, .. } = &mut self.conn else {
            anyhow::bail!("No local invites")
        };
        let id = hosted.revoke(query)?;
        hosted.files.remove(&id);
        if id == InviteId(1) {
            self.pairing = None;
            self.pair = None;
        }
        Ok(id)
    }

    pub(super) fn invite_label(&self, guest: &Guest) -> Option<String> {
        let Conn::Local { hosted, .. } = &self.conn else {
            return None;
        };
        let id = self.rights.invite(&guest.id)?.id;
        Some(format!("invite {} ({id})", hosted.label(id)?))
    }
}

pub(crate) const NO_DISPLAY: &str =
    "No local display for the invite. Open a duet approval pane and try again.";

pub(crate) fn heading(id: InviteId, label: &str) -> String {
    format!("Invite {id} for {label}. Open privately and send the link:")
}

pub(crate) fn can_notify(supervisor: &Supervisor, label: &str) -> bool {
    // Reserve two digits for any of the share's 16 invite ids.
    supervisor.can_notify_privately()
        || supervisor
            .invite_dialog(
                &heading(InviteId(16), label),
                &OwnerFile::guest_path_preview(),
            )
            .is_some()
}

fn notify(
    supervisor: &Supervisor,
    id: InviteId,
    label: &str,
    file: &OwnerFile,
) -> anyhow::Result<BoxFuture<'static, ()>> {
    if supervisor.private_note(&format!(
        "Invite {id}: open {} privately and send the link.",
        file.path().display()
    )) {
        return Ok(Box::pin(std::future::ready(())));
    }
    supervisor
        .invite_dialog(&heading(id, label), file.path())
        .ok_or_else(|| anyhow::anyhow!(NO_DISPLAY))
}
