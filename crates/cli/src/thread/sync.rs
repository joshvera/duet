//! Following a thread: one connection that takes in the log, does what this
//! machine has to do, and sends what waits here.

use std::time::Duration;

use anyhow::{Context, bail};
use duet_protocol::thread::{
    ThreadId,
    turn::{Claim, ClaimAnswer, ClaimId, Turn},
    wire::{Blob, ClientMessage, InviteRecord, Outcome, ProblemCode, Receipt, ServerMessage},
};
use duet_relay::thread::Clock;
use secrecy::SecretString;
use tokio::time::{Instant, timeout_at};

use super::{
    remote::{Remote, RemoteError, Socket, said},
    replica::Replica,
};

/// How often a quiet connection looks at the clock, and for what other
/// processes put on disk.
const LOOK: Duration = Duration::from_millis(500);

/// How long a server may leave a receipt or the log open before this machine
/// says that it does not get on.
const PATIENCE: Duration = Duration::from_secs(20);

/// Removals and key changes sealed on one connection. An honest server
/// refuses one only when someone joined, which each open invite can do once.
const MAX_CHANGES: usize = 40;

/// How many refused batches of content one connection tries. The texts
/// are kept, and the next connection tries again.
const MAX_REFUSALS: usize = 3;

/// A connected thread.
pub(crate) struct Session<'a> {
    pub(crate) replica: &'a mut Replica,
    clock: Clock,
    socket: Socket,
    /// Where the server said its log is. The rest comes by itself.
    target: u64,
    /// The invite's copy of the thread key, until the log is here.
    record: Option<InviteRecord>,
    /// Sent, and without a receipt yet.
    in_flight: usize,
    /// When the server takes more, after it said "too fast".
    resume_at: Option<Instant>,
    /// How much of the thread's quota is used, in percent.
    pub(crate) used: u8,
    /// Refused batches, including those that ran out of space.
    refusals: usize,
    pub(super) controls_only: bool,
    /// Removals and key changes sealed on this connection.
    changes: usize,
    pub(crate) turn: Turn,
}

/// What came of one step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The log, the turn or the outbox may have changed.
    Changed,
    /// Nothing happened for a moment.
    Quiet,
    Claimed(ClaimId, ClaimAnswer),
    /// Whether that turn is still held.
    Renewed(u64, bool),
    /// Whether this ended that turn.
    Stopped(u64, bool),
    Deleted,
}

/// An admission token as it goes over the wire.
fn token(replica: &Replica) -> anyhow::Result<Option<SecretString>> {
    let Some(invite) = replica.invite()? else {
        return Ok(None);
    };
    Ok(Some(hex::encode(invite.admission_token()?.expose()).into()))
}

