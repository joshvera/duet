//! One member's connection.
//!
//! It keeps no queue of entries: it remembers how far it has sent, and reads
//! on from the database when there is more. So a slow reader costs nothing
//! but its socket, and one that stops reading is cut off.

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use duet_protocol::thread::{
    Hash, MemberId, ThreadId,
    limits::{BATCH_BYTES, BATCH_ENTRIES},
    turn::Turn,
    wire::{Blob, ClientMessage, InviteRecord, Problem, ProblemCode, Receipt, ServerMessage, read},
};
use tokio::{sync::watch, time::Instant};
use tracing::debug;

use super::{
    server::{Connected, Server},
    store::{News, no_thread, problem, unauthorized},
};

/// The longest a client may take to say hello, or to read what it is sent.
const PATIENCE: Duration = Duration::from_secs(30);

/// How often a quiet connection is tried, and how long it may stay silent.
const PING: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(95);

struct Session {
    server: Server,
    thread: ThreadId,
    member: MemberId,
    ws: WebSocket,
    /// When anything last came, a pong included.
    heard: Instant,
}

/// The connection is over: with a last word, or without anyone to say it to.
enum End {
    Say(Problem),
    Gone,
}

impl From<Problem> for End {
    fn from(problem: Problem) -> Self {
        Self::Say(problem)
    }
}

pub(crate) async fn run(
    server: Server,
    thread: ThreadId,
    member: MemberId,
    ws: WebSocket,
    _place: Connected,
) {
    let mut session = Session {
        server,
        thread,
        member,
        ws,
        heard: Instant::now(),
    };
    if let Err(End::Say(problem)) = session.go().await {
        let _ = session.send(&ServerMessage::Goodbye { problem }).await;
        let _ = session.ws.send(Message::Close(None)).await;
    }
    debug!(%thread, %member, "disconnected");
}

impl Session {
    async fn go(&mut self) -> Result<(), End> {
        let hello = tokio::time::timeout(PATIENCE, self.receive())
            .await
            .map_err(|_| End::Gone)??;
        let ClientMessage::Hello { seq, log } = hello else {
            return Err(bad_request("the first message has to be `hello`").into());
        };
        let (mut news, mut sent) = self.welcome(seq, log).await?;
        let mut turn = None;
        let mut ping = tokio::time::interval(PING);
        loop {
            let latest = news.borrow_and_update().clone();
            if let Some(why) = latest.gone {
                return Err(why.into());
            }
            if turn != Some(latest.turn) {
                turn = Some(latest.turn);
                self.send_turn(latest.turn).await?;
            }
            if sent < latest.seq {
                sent = self.send_page(sent).await?;
            }
            // While there is more to send, only look whether something came.
            let more = sent < latest.seq;
            tokio::select! {
                biased;
                message = self.receive() => {
                    self.handle(message?).await?;
                },
                changed = news.changed() => {
                    if changed.is_err() {
                        return Err(problem(ProblemCode::Server, "the server failed").into());
                    }
                },
                () = std::future::ready(()), if more => {},
                _ = ping.tick() => {
                    if self.heard.elapsed() > SILENCE {
                        return Err(End::Gone);
                    }
                    self.put(Message::Ping(Vec::new().into())).await?;
                },
            }
        }
    }

    /// Compare the two logs at the lower of their ends, and say where this
    /// one is. What to make of a difference is the client's to decide.
    async fn welcome(&mut self, seq: u64, log: Hash) -> Result<(watch::Receiver<News>, u64), End> {
        let (thread, member) = (self.thread, self.member);
        let (welcome, news, same) = self
            .server
            .call(move |store, _| {
                let record = store.invite_record(thread, member)?;
                let limits = store.limits.clone();
                let loaded = store.member(thread, member)?;
                let state = &loaded.state;
                let here = state.log_hash(seq);
                let welcome = ServerMessage::Welcome {
                    seq: state.seq(),
                    log: here.unwrap_or_else(|| state.head()),
                    record,
                    used: loaded.usage.percent(&limits),
                };
                Ok((welcome, loaded.news.subscribe(), here == Some(log)))
            })
            .await?;
        self.send(&welcome).await?;
        if !same {
            // Two histories, or this one is behind. The client says which.
            return Err(End::Gone);
        }
        Ok((news, seq))
    }

