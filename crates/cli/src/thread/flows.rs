//! What the commands do, without the terminal: each takes the network, the
//! disk and the clock as they are, and asks nobody.

use std::time::Duration;

use anyhow::{Context, bail};
use duet_protocol::thread::{
    Fingerprint, Hash, MemberId, body::CreatedBody, limits::MAX_LIFE_SECS, state::Member,
    wire::Outcome,
};
use duet_relay::thread::Clock;
use secrecy::SecretString;

use super::{
    crypto::Invite,
    home::Home,
    link::Link,
    remote::{Remote, said},
    replica::{Replica, Report, new_thread},
    sync::Session,
};
use duet_protocol::thread::address::ServerName;

/// How long the owner's machine syncs before it asks about a removal. Longer
/// than a server that says nothing may take, so that one is named as such.
pub(crate) const BEFORE_REMOVAL: Duration = Duration::from_secs(30);

/// How often the same `created` is sent when its receipt does not come.
const TRIES: usize = 3;

/// Create a thread on `server` that ends after `life` seconds.
pub(crate) async fn create(
    home: &Home,
    server: &ServerName,
    token: &SecretString,
    body: &CreatedBody,
    life: u64,
    clock: &Clock,
) -> anyhow::Result<Replica> {
    home.room()?;
    let thread = new_thread()?;
    let now = clock.now();
    let end = now.saturating_add(life.min(MAX_LIFE_SECS));
    let mut replica = Replica::create(&home.dir(thread), server, body, end, now)?;
    let sent = send_created(&mut replica, server, token, clock).await;
    if let Err(error) = sent {
        // Nobody has anything to lose in it yet. If the server did store it,
        // it is a thread with one entry that nobody can open.
        drop(replica);
        home.delete(thread)?;
        return Err(error.context("the thread was not created"));
    }
    let remote = Remote::new(server.clone());
    let mut session = Session::open(&mut replica, &remote, clock).await?;
    session.settle().await?;
    session.close().await;
    Ok(replica)
}

/// Get the newest entries and send what waits. Returns how much of the
/// thread's quota is used, in percent.
///
/// A removal is queued only after this, if the server can be reached: whoever
/// is not in this copy by then counts as late, and is removed too.
pub(crate) async fn bring_up_to_date(
    replica: &mut Replica,
    remote: &Remote,
    clock: &Clock,
) -> anyhow::Result<u8> {
    let mut session = Session::open(replica, remote, clock).await?;
    session.settle().await?;
    let used = session.used;
    session.close().await;
    Ok(used)
}

/// The same, but for no longer than `limit`, whatever the server does. One
/// that keeps talking could otherwise put off for ever what comes next. What
/// arrived by then is kept.
pub(crate) async fn bring_up_to_date_within(
    limit: Duration,
    replica: &mut Replica,
    remote: &Remote,
    clock: &Clock,
) -> anyhow::Result<u8> {
    tokio::time::timeout(limit, bring_up_to_date(replica, remote, clock))
        .await
        .with_context(|| {
            format!(
                "the thread server did not finish within {} s",
                limit.as_secs()
            )
        })?
}

async fn send_created(
    replica: &mut Replica,
    server: &ServerName,
    token: &SecretString,
    clock: &Clock,
) -> anyhow::Result<()> {
    let remote = Remote::new(server.clone());
    let entry = replica
        .outgoing(clock.now())?
        .into_iter()
        .next()
        .context("there is nothing to send")?
        .entry;
    let mut tries = 1;
    let receipt = loop {
        match remote.create(token, entry.clone()).await {
            Ok(receipt) => break receipt,
            Err(error) if error.code().is_none() && tries < TRIES => tries += 1,
            Err(error) => return Err(error.into()),
        }
    };
    if let Outcome::Refused { problem } = &receipt.outcome {
        bail!(said(problem));
    }
    replica.receipts(&[receipt])
}