/// Why the thread cannot be used now, by this machine's clock.
fn check(replica: &Replica, clock: &Clock) -> anyhow::Result<()> {
    match replica.meta()?.blocked(clock.now()) {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}

/// Send the `member_key` that this machine made for its invite, if it is not
/// in the log yet. The same bytes are sent however often it takes.
async fn finish_joining(
    replica: &mut Replica,
    remote: &Remote,
    clock: &Clock,
) -> anyhow::Result<()> {
    let thread: ThreadId = replica.thread();
    if replica.state().seq() > 0 {
        return Ok(());
    }
    let Some(admission) = token(replica)? else {
        return Ok(());
    };
    let Some(entry) = replica.outgoing(clock.now())?.into_iter().next() else {
        // It has its receipt already.
        return Ok(());
    };
    match remote.join(thread, &admission, entry.entry).await {
        Ok(receipt) => {
            let refused = match &receipt.outcome {
                Outcome::Refused { problem } => Some(said(problem)),
                Outcome::Stored { .. } | Outcome::Duplicate { .. } => None,
            };
            replica.receipts(&[receipt])?;
            if let Some(why) = refused {
                bail!(
                    "could not join: {why}. This machine keeps the keys it made, and \
                     `duet thread status {thread}` tries again"
                );
            }
            Ok(())
        },
        // The token is used up: by this machine, before a crash or a lost
        // receipt, or by someone else. The new signing key tells which.
        Err(error) if error.code() == Some(ProblemCode::Unauthorized) => {
            let meta = replica.meta()?;
            match remote
                .access(thread, meta.me, &replica.my_keys()?.signing)
                .await
            {
                Ok(_) => Ok(()),
                Err(error) if error.code() == Some(ProblemCode::Unauthorized) => bail!(
                    "this invite was already used, or it ran out: tell the thread's owner, since \
                     someone else may have it"
                ),
                Err(error) => Err(error.into()),
            }
        },
        Err(error) => Err(error.into()),
    }
}

impl<'a> Session<'a> {
    /// Connect, and compare this copy with the server's.
    pub(crate) async fn open(
        replica: &'a mut Replica,
        remote: &Remote,
        clock: &Clock,
    ) -> anyhow::Result<Self> {
        replica.refresh()?;
        check(replica, clock)?;
        finish_joining(replica, remote, clock).await?;
        let (thread, meta) = (replica.thread(), replica.meta()?);
        let access = remote
            .access(thread, meta.me, &replica.my_keys()?.signing)
            .await
            .map_err(|error| match error.code() {
                Some(ProblemCode::Unauthorized) => anyhow::Error::new(error)
                    .context("the server no longer knows this machine: the owner removed it"),
                _ => error.into(),
            })?;
        let (seq, log) = (replica.state().seq(), replica.state().head());
        let mut socket = remote.connect(thread, &access, seq, log).await?;
        let welcome = tokio::time::timeout(PATIENCE, socket.receive())
            .await
            .context("the thread server does not answer")??;
        let ServerMessage::Welcome {
            seq: target,
            log,
            record,
            used,
        } = welcome
        else {
            return Err(unexpected(welcome));
        };
        if let Some(halt) = replica.compare(target, log, seq)? {
            bail!(halt.to_string());
        }
        let record = record
            .map(|record| {
                InviteRecord::parse(&record.0).context("the invite record does not parse")
            })
            .transpose()?;
        Ok(Self {
            replica,
            clock: clock.clone(),
            socket,
            target,
            record,
            in_flight: 0,
            resume_at: None,
            used,
            refusals: 0,
            controls_only: false,
            changes: 0,
            turn: Turn::default(),
        })
    }

    /// Whether this copy has everything the server said it had, and every
    /// entry the server gave a receipt for.
    pub(crate) fn is_current(&mut self) -> anyhow::Result<bool> {
        Ok(self.replica.state().seq() >= self.target && !self.replica.is_behind()?)
    }

    /// Do what is due, then wait a moment for the server.
    pub(crate) async fn step(&mut self) -> anyhow::Result<Step> {
        self.replica.refresh()?;
        check(self.replica, &self.clock)?;
        self.do_what_is_due().await?;
        let clock = self.clock.clone();
        // What waits was written after everything that the server has. Until
        // that is here, it would be sealed under a key that someone who was
        // removed since still holds.
        if !self.controls_only && self.refusals < MAX_REFUSALS && self.is_current()? {
            self.replica.seal(&|| clock.now())?;
        }
        self.send_waiting().await?;
        let until = Instant::now() + LOOK;
        match timeout_at(until, self.socket.receive()).await {
            Ok(message) => {
                // Not even taken in after the end.
                check(self.replica, &self.clock)?;
                let step = self.handle(message?)?;
                // Before anyone looks whether this copy is up to date: the
                // message may have brought the invite's key within reach, or
                // a join that calls for a new one.
                self.do_what_is_due().await?;
                Ok(step)
            },
            Err(_) => Ok(Step::Quiet),
        }
    }

    /// What follows from the log, once all of it is here.
    async fn do_what_is_due(&mut self) -> anyhow::Result<()> {
        if self.is_current()? {
            self.take_record().await?;
            if self.replica.owner_duties(self.clock.now())? {
                self.changes += 1;
            }
            if self.changes > MAX_CHANGES {
                bail!(
                    "the thread server keeps refusing a new key, so this machine shares nothing \
                     more until it takes one"
                );
            }
        }
        Ok(())
    }

    /// Step until `done`, or until nothing has moved for a while.
    pub(crate) async fn until(
        &mut self,
        mut done: impl FnMut(&mut Self) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        let mut moved = Instant::now();
        loop {
            // Look only at what is due already, never before a step.
            if self.step().await? != Step::Quiet {
                moved = Instant::now();
            }
            if done(self)? {
                return Ok(());
            }
            if moved.elapsed() > PATIENCE {
                bail!("the thread server does not get on with it: try again later");
            }
        }
    }

    /// Catch up, and send everything that can be sent.
    pub(crate) async fn settle(&mut self) -> anyhow::Result<()> {
        self.until(|session| {
            Ok(session.is_current()?
                && session.in_flight == 0
                && (session.replica.unsent()? == 0 || session.is_stuck()?))
        })
        .await
    }

    /// Whether what waits cannot be sent on this connection.
    pub(crate) fn is_stuck(&mut self) -> anyhow::Result<bool> {
        Ok(self.refusals >= MAX_REFUSALS || self.replica.is_stuck()?)
    }

    /// Ask for the turn, and wait for the answer to this claim. One to an
    /// earlier claim, which nobody waits for any more, may come first.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "claimed by the harness hooks, which are the next milestone"
        )
    )]
    pub(crate) async fn claim(&mut self, claim: Claim) -> anyhow::Result<ClaimAnswer> {
        check(self.replica, &self.clock)?;
        self.socket.send(&ClientMessage::Claim(claim)).await?;
        self.answer(|step| match step {
            Step::Claimed(id, answer) if id == claim.claim => Some(answer),
            _ => None,
        })
        .await
    }

    /// What only the harness hooks will send: releases, renewals and
    /// withdrawals.
    #[cfg(test)]
    pub(crate) async fn send(&mut self, message: &ClientMessage) -> anyhow::Result<()> {
        Ok(self.socket.send(message).await?)
    }

    /// End the turn that everyone sees now, if there still is that one.
    pub(crate) async fn stop(&mut self, turn: u64) -> anyhow::Result<bool> {
        check(self.replica, &self.clock)?;
        self.socket.send(&ClientMessage::Stop { turn }).await?;
        self.answer(|step| match step {
            Step::Stopped(number, ended) if number == turn => Some(ended),
            _ => None,
        })
        .await
    }

    /// Have the server delete its copy.
    pub(crate) async fn delete_thread(&mut self) -> anyhow::Result<()> {
        self.socket.send(&ClientMessage::DeleteThread).await?;
        self.answer(|step| (step == Step::Deleted).then_some(()))
            .await
    }

    async fn answer<T>(&mut self, find: impl Fn(Step) -> Option<T>) -> anyhow::Result<T> {
        let until = Instant::now() + PATIENCE;
        loop {
            let message = timeout_at(until, self.socket.receive())
                .await
                .context("the thread server does not answer")??;
            if let Some(found) = find(self.handle(message)?) {
                return Ok(found);
            }
        }
    }

    pub(crate) async fn close(self) {
        self.socket.close().await;
    }

    /// Open the invite's copy of the key once the log is here to check it
    /// against, and only then let the server delete it.
    async fn take_record(&mut self) -> anyhow::Result<()> {
        if let Some(record) = self.record.take() {
            self.replica.open_record(&record)?;
            self.socket.send(&ClientMessage::RecordOpened).await?;
        } else if self.replica.invite()?.is_some() {
            // A key change came first, and this machine has that key.
            self.replica.forget_invite()?;
        }
        Ok(())
    }

    async fn send_waiting(&mut self) -> anyhow::Result<()> {
        if self.in_flight > 0 || self.resume_at.is_some_and(|at| Instant::now() < at) {
            return Ok(());
        }
        self.resume_at = None;
        // The entry with its keys goes another way (`finish_joining`), and
        // nothing else can come before that is in the log.
        let me = self.replica.meta()?.me;
        if self.replica.state().signing_key(me).is_none() {
            return Ok(());
        }
        let mut batch = self.replica.outgoing_for(
            self.clock.now(),
            self.target,
            !self.controls_only && self.refusals < MAX_REFUSALS,
        )?;
        let count = batch.len();
        let message = match batch.first_mut().map(|first| first.record.take()) {
            None => return Ok(()),
            Some(Some(record)) => ClientMessage::Invite {
                entry: batch.remove(0).entry,
                record,
            },
            Some(None) => ClientMessage::Append {
                entries: batch
                    .into_iter()
                    .map(|one| one.entry)
                    .collect::<Vec<Blob>>(),
            },
        };
        self.socket.send(&message).await?;
        self.in_flight = count;
        Ok(())
    }

    fn handle(&mut self, message: ServerMessage) -> anyhow::Result<Step> {
        match message {
            ServerMessage::Entries { mut entries } => {
                // The server's word, but nothing arrived there after it
                // arrived here: an old entry must not pass for a new one.
                let now = self.clock.now();
                for entry in &mut entries {
                    entry.at = entry.at.min(now);
                }
                let applied = self.replica.apply(&entries)?;
                if let Some(halt) = applied.halted {
                    bail!(halt.to_string());
                }
                Ok(Step::Changed)
            },
            ServerMessage::Receipts { receipts, used } => {
                self.used = used;
                self.in_flight = 0;
                self.pause(&receipts);
                self.replica.receipts(&receipts)?;
                check(self.replica, &self.clock)?;
                Ok(Step::Changed)
            },
            ServerMessage::Turn { turn } => {
                self.turn = turn;
                Ok(Step::Changed)
            },
            ServerMessage::Claimed { claim, answer } => Ok(Step::Claimed(claim, answer)),
            ServerMessage::Renewed { turn, held } => Ok(Step::Renewed(turn, held)),
            ServerMessage::Stopped { turn, ended } => Ok(Step::Stopped(turn, ended)),
            ServerMessage::Deleted => Ok(Step::Deleted),
            other @ (ServerMessage::Goodbye { .. } | ServerMessage::Welcome { .. }) => {
                Err(unexpected(other))
            },
        }
    }

    /// Wait as long as the server asked for, within reason.
    fn pause(&mut self, receipts: &[Receipt]) {
        let for_good = |receipt: &Receipt| match &receipt.outcome {
            Outcome::Refused { problem } => {
                !matches!(problem.code, ProblemCode::TooFast | ProblemCode::Server)
            },
            Outcome::Stored { .. } | Outcome::Duplicate { .. } => false,
        };
        self.refusals += usize::from(receipts.iter().any(for_good));
        let wait = receipts
            .iter()
            .filter_map(|receipt| match &receipt.outcome {
                Outcome::Refused { problem } => match problem.code {
                    ProblemCode::TooFast | ProblemCode::Server => {
                        Some(problem.retry_after.unwrap_or(1).clamp(1, 60))
                    },
                    _ => None,
                },
                Outcome::Stored { .. } | Outcome::Duplicate { .. } => None,
            })
            .max();
        self.resume_at = wait.map(|secs| Instant::now() + Duration::from_secs(secs));
    }
}

fn unexpected(message: ServerMessage) -> anyhow::Error {
    match message {
        ServerMessage::Goodbye { problem } => RemoteError::Refused(problem).into(),
        _ => anyhow::anyhow!("the thread server does not make sense"),
    }
}
