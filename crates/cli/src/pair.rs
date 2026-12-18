//! A label for out-of-band confirmation, never an authenticated identity.
use std::{ffi::OsString, time::Duration};

use anyhow::ensure;
use duet_protocol::{Action, Decision, Mode, code::CodeAccess, guest::Guest};
use futures_util::future::BoxFuture;

use crate::{
    Transport, guests,
    host::{Answer, Offer, Via, escaped},
    rights::tools::ask_grant,
    share::ShareArgs,
    surface::Supervisor,
};

const WARNING: &str = "Recording on. Saves what guests see and do, including private work.";
const NOTICE: &str = "Reusable invite: auto covers every holder.";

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
            "share {} read-only with {} via {} for 2h. {WARNING} {NOTICE}",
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

    pub(crate) fn ask(self, guest: Guest, supervisor: &Supervisor) -> Option<Pending> {
        let action = Action::RequestMode { mode: Mode::Auto };
        if Self::MODE.decide_as(guest.role, &action) != Decision::AskSupervisor {
            return None;
        }
        let change = format!(
            "give {} and all holders of this invite auto until share end, reconnects included. Confirm with {} out of band. Keys and critical input still ask. Recording on.",
            guests::who(Some(&guest)),
            self.label(),
        );
        let answer = supervisor.ask_standing_local(ask_grant("duet pair", change, false));
        Some(Pending {
            pair: self,
            guest,
            answer,
            invite: None,
        })
    }
}

/// Owned by the link so leaving, kicking or reducing rights withdraws
/// the question, including a yes that hasn't been applied yet.
pub(crate) struct Pending {
    pub(crate) pair: Pair,
    pub(crate) guest: Guest,
    pub(crate) invite: Option<duet_relay::local::LocalInvite>,
    answer: BoxFuture<'static, Answer>,
}

pub(crate) async fn answered(pending: &mut Option<Pending>) -> (Guest, Answer) {
    let Some(question) = pending else {
        return std::future::pending().await;
    };
    let answer = question.answer.as_mut().await;
    (question.guest.clone(), answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{host::tests::alex, surface::tests::live_channel};

    #[tokio::test(start_paused = true)]
    async fn pairing_still_accepts_a_yes_after_two_minutes() -> anyhow::Result<()> {
        let (surface, mut questions, _notes, _live) = live_channel();
        let supervisor = Supervisor::new(vec![surface]);
        let mut pending = Pair::new("Alice".into())?.ask(alex(), &supervisor);
        let question = questions.try_recv()?;
        assert!(
            tokio::time::timeout(Duration::from_secs(180), answered(&mut pending))
                .await
                .is_err()
        );
        assert!(question.reply.send(Answer::Once).is_ok());
        assert_eq!(answered(&mut pending).await.1, Answer::Once);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pairing_retries_unavailable_but_stops_on_deny() -> anyhow::Result<()> {
        let (surface, mut questions, _notes, _live) = live_channel();
        let (page, mut remote, _notes2, _open) = live_channel();
        let supervisor = Supervisor::new(vec![surface]).with_companion(Some(page));
        let mut pending = Pair::new("Alice".into())?.ask(alex(), &supervisor);
        assert!(
            questions
                .try_recv()?
                .reply
                .send(Answer::Unavailable)
                .is_ok()
        );
        let answer = tokio::spawn(async move { answered(&mut pending).await.1 });
        let retry = tokio::time::timeout(Duration::from_secs(10), questions.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("no retry"))?;
        assert!(retry.reply.send(Answer::Deny).is_ok());
        assert_eq!(answer.await?, Answer::Deny);
        tokio::time::advance(Duration::from_secs(180)).await;
        assert!(questions.try_recv().is_err());
        assert!(remote.try_recv().is_err());
        Ok(())
    }
}