/// Join with `link`: judge the log, put this machine's keys on disk, hand in
/// its `member_key`, and take in the log and the thread key.
///
/// If it stops after the keys are on disk, [`Session::open`] carries on.
pub(crate) async fn join(home: &Home, link: &Link, clock: &Clock) -> anyhow::Result<Replica> {
    home.room()?;
    let remote = Remote::new(link.server.clone());
    let token = Invite::new(link.thread, link.secret.clone()).admission_token()?;
    let token: SecretString = hex::encode(token.expose()).into();
    let log = remote
        .join_log(link.thread, &token)
        .await
        .map_err(|error| match error.code() {
            Some(duet_protocol::thread::wire::ProblemCode::Unauthorized) => {
                anyhow::Error::new(error).context(
                    "this invite was already used, or it ran out: tell the thread's owner, since \
                     someone else may have it",
                )
            },
            _ => error.into(),
        })?;
    let mut replica = Replica::join(&home.dir(link.thread), link, &log, clock.now())?;
    let mut session = Session::open(&mut replica, &remote, clock).await?;
    session.settle().await?;
    session.close().await;
    Ok(replica)
}

impl Session<'_> {
    /// Wait until the log shows `entry`, or it was refused or withdrawn.
    async fn logged(&mut self, entry: Hash) -> anyhow::Result<()> {
        let mut refused = None;
        self.until(|session| {
            refused = session.replica.refusal(&entry)?;
            Ok(refused.is_some() || !session.replica.is_waiting(&entry)?)
        })
        .await?;
        match refused {
            Some(why) => bail!("the entry was refused or withdrawn: {}", clean(&why)),
            None => Ok(()),
        }
    }

    /// Take in the log, and finish what the owner's machine has to do before
    /// it may do anything else.
    pub(crate) async fn catch_up(&mut self) -> anyhow::Result<()> {
        self.until(|session| Ok(session.is_current()? && session.replica.held()?.is_none()))
            .await
    }

    pub(crate) async fn invite(
        &mut self,
        name: &str,
        now: u64,
    ) -> anyhow::Result<(MemberId, Link)> {
        self.catch_up().await?;
        let (member, link, entry) = self.replica.invite_member(name, now)?;
        self.logged(entry).await?;
        Ok((member, link))
    }

    pub(crate) async fn close_thread(&mut self, now: u64, confirmed: &[i64]) -> anyhow::Result<()> {
        // Catch up and finish any key change without publishing the notes
        // the person agreed to leave here.
        self.controls_only = true;
        // Catch-up itself can send (or displace) a previous close. Follow
        // that request instead of silently signing a replacement.
        let queued = self.replica.queued_close()?;
        self.catch_up().await?;
        if self.replica.state().is_closed() {
            return Ok(());
        }
        let entry = match queued {
            Some(entry) => entry,
            None => self.replica.close_confirmed(now, confirmed)?,
        };
        self.logged(entry).await?;
        self.replica.refresh()?;
        anyhow::ensure!(
            self.replica.state().is_closed(),
            "close did not reach the log"
        );
        Ok(())
    }

    pub(crate) async fn redact(&mut self, seq: u64, now: u64) -> anyhow::Result<()> {
        self.until(Self::is_current).await?;
        let entry = self.replica.redact(seq, now)?;
        self.logged(entry).await
    }

    /// Wait for the outcome of a script's records.
    pub(crate) async fn reports(&mut self, source: &str, numbers: &[u64]) -> anyhow::Result<()> {
        self.until(|session| {
            for n in numbers {
                if let Some(Report::Waiting(_)) = session.replica.report(source, *n)? {
                    return session.is_stuck();
                }
            }
            Ok(true)
        })
        .await
    }
}

/// Members who are in the thread now, with the fingerprint of each. This
/// machine's own is taken from the keys on its disk, whatever the log says.
pub(crate) fn members(replica: &Replica) -> anyhow::Result<Vec<(MemberId, Option<Fingerprint>)>> {
    let (thread, me) = (replica.thread(), replica.meta()?.me);
    let mut members = Vec::new();
    for (id, member) in replica.state().members() {
        let fingerprint = match member {
            Member::Keyed { .. } if *id == me => {
                let keys = replica.my_keys()?;
                let (signing, ecdh) = (keys.signing_point()?, keys.ecdh_point()?);
                Some(Fingerprint::of(thread, me, &signing, &ecdh))
            },
            Member::Keyed { signing, ecdh, .. } => {
                Some(Fingerprint::of(thread, *id, signing, ecdh))
            },
            Member::Invited { .. } => None,
            Member::Removed => continue,
        };
        members.push((*id, fingerprint));
    }
    Ok(members)
}

/// Words from elsewhere, for a person's terminal.
pub(crate) fn clean(text: &str) -> String {
    duet_protocol::injection::defuse(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
