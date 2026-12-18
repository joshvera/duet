//! Host-only invite controls. Keep credentials out of shared tool replies.
use super::{Answer, Conn, Event, Link, Supervisor, escaped, route::Ended};
use crate::{invite::OwnerFile, rights::tools::ask_grant};
use duet_protocol::{guest::Guest, identity::InviteId};
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::{mpsc, oneshot};

type Reply = oneshot::Sender<Result<String, String>>;

pub(crate) enum Control {
    Ask(String, Reply),
    Issue(String, duet_protocol::Mode, Reply),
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
) -> Result<String, String> {
    let (reply, rx) = oneshot::channel();
    let command = if issue {
        Control::Ask(handle(name)?, reply)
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
    pub(crate) fn first_file(
        &mut self,
        supervisor: &Supervisor,
        file: Option<OwnerFile>,
    ) -> anyhow::Result<Option<OwnerFile>> {
        let Conn::Local { hosted, .. } = &mut self.conn else {
            return Ok(file);
        };
        let file = file.ok_or_else(|| anyhow::anyhow!("Missing private invite file"))?;
        notify(supervisor, InviteId(1), &file)?;
        hosted.files.insert(InviteId(1), file);
        Ok(None)
    }

    pub(super) fn invite_control(
        &mut self,
        command: Control,
        events: &mpsc::Sender<Event>,
        supervisor: &Supervisor,
    ) {
        let Conn::Local { hosted, .. } = &mut self.conn else {
            let reply = match command {
                Control::Ask(_, r) | Control::Issue(_, _, r) | Control::Revoke(_, r) => r,
            };
            let _ = reply.send(Err("Invites require a Sheprd share.".into()));
            return;
        };
        match command {
            Control::Ask(name, mut reply) => {
                let Ok(permit) = hosted.approval.clone().try_acquire_owned() else {
                    let _ = reply.send(Err("Another invite is awaiting approval.".into()));
                    return;
                };
                let mode = self.rights.share_mode();
                let question = format!(
                    "issue reusable invite {} to this share (mode {}). Anyone holding it can join",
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
                                .send(Event::Invite(Control::Issue(name, mode, reply)))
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
            Control::Issue(name, mode, reply) => {
                if reply.is_closed() {
                    return;
                }
                if self.rights.share_mode() != mode {
                    let _ =
                        reply.send(Err("Share mode changed. Ask again for the new mode.".into()));
                    return;
                }
                let issued = hosted.issue(name).and_then(|(id, invite)| {
                    let secret = SecretString::from(invite.to_string());
                    let file = match OwnerFile::guest_block(secret.expose_secret()) {
                        Ok(file) => file,
                        Err(error) => {
                            hosted.revoke(&id.to_string())?;
                            return Err(error);
                        },
                    };
                    let text = match notify(supervisor, id, &file) {
                        Ok(text) => text,
                        Err(error) => {
                            hosted.revoke(&id.to_string())?;
                            return Err(error);
                        },
                    };
                    self.room.protect(secret.clone());
                    self.screen.add(secret);
                    hosted.files.insert(id, file);
                    Ok((id, text))
                });
                let (id, text) = match issued {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        return;
                    },
                };
                let published = hosted.publication(id);
                tokio::spawn(async move {
                    let result = if published.await {
                        Ok(text)
                    } else {
                        Err(format!(
                            "Invite {id} publication unconfirmed. Revoke it if no longer needed."
                        ))
                    };
                    let _ = reply.send(result);
                });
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
                    let published = hosted.publication(id);
                    tokio::spawn(async move {
                        let _ = published.await;
                        let _ =
                            reply.send(Ok(format!("Revoked invite {id} and closed its tunnels.")));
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

fn notify(supervisor: &Supervisor, id: InviteId, file: &OwnerFile) -> anyhow::Result<String> {
    anyhow::ensure!(
        supervisor.private_note(&format!(
            "Invite {id}: open {} privately and send the link.",
            file.path().display()
        )),
        "No local display for the invite. Open a duet approval pane and try again."
    );
    Ok(format!("Invite {id} issued. The person was told locally."))
}
