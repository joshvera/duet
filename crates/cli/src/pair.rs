//! A label for out-of-band confirmation, never an authenticated identity.
use std::{ffi::OsString, time::Duration};

use anyhow::ensure;
use duet_protocol::{Action, Decision, Mode, code::CodeAccess, guest::Guest};

use crate::{
    Transport, guests,
    host::{Answer, Offer, Via, escaped},
    rights::tools::ask_grant,
    share::ShareArgs,
    surface::Supervisor,
};

const WARNING: &str = "Recording on. Saves what guests see and do, including private work.";
const NOTICE: &str = "Reusable invite: every holder gets auto.";

#[derive(Clone, Copy, clap::ValueEnum)]
enum PairVia {
    Sheprd,
    Tailnet,
}

#[derive(clap::Args)]
pub(crate) struct Args {
    name: String,
    #[arg(long, value_enum, default_value = "sheprd")]
    via: PairVia,
    /// Pin the pairing invite to this stable Tailscale node ID.
    #[arg(long)]
    tailnet_node: Option<duet_protocol::identity::StableNodeId>,
    #[arg(
        long = "sheprd-relay",
        env = "DUET_SHEPRD_RELAYS",
        value_delimiter = ','
    )]
    relays: Vec<String>,
    #[arg(last = true, required = true)]
    agent: Vec<OsString>,
}

impl Args {
    pub(crate) fn share(self) -> anyhow::Result<ShareArgs> {
        let mut pair = Pair::new(self.name)?;
        pair.via = self.via;
        ensure!(
            self.tailnet_node.is_none() || matches!(self.via, PairVia::Tailnet),
            "--tailnet-node requires --via tailnet"
        );
        Ok(ShareArgs {
            via: match self.via {
                PairVia::Tailnet => Via::Tailnet(self.tailnet_node),
                PairVia::Sheprd => Via::Sheprd(self.relays),
            },
            mode: Pair::MODE,
            ttl: Pair::TTL,
            offer: pair.offer(CodeAccess::Ask),
            cap: Default::default(),
            record: Pair::RECORD,
            pair: Some(pair),
            agent: self.agent,
        })
    }
}

/// The name is escaped for display only. Never match a guest on it.
pub(crate) struct Pair {
    name: String,
    via: PairVia,
}

impl Pair {
    pub(crate) const MODE: Mode = Mode::ReadOnly;
    pub(crate) const MINUTES: u64 = 120;
    pub(crate) const TTL: Duration = Duration::from_secs(Self::MINUTES * 60);
    pub(crate) const RECORD: bool = true;
    pub(crate) const VIA: Transport = Transport::Sheprd;

    pub(crate) fn new(name: String) -> anyhow::Result<Self> {
        Ok(Self {
            name: crate::host::invites::handle(&name).map_err(anyhow::Error::msg)?,
            via: PairVia::Sheprd,
        })
    }

    pub(crate) fn via(mut self, via: Transport) -> anyhow::Result<Self> {
        self.via = match via {
            Transport::Relay => anyhow::bail!("pair requires sheprd or tailnet"),
            Transport::Sheprd => PairVia::Sheprd,
            Transport::Tailnet => PairVia::Tailnet,
        };
        Ok(self)
    }

    pub(crate) fn offer(&self, code: CodeAccess) -> Offer {
        Offer {
            code,
            pair: Some(self.name.clone()),
            ..Offer::default()
        }
    }

    pub(crate) fn label(&self) -> String {
        escaped(&self.name)
    }

    pub(crate) fn warning(&self, label: &str) -> String {
        format!(
            "share {} with {} via {} for 2h. {WARNING} {NOTICE}",
            escaped(label),
            self.label(),
            match self.via {
                PairVia::Tailnet => "tailnet",
                PairVia::Sheprd => "Sheprd",
            }
        )
    }

    pub(crate) async fn consent(&self, label: &str, supervisor: &Supervisor) -> anyhow::Result<()> {
        let question = ask_grant("duet pair", self.warning(label), false);
        let answer = supervisor.clone().with_companion(None).ask(&question).await;
        ensure!(
            answer == Answer::Once,
            "not shared: pairing needs local approval to record"
        );
        Ok(())
    }

    /// The pairing invite's holder gets auto as it joins: the person
    /// agreed to that before the share started (see [`Self::warning`]).
    /// The grant waits in [`Pending`] so leaving, kicking or a handoff
    /// can still withdraw it before it is applied.
    pub(crate) fn admit(&self, guest: Guest, supervisor: &Supervisor) -> Option<Pending> {
        let action = Action::RequestMode { mode: Mode::Auto };
        if Self::MODE.decide_as(guest.role, &action) != Decision::AskSupervisor {
            return None;
        }
        supervisor.guest_note(format!(
            "duet pair: {} is on {}'s invite, so duet grants auto. Keys and critical input still \
             ask. Change their mode or end the share to take it back.",
            guests::who(Some(&guest)),
            self.label(),
        ));
        Some(Pending { guest })
    }
}

/// A pairing grant not applied yet. Owned by the link so leaving, kicking
/// or reducing rights withdraws it.
pub(crate) struct Pending {
    pub(crate) guest: Guest,
}

/// The guest whose pairing grant is due, once one is.
pub(crate) async fn due(pending: &mut Option<Pending>) -> Guest {
    match pending {
        Some(grant) => grant.guest.clone(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{host::tests::alex, surface::tests::live_channel};

    #[tokio::test(start_paused = true)]
    async fn pairing_grants_auto_on_join_without_a_question() -> anyhow::Result<()> {
        let (surface, mut questions, mut notes, _live) = live_channel();
        let supervisor = Supervisor::new(vec![surface]);
        let mut pending = Pair::new("Alice".into())?.admit(alex(), &supervisor);
        assert_eq!(due(&mut pending).await.id, alex().id);
        assert!(questions.try_recv().is_err(), "pairing asked a question");
        let note = notes.try_recv()?;
        assert!(
            note.text.contains("grants auto") && note.text.contains("take it back"),
            "{}",
            note.text
        );
        Ok(())
    }

    #[test]
    fn the_consent_warning_says_the_invite_gets_auto() -> anyhow::Result<()> {
        let warning = Pair::new("Alice".into())?.warning("codex");
        assert!(!warning.contains("read-only"), "{warning}");
        assert!(warning.contains("gets auto"), "{warning}");
        Ok(())
    }
}