    async fn send_page(&mut self, after: u64) -> Result<u64, End> {
        let (thread, member) = (self.thread, self.member);
        let entries = self
            .server
            .call(move |store, _| store.entries_after(thread, member, after))
            .await?;
        let last = entries.last().map_or(after, |entry| entry.seq);
        if last > after {
            self.send(&ServerMessage::Entries { entries }).await?;
        }
        Ok(last)
    }

    async fn send_turn(&mut self, turn: Turn) -> Result<(), End> {
        self.send(&ServerMessage::Turn { turn }).await
    }

    /// Hold a member to their rate of messages about the turn. They wait on
    /// their own connections, and none of what they sent is lost.
    async fn not_too_fast(&mut self) -> Result<(), End> {
        let (thread, member) = (self.thread, self.member);
        while let Some(wait) = self
            .server
            .call(move |store, _| store.turn_wait(thread, member))
            .await?
        {
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    async fn handle(&mut self, message: ClientMessage) -> Result<(), End> {
        let (thread, member) = (self.thread, self.member);
        if !matches!(
            message,
            ClientMessage::Append { .. } | ClientMessage::Invite { .. }
        ) {
            self.not_too_fast().await?;
        }
        let reply = match message {
            ClientMessage::Hello { .. } => {
                return Err(bad_request("`hello` comes once").into());
            },
            ClientMessage::Append { entries } => self.append(entries, None).await?,
            ClientMessage::Invite { entry, record } => {
                let record = InviteRecord::parse(&record.0)
                    .ok_or_else(|| bad_request("the invite record does not parse"))?;
                self.append(vec![entry], Some(record)).await?
            },
            ClientMessage::RecordOpened => {
                self.server
                    .call(move |store, _| store.record_opened(thread, member))
                    .await?;
                return Ok(());
            },
            ClientMessage::Claim(_)
            | ClientMessage::Withdraw { .. }
            | ClientMessage::Release { .. }
            | ClientMessage::Renew { .. }
            | ClientMessage::Stop { .. } => {
                let answer = self
                    .server
                    .call(move |store, _| store.turn(thread, member, &message))
                    .await?;
                match answer {
                    Some(answer) => answer,
                    None => return Ok(()),
                }
            },
            ClientMessage::DeleteThread => {
                self.delete().await?;
                ServerMessage::Deleted
            },
        };
        self.send(&reply).await
    }

    async fn append(
        &mut self,
        entries: Vec<Blob>,
        record: Option<InviteRecord>,
    ) -> Result<ServerMessage, End> {
        let bytes: usize = entries.iter().map(|entry| entry.0.len()).sum();
        if entries.len() > BATCH_ENTRIES || bytes > BATCH_BYTES {
            return Err(bad_request("the batch is too large").into());
        }
        let (thread, member) = (self.thread, self.member);
        let (receipts, used): (Vec<Receipt>, u8) = self
            .server
            .call(move |store, _| {
                let entries: Vec<Vec<u8>> = entries.into_iter().map(|entry| entry.0).collect();
                let receipts = store.append(thread, member, &entries, record.as_ref())?;
                let limits = store.limits.clone();
                Ok((receipts, store.load(thread)?.usage.percent(&limits)))
            })
            .await?;
        Ok(ServerMessage::Receipts { receipts, used })
    }

    async fn delete(&mut self) -> Result<(), End> {
        let (thread, member) = (self.thread, self.member);
        self.server
            .call(move |store, _| {
                store.member(thread, member)?;
                if member != MemberId::OWNER {
                    return Err(unauthorized());
                }
                store.delete(thread, no_thread())
            })
            .await?;
        Ok(())
    }

    /// The next message. Dropping this loses none.
    async fn receive(&mut self) -> Result<ClientMessage, End> {
        loop {
            let frame = self.ws.recv().await;
            self.heard = Instant::now();
            match frame {
                Some(Ok(Message::Text(text))) => {
                    return read(&text).map_err(|error| {
                        End::Say(problem(ProblemCode::BadRequest, error.to_string()))
                    });
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(End::Gone),
                Some(Ok(_)) => {},
            }
        }
    }

    async fn send(&mut self, message: &ServerMessage) -> Result<(), End> {
        let text = serde_json::to_string(message).map_err(|_| End::Gone)?;
        self.put(Message::Text(text.into())).await
    }

    async fn put(&mut self, message: Message) -> Result<(), End> {
        match tokio::time::timeout(PATIENCE, self.ws.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(End::Gone),
        }
    }
}

fn bad_request(message: &str) -> Problem {
    problem(ProblemCode::BadRequest, message)
}
