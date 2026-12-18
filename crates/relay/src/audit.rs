//! A session's audit log: who joined, who was turned away, and every tool
//! call with its outcome and size, never its content.
//!
//! Entries go to the relay's log (target `duet_relay::audit`) and to the
//! host, which keeps them for its supervisor.

use std::{collections::HashSet, time::Instant};

use duet_protocol::{
    guest::Guest,
    wire::{AuditEntry, AuditEvent, CallOutcome, GuestTool, RelayMessage},
};
use tokio::sync::mpsc;
use tracing::info;

use crate::{client::Client, limits::IpKey};

/// Turned-away addresses remembered, so each is reported once.
const MAX_TURNED_AWAY: usize = 64;

/// Keep authenticated host metadata separate from the guest's claims.
pub(crate) struct AuditGuest<'a> {
    pub(crate) guest: &'a Guest,
    pub(crate) origin: Option<&'a str>,
}

#[derive(Default)]
pub(crate) struct Audit {
    session_id: String,
    started: Option<Instant>,
    seq: u64,
    turned_away: HashSet<IpKey>,
    /// Entries for the host, dropped when it falls behind: the sequence
    /// numbers show the gap.
    to_host: Option<mpsc::Sender<RelayMessage>>,
    /// Places on `to_host` entries leave free, when they share it with
    /// guests' requests.
    keep_free: usize,
}

impl Audit {
    pub(crate) fn new(session_id: String, to_host: mpsc::Sender<RelayMessage>) -> Self {
        Self {
            session_id,
            started: Some(Instant::now()),
            to_host: Some(to_host),
            ..Self::default()
        }
    }

    /// Leave the last `places` of the host's queue to the messages that
    /// share it, so entries never crowd them out.
    pub(crate) fn keeping_free(self, places: usize) -> Self {
        Self {
            keep_free: places,
            ..self
        }
    }

    pub(crate) fn joined(&mut self, guest: AuditGuest<'_>, client: Client) {
        self.record(Some(guest), client, AuditEvent::Joined);
    }

    /// A new guest was refused; each address is reported once, so a
    /// retrying client cannot flood the log.
    pub(crate) fn turned_away(&mut self, client: Client) {
        if self.turned_away.len() < MAX_TURNED_AWAY && self.turned_away.insert(client.key()) {
            self.record(None, client, AuditEvent::TurnedAway);
        }
    }

    pub(crate) fn call(
        &mut self,
        guest: AuditGuest<'_>,
        client: Client,
        tool: Option<GuestTool>,
        outcome: CallOutcome,
        sizes: (usize, usize),
        path: Option<String>,
    ) {
        let event = AuditEvent::Call {
            tool,
            outcome,
            request_bytes: sizes.0 as u64,
            response_bytes: sizes.1 as u64,
            path,
        };
        self.record(Some(guest), client, event);
    }

    /// The host offered a handoff: logged here; the host knows already,
    /// and the take is a tool call like any other.
    pub(crate) fn handoff_offered(&self, guest: Option<&str>, bytes: usize) {
        info!(
            target: "duet_relay::audit",
            session_id = %self.session_id,
            guest = guest.unwrap_or("-"),
            bytes,
            "handoff offered",
        );
    }

    fn record(&mut self, guest: Option<AuditGuest<'_>>, client: Client, event: AuditEvent) {
        self.seq += 1;
        let entry = AuditEntry {
            seq: self.seq,
            secs: self.started.map_or(0, |start| start.elapsed().as_secs()),
            node_origin: guest.as_ref().and_then(|g| g.origin).map(str::to_owned),
            guest: guest.map(|g| g.guest.clone()),
            from: client.describe(),
            event,
        };
        info!(
            target: "duet_relay::audit",
            session_id = %self.session_id,
            seq = entry.seq,
            guest = entry.guest.as_ref().map_or("-", |guest| guest.id.as_str()),
            from = %entry.from,
            event = ?entry.event,
        );
        if let Some(to_host) = &self.to_host
            && to_host.capacity() > self.keep_free
        {
            let _ = to_host.try_send(RelayMessage::Audit { entry });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn client(last: u8) -> Client {
        Client {
            ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)),
        }
    }

    fn guest(id: &str) -> Guest {
        Guest {
            id: id.into(),
            name: "Alex".into(),
            client: "claude-code".into(),
            role: duet_protocol::guest::Role::Guest,
        }
    }

    fn remote(guest: &Guest) -> AuditGuest<'_> {
        AuditGuest {
            guest,
            origin: None,
        }
    }

    fn drain(rx: &mut mpsc::Receiver<RelayMessage>) -> Vec<AuditEntry> {
        std::iter::from_fn(|| match rx.try_recv() {
            Ok(RelayMessage::Audit { entry }) => Some(entry),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn records_joins_refusals_and_calls() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut audit = Audit::new("s".into(), tx);
        audit.joined(remote(&guest("g1")), client(1));
        audit.turned_away(client(3));
        audit.turned_away(client(3));
        audit.call(
            remote(&guest("g1")),
            client(1),
            Some(GuestTool::SendPrompt),
            CallOutcome::Error,
            (90, 120),
            None,
        );
        let entries = drain(&mut rx);
        let events: Vec<_> = entries
            .iter()
            .map(|e| (e.guest.as_ref().map(|g| g.id.as_str()), &e.event))
            .collect();
        assert_eq!(
            events,
            [
                (Some("g1"), &AuditEvent::Joined),
                (None, &AuditEvent::TurnedAway),
                (
                    Some("g1"),
                    &AuditEvent::Call {
                        tool: Some(GuestTool::SendPrompt),
                        outcome: CallOutcome::Error,
                        request_bytes: 90,
                        response_bytes: 120,
                        path: None,
                    }
                ),
            ],
            "a turned-away address is reported once"
        );
        assert_eq!(entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(entries[1].from, "203.0.113.3");
    }

    #[test]
    fn a_slow_host_sees_a_gap() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut audit = Audit::new("s".into(), tx);
        audit.joined(remote(&guest("g1")), client(1));
        audit.joined(remote(&guest("g2")), client(2));
        let _ = rx.try_recv();
        audit.joined(remote(&guest("g3")), client(3));
        let seqs: Vec<_> = drain(&mut rx).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [3]);
    }

    #[test]
    fn every_guest_tool_is_audited_by_name() {
        let roles = [
            duet_protocol::guest::Role::Guest,
            duet_protocol::guest::Role::Reviewer,
        ];
        let tools: Vec<_> = roles.into_iter().map(crate::tools::list).collect();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tools| tools.as_array())
            .flatten()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(!names.is_empty());
        for name in names {
            assert!(
                serde_json::from_value::<GuestTool>(name.into()).is_ok(),
                "add `{name}` to GuestTool so the audit log names it"
            );
        }
    }
}
