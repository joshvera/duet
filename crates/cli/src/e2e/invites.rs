//! The listener snapshot holds public keys only. A revoked record keeps
//! its slot and handle until the share ends.
use anyhow::{Context, ensure};
use duet_protocol::{
    Mode,
    identity::{Admission, Ceiling, InviteId},
};
use duet_relay::local::{LocalInvite, LocalSession};
use p256::elliptic_curve::subtle::ConstantTimeEq;
use sheprd_relay::{Endpoint, RouteId, client, wire::Key};
use tokio::sync::watch;

use super::{
    keys::{dial_key, guest_keys},
    link::{Invite, Secret},
};
use crate::rights::Rights;

const MAX_INVITES: usize = 16;
const TUNNELS_PER_INVITE: usize = 4;

#[derive(Clone)]
pub(super) struct Record {
    pub(super) invite: LocalInvite,
    pub(super) slots: std::sync::Arc<tokio::sync::Semaphore>,
    handle: String,
    pub(super) display: String,
    limit: Ceiling,
    pub(super) dial: Key,
    tunnel: [u8; 32],
}

impl Record {
    pub(super) fn accepts_dial(&self, key: &Key) -> bool {
        self.invite.live() && bool::from(self.dial.ct_eq(key))
    }

    pub(super) fn accepts(&self, key: &Key, remote: &[u8; 32]) -> bool {
        let state = if self.invite.live() {
            Admission::Live(self.limit)
        } else {
            Admission::Revoked
        };
        state
            .admits(
                self.dial.ct_eq(key).into(),
                self.tunnel.ct_eq(remote).into(),
            )
            .is_some()
    }
}

pub(super) struct Registry {
    pub(super) records: watch::Sender<Vec<Record>>,
    pub(super) rights: Rights,
    session: LocalSession,
    relays: Vec<Endpoint>,
    route: RouteId,
    fingerprint: [u8; 32],
}

impl Registry {
    pub(super) fn new(
        session: LocalSession,
        mode: Mode,
        relays: Vec<Endpoint>,
        route: RouteId,
        fingerprint: [u8; 32],
    ) -> Self {
        Self {
            records: watch::Sender::new(Vec::new()),
            rights: Rights::local(mode, session.clone()),
            session,
            relays,
            route,
            fingerprint,
        }
    }

    /// Only the host event loop mutates the registry after startup.
    pub(super) fn issue(
        &self,
        handle: String,
        limit: Ceiling,
    ) -> anyhow::Result<(InviteId, Invite)> {
        let count = self.records.borrow().len();
        ensure!(count < MAX_INVITES, "This share has issued its 16 invites.");
        ensure!(
            !self.records.borrow().iter().any(|r| r.handle == handle),
            "Invite handle already used."
        );
        let id = InviteId(u8::try_from(count + 1)?);
        let secret = Secret::random()?;
        let record = Record {
            invite: self.rights.register(id, limit),
            slots: std::sync::Arc::new(tokio::sync::Semaphore::new(TUNNELS_PER_INVITE)),
            display: crate::host::escaped(&handle),
            handle,
            limit,
            dial: client::public(&dial_key(&secret.bytes()?)),
            tunnel: guest_keys(&secret.bytes()?).identity().x25519(),
        };
        self.records.send_modify(|records| records.push(record));
        Ok((
            id,
            Invite {
                relays: self.relays.clone(),
                route: self.route,
                fingerprint: self.fingerprint,
                secret,
            },
        ))
    }

    pub(super) fn revoke(&self, query: &str) -> anyhow::Result<InviteId> {
        let record = self
            .records
            .borrow()
            .iter()
            .find(|r| r.handle == query || r.invite.id.to_string() == query)
            .cloned()
            .context("Unknown invite.")?;
        self.session.revoke(&record.invite);
        self.records.send_modify(|_| {});
        Ok(record.invite.id)
    }
}

pub(super) fn dial_keys(records: &mut watch::Receiver<Vec<Record>>) -> Vec<Key> {
    records
        .borrow_and_update()
        .iter()
        .filter(|r| r.invite.live())
        .map(|r| r.dial)
        .collect()
}
