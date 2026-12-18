//! A Sheprd chat as a share source: its live transcript, read over the
//! chat's own socket, and guest prompts delivered through it.
//!
//! Guest prompts use Sheprd's guest-prompt command (protocol revision 6,
//! `docs/chat-guests.md` in Sheprd): Sheprd asks the person on desktop and
//! phone, tells the agent the words are a guest's, and acknowledges only
//! once the person decides. A chat program older than that answers
//! `unsupported`; only then does duet fall back to a framed plain prompt,
//! behind its own approval.
//!
//! `duet mcp` runs as the chat agent's child, so it inherits
//! `SHEPRD_CHAT_ENDPOINT`, the id of the chat it serves.

use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use duet_protocol::wire::Outcome;
use sheprd_chat_protocol::{
    AGENT_CHAT_ENV, ClientKind, ClientMessage, Command, CommandId, EndpointId, EntryKind,
    MAX_GUEST_PROMPT_SIZE, REVISION, Rejection, ServerMessage, Status, ToolStatus, Transcript,
    VERSION, endpoint_address, read_frame, shows_as_written, write_frame,
};
use tokio::sync::{oneshot, watch};

use crate::{
    conversation::{self, Item, Rendered},
    usage::{Meter, Spent},
};

/// How long a prompt waits for the chat's acknowledgement.
const ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a guest prompt waits for the person to decide in Sheprd. The
/// guest stops waiting sooner (the relay's own limit); this only bounds
/// what duet keeps.
const GUEST_ACK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Entries of a chat's transcript read for usage, newest first.
const METERED_ENTRIES: usize = 256;
const _: () = assert!(
    METERED_ENTRIES <= crate::usage::REMEMBERED,
    "the meter must remember every entry read again"
);

/// What duet calls itself in Sheprd's guest labels: "Alex via duet".
const TOOL: &str = "duet";

/// What the chat did with a guest prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GuestAck {
    /// The chat answered: allowed (`Outcome::Done`) or refused.
    Answered(Outcome),
    /// The chat program predates guest prompts.
    Unsupported,
}

type Waiting = Arc<Mutex<HashMap<CommandId, oneshot::Sender<Option<Rejection>>>>>;

#[cfg(test)]
type AfterReply = Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

/// A connection to the chat this process serves.
#[derive(Clone)]
pub(crate) struct SheprdChat {
    writer: Arc<Mutex<UnixStream>>,
    waiting: Waiting,
    /// The chat answered `unsupported` to a guest prompt: it is too old.
    legacy: Arc<AtomicBool>,
    /// Hold the writer task after the frame has reached the socket.
    #[cfg(test)]
    after_write: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Run after the chat answers, before the route processes the reply.
    #[cfg(test)]
    pub(crate) after_reply: Option<AfterReply>,
}

/// What connecting returns: the chat, its agent's name, and its
/// conversation as text, updated as it changes.
pub(crate) struct Connected {
    pub(crate) chat: SheprdChat,
    pub(crate) agent: String,
    pub(crate) conversation: watch::Receiver<Rendered>,
}

/// The chat this process runs under, if any.
pub(crate) fn endpoint() -> Option<EndpointId> {
    std::env::var(AGENT_CHAT_ENV).ok()?.parse().ok()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SheprdChat {
    /// What the chat's turns spend is charged through `meter`.
    pub(crate) fn connect(id: &EndpointId, meter: Meter) -> anyhow::Result<Connected> {
        let path = endpoint_address(id).context("no directory for Sheprd chat sockets")?;
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("could not reach the Sheprd chat at {}", path.display()))?;
        Self::handshake(stream, meter)
    }

    fn handshake(mut stream: UnixStream, meter: Meter) -> anyhow::Result<Connected> {
        let hello = ClientMessage::Hello {
            client: ClientKind::Cli,
            revision: REVISION,
            since: None,
            version: VERSION,
        };
        write_frame(&mut stream, &hello)?;
        let mut reader = stream.try_clone()?;
        let agent = match read_frame::<_, ServerMessage>(&mut reader)? {
            Some(ServerMessage::Welcome { agent, .. }) => agent,
            Some(ServerMessage::Bye { reason }) => bail!("the chat refused duet: {reason:?}"),
            other => bail!("unexpected first message from the chat: {other:?}"),
        };
        let (updates, conversation) = watch::channel(Rendered::default());
        let waiting: Waiting = Arc::default();
        let reader_waiting = Arc::clone(&waiting);
        std::thread::spawn(move || follow(reader, &updates, &reader_waiting, meter));
        Ok(Connected {
            chat: Self {
                writer: Arc::new(Mutex::new(stream)),
                waiting,
                legacy: Arc::default(),
                #[cfg(test)]
                after_write: None,
                #[cfg(test)]
                after_reply: None,
            },
            agent,
            conversation,
        })
    }

    /// Whether the chat takes Sheprd guest prompts, as far as we know.
    pub(crate) fn takes_guests(&self) -> bool {
        !self.legacy.load(Ordering::Relaxed)
    }

    /// Relay a guest's prompt. Sheprd asks the person, so this resolves
    /// only once they decide (or [`GUEST_ACK_TIMEOUT`] passes). `name` is
    /// already cleaned; text Sheprd would refuse is refused here first.
    pub(crate) async fn guest_prompt(&self, name: &str, text: &str) -> anyhow::Result<GuestAck> {
        let guest = sheprd_chat_protocol::Guest::new(name, TOOL);
        if let Some(outcome) = precheck(&guest, text) {
            return Ok(GuestAck::Answered(outcome));
        }
        let command = Command::GuestPrompt {
            text: text.to_owned(),
            guest,
        };
        let reply = self.command(command, GUEST_ACK_TIMEOUT).await?;
        #[cfg(test)]
        if let Some(after_reply) = &self.after_reply {
            after_reply().await;
        }
        match reply {
            Some(Rejection::Unsupported) => {
                self.legacy.store(true, Ordering::Relaxed);
                Ok(GuestAck::Unsupported)
            },
            rejection => Ok(GuestAck::Answered(outcome(rejection))),
        }
    }

    /// For chats older than guest prompts: send `text`, already framed as
    /// a guest's (`framing::block`), as a plain prompt queued behind a
    /// running turn. The
    /// caller has had duet's supervisor approve it first when needed.
    pub(crate) async fn prompt(&self, text: &str) -> anyhow::Result<()> {
        let command = Command::Prompt {
            text: text.to_owned(),
            attachments: Vec::new(),
            origin: None,
        };
        match self.command(command, ACK_TIMEOUT).await? {
            None => Ok(()),
            Some(rejection) => bail!("the chat refused the prompt: {rejection:?}"),
        }
    }

    /// Send a command and wait for its acknowledgement.
    async fn command(
        &self,
        command: Command,
        timeout: Duration,
    ) -> anyhow::Result<Option<Rejection>> {
        /// Forgets the command's waiter however the wait ends, a caller
        /// that stops waiting (the share ended) included.
        struct Forget<'a>(&'a Waiting, CommandId);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                lock(self.0).remove(&self.1);
            }
        }
        let id = CommandId::random();
        let (tx, mut rx) = oneshot::channel();
        lock(&self.waiting).insert(id, tx);
        let _forget = Forget(&self.waiting, id);
        let message = ClientMessage::Command { command, id };
        let writer = Arc::clone(&self.writer);
        #[cfg(test)]
        let after_write = self.after_write.clone();
        let written = tokio::task::spawn_blocking(move || {
            let result = write_frame(&mut *lock(&writer), &message);
            #[cfg(test)]
            if let Some(hold) = after_write {
                hold();
            }
            result
        });
        // The reader can have the answer before the writer task returns.
        // A cancelling route polls once more for that answer before refunding.
        let written = tokio::select! {
            biased;
            reply = &mut rx => return reply.context("the chat closed"),
            written = written => written,
        };
        if !matches!(written, Ok(Ok(()))) {
            bail!("could not write to the chat");
        }
        let answer = tokio::time::timeout(timeout, rx).await;
        match answer {
            Ok(Ok(rejection)) => Ok(rejection),
            Ok(Err(_)) => bail!("the chat closed"),
            Err(_) => bail!("the chat did not acknowledge the command in time"),
        }
    }
}

/// A chat program for tests: it welcomes duet, then answers every command
/// with `answer`, reporting each command it got.
#[cfg(test)]
pub(crate) fn fake_chat(
    answer: Option<Rejection>,
) -> anyhow::Result<(SheprdChat, std::sync::mpsc::Receiver<Command>)> {
    fake_chat_after(answer, || true)
}

/// [`fake_chat`], waiting for the test to release each answer or close the chat.
#[cfg(test)]
pub(crate) fn fake_chat_after(
    answer: Option<Rejection>,
    should_ack: impl Fn() -> bool + Send + 'static,
) -> anyhow::Result<(SheprdChat, std::sync::mpsc::Receiver<Command>)> {
    let (ours, mut theirs) = UnixStream::pair()?;
    let (seen, commands) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let welcome = ServerMessage::Welcome {
            agent: "Claude".into(),
            pane: None,
            version: VERSION,
        };
        let _ = write_frame(&mut theirs, &welcome);
        while let Ok(Some(message)) = read_frame::<_, ClientMessage>(&mut theirs) {
            let ClientMessage::Command { command, id } = message else {
                continue;
            };
            let _ = seen.send(command);
            if !should_ack() {
                return;
            }
            let ack = ServerMessage::Ack {
                id,
                rejected: answer,
            };
            if write_frame(&mut theirs, &ack).is_err() {
                return;
            }
        }
    });
    Ok((SheprdChat::handshake(ours, Meter::none())?.chat, commands))
}

/// Refuse here what Sheprd would refuse, with the same outcome.
fn precheck(guest: &sheprd_chat_protocol::Guest, text: &str) -> Option<Outcome> {
    if !guest.is_valid() {
        return Some(Outcome::InvalidName);
    }
    if text.trim().is_empty() {
        return Some(Outcome::Failed);
    }
    if text.len() > MAX_GUEST_PROMPT_SIZE {
        return Some(Outcome::TooLong);
    }
    (!shows_as_written(text)).then_some(Outcome::HiddenText)
}

/// What the chat's answer to a guest prompt means for the guest.
fn outcome(rejection: Option<Rejection>) -> Outcome {
    match rejection {
        None => Outcome::Done,
        Some(Rejection::Denied) => Outcome::Denied,
        Some(Rejection::NotReady) => Outcome::NotReady,
        Some(Rejection::HiddenText) => Outcome::HiddenText,
        Some(Rejection::InvalidGuest) => Outcome::InvalidName,
        Some(Rejection::PromptTooLong) => Outcome::TooLong,
        Some(Rejection::QueueFull) => Outcome::Busy,
        // `guest_only` means duet sent the person's command on its guest
        // connection: a bug here, never the guest's doing.
        Some(_) => Outcome::Failed,
    }
}

/// Keep the transcript current and publish it as text until the chat closes.
fn follow(
    mut reader: UnixStream,
    updates: &watch::Sender<Rendered>,
    waiting: &Waiting,
    mut meter: Meter,
) {
    let mut transcript: Option<Transcript> = None;
    while let Ok(Some(message)) = read_frame::<_, ServerMessage>(&mut reader) {
        match message {
            ServerMessage::Snapshot {
                transcript: snapshot,
                ..
            } => transcript = Some(*snapshot),
            ServerMessage::Change { change, .. } => {
                let applied = transcript.as_mut().map(|t| t.apply(&change));
                if matches!(applied, Some(Err(_))) {
                    break;
                }
            },
            ServerMessage::Ack { id, rejected } => {
                if let Some(waiter) = lock(waiting).remove(&id) {
                    let _ = waiter.send(rejected);
                }
                continue;
            },
            ServerMessage::Bye { .. } => break,
            _ => continue,
        }
        if let Some(transcript) = &transcript {
            meter_turns(transcript, &mut meter);
            let text = render(transcript);
            updates.send_if_modified(|current| {
                let changed = *current != text;
                if changed {
                    *current = text;
                }
                changed
            });
        }
    }
    lock(waiting).clear();
}

/// Charge each finished turn's tokens to the guest whose prompt started
/// it, as Sheprd names it ("Alex (g1)" relayed by duet): the chat records
/// who wrote each prompt, so no words need matching (but a chat too old
/// for guest prompts shows duet's framed text, matched as elsewhere). Each snapshot holds
/// the turns again: each is charged once, by entry id. Sheprd gives turn
/// tokens but no per-turn cost.
fn meter_turns(transcript: &Transcript, meter: &mut Meter) {
    // The newest entries only, well within what the meter remembers, so
    // no turn is charged twice; the owner is kept from the last snapshot
    // for a turn whose prompt is older than that.
    let skip = transcript.entries.len().saturating_sub(METERED_ENTRIES);
    for entry in &transcript.entries[skip..] {
        match &entry.kind {
            EntryKind::User {
                guest: Some(guest), ..
            } => meter.prompt_by(&format!("user-{}", entry.id.0), duet_guest_id(guest)),
            // A chat older than guest prompts got them framed, as text.
            EntryKind::User { text, .. } => {
                meter.prompt_once(&format!("user-{}", entry.id.0), text)
            },
            EntryKind::Turn(summary) => {
                let Some(tokens) = summary.tokens else {
                    continue;
                };
                let total = tokens.total.max(tokens.input.saturating_add(tokens.output));
                let spent = Spent {
                    tokens: duet_protocol::usage::Tokens {
                        input: total.saturating_sub(tokens.output),
                        output: tokens.output,
                    },
                    cost_micros: None,
                };
                meter.spend(Some(&format!("turn-{}", entry.id.0)), spent);
            },
            _ => {},
        }
    }
}

/// The duet guest id in a Sheprd guest's name, `Alex (g1)`, for prompts
/// duet relayed; another tool's guests are none of duet's.
fn duet_guest_id(guest: &sheprd_chat_protocol::Guest) -> Option<&str> {
    if guest.tool != TOOL {
        return None;
    }
    let id = guest.name.strip_suffix(')')?.rsplit_once(" (")?.1;
    duet_protocol::guest::looks_like_id(id).then_some(id)
}

/// The conversation as plain text for guests: what was asked, answered,
/// and done, without the agent's private reasoning.
pub(crate) fn render(transcript: &Transcript) -> Rendered {
    let skip = transcript
        .entries
        .len()
        .saturating_sub(conversation::MAX_ITEMS);
    let items: Vec<Item> = transcript.entries[skip..]
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::User {
                text, guest: None, ..
            } => Some(Item::Person(text.clone())),
            // A guest's prompt the person allowed: never shown as theirs.
            EntryKind::User {
                text,
                guest: Some(guest),
                ..
            } => Some(Item::Guest {
                name: guest.label(),
                text: text.clone(),
            }),
            EntryKind::Agent { text } => Some(Item::Agent(text.clone())),
            EntryKind::Tool(tool) => Some(Item::Tool {
                id: None,
                status: match tool.status {
                    ToolStatus::Pending => conversation::ToolStatus::Pending,
                    ToolStatus::InProgress => conversation::ToolStatus::Running,
                    ToolStatus::Completed => conversation::ToolStatus::Done,
                    ToolStatus::Failed => conversation::ToolStatus::Failed,
                },
                title: tool.title.clone(),
            }),
            EntryKind::Notice { text, .. } => Some(Item::Notice(text.clone())),
            _ => None,
        })
        .collect();
    let status = match &transcript.status {
        Status::Starting => conversation::Status::Starting,
        Status::Idle => conversation::Status::Idle,
        Status::Working => conversation::Status::Working,
        Status::Failed { .. } => conversation::Status::Failed,
        Status::Exited { .. } => conversation::Status::Exited,
    };
    Rendered {
        text: conversation::render(&transcript.agent, items.iter(), Some(status)),
        status: Some(status),
    }
}

#[cfg(test)]
mod tests {
    use sheprd_chat_protocol::{Entry, EntryId};

    use super::*;

    #[test]
    fn renders_prompts_answers_and_tools_but_not_thoughts() -> Result<(), serde_json::Error> {
        let mut transcript: Transcript = serde_json::from_value(serde_json::json!({
            "agent": "Claude",
        }))?;
        let entry = |id, kind| Entry {
            id: EntryId(id),
            kind,
        };
        transcript.entries = vec![
            entry(
                1,
                EntryKind::User {
                    text: "fix the test, café".into(),
                    files: 0,
                    note: None,
                    guest: None,
                },
            ),
            entry(
                4,
                EntryKind::User {
                    text: "add a test".into(),
                    files: 0,
                    note: Some("sheprd note".into()),
                    guest: Some(sheprd_chat_protocol::Guest::new("Alex (g1)", TOOL)),
                },
            ),
            entry(
                2,
                EntryKind::Thought {
                    text: "secret reasoning".into(),
                },
            ),
            entry(
                3,
                EntryKind::Agent {
                    text: "Done.\x1b[2J".into(),
                },
            ),
        ];
        let text = render(&transcript).text;
        assert!(text.contains("### Person\nfix the test, café"), "{text}");
        assert!(text.contains("### Claude\nDone.[2J\n"), "{text}");
        assert!(!text.contains("secret reasoning"), "{text}");
        assert!(
            text.contains("### Guest Alex (g1) via duet\nadd a test"),
            "{text}"
        );
        assert!(!text.contains("sheprd note"), "{text}");
        Ok(())
    }

    #[test]
    fn charges_turns_to_the_guest_sheprd_names() -> Result<(), serde_json::Error> {
        use duet_protocol::{
            guest::Guest,
            usage::{Cap, Tokens},
        };

        use crate::usage::{Ledger, Measures};

        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS);
        let alex = Guest {
            id: "g1".into(),
            name: "Alex".into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        let capped = Cap {
            tokens: Some(1_000_000),
            cost_micros: None,
        };
        assert!(ledger.set_cap(None, capped).is_ok());
        let add = duet_protocol::Input::Prompt {
            text: "add a test".into(),
        };
        assert!(
            ledger
                .admit(
                    Some(&alex),
                    &add,
                    crate::usage::Form::Named(alex.id.clone()),
                    "add a test"
                )
                .is_ok()
        );
        assert!(
            ledger.budget(Some(&alex)).1.waiting,
            "until the chat shows it"
        );
        let docs = Ledger::framed(&alex, "and docs");
        ledger.delivered(Some(&alex), &docs, crate::usage::Form::Framed);
        let turn = |input, output| {
            serde_json::from_value::<EntryKind>(serde_json::json!({
                "type": "turn",
                "duration_ms": 10,
                "end": "done",
                "tokens": { "input": input, "output": output, "total": input + output },
            }))
        };
        let mut transcript: Transcript = serde_json::from_value(serde_json::json!({
            "agent": "Claude",
        }))?;
        let user = |text: &str, guest: Option<sheprd_chat_protocol::Guest>| EntryKind::User {
            text: text.into(),
            files: 0,
            note: None,
            guest,
        };
        let duet = |name: &str| Some(sheprd_chat_protocol::Guest::new(name, TOOL));
        let entries = [
            user("mine", None),
            turn(100, 10)?,
            user("add a test", duet("Alex (g1)")),
            turn(2_000, 50)?,
            // Another tool's guest, and a duet guest with no prompts here.
            user(
                "theirs",
                Some(sheprd_chat_protocol::Guest::new("Alex (g1)", "other")),
            ),
            turn(7, 7)?,
            user("spoof", duet("Bo (g9)")),
            turn(9, 9)?,
            // From a chat too old for guest prompts: framed text.
            user(&docs, None),
            turn(300, 3)?,
        ];
        transcript.entries = entries
            .into_iter()
            .enumerate()
            .map(|(id, kind)| Entry {
                id: EntryId(id as u64),
                kind,
            })
            .collect();
        let mut meter = Meter::new(&ledger);
        meter_turns(&transcript, &mut meter);
        meter_turns(&transcript, &mut meter);
        assert!(!ledger.budget(Some(&alex)).1.waiting, "its turn was seen");
        assert_eq!(
            ledger.budget(Some(&alex)).1.tokens,
            Some(Tokens {
                input: 2_300,
                output: 53
            })
        );
        Ok(())
    }

    #[test]
    fn sheprd_refusals_map_to_guest_outcomes() {
        assert_eq!(outcome(None), Outcome::Done);
        assert_eq!(outcome(Some(Rejection::Denied)), Outcome::Denied);
        assert_eq!(outcome(Some(Rejection::NotReady)), Outcome::NotReady);
        assert_eq!(outcome(Some(Rejection::GuestOnly)), Outcome::Failed);
        assert_eq!(outcome(Some(Rejection::InvalidGuest)), Outcome::InvalidName);
        assert_eq!(outcome(Some(Rejection::HiddenText)), Outcome::HiddenText);
        assert_eq!(outcome(Some(Rejection::QueueFull)), Outcome::Busy);
        assert_eq!(outcome(Some(Rejection::Other)), Outcome::Failed);
    }

    #[tokio::test]
    async fn guest_prompts_go_to_sheprd_with_the_guest_named() -> anyhow::Result<()> {
        let (chat, commands) = fake_chat(Some(Rejection::Denied))?;
        let ack = chat.guest_prompt("Alex (g1)", "add a test").await?;
        assert_eq!(ack, GuestAck::Answered(Outcome::Denied));
        let Command::GuestPrompt { text, guest } = commands.recv()? else {
            anyhow::bail!("not a guest prompt");
        };
        assert_eq!(text, "add a test", "sent as written, not framed");
        assert_eq!(guest.label(), "Alex (g1) via duet");
        assert!(chat.takes_guests());
        Ok(())
    }

    #[tokio::test]
    async fn guest_ack_is_visible_before_the_writer_task_returns() -> anyhow::Result<()> {
        for (reply, expected) in [
            (None, Outcome::Done),
            (Some(Rejection::NotReady), Outcome::NotReady),
        ] {
            let (mut chat, commands) = fake_chat(reply)?;
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = Mutex::new(held);
            chat.after_write = Some(Arc::new(move || {
                let _ = lock(&held).recv();
            }));
            let ack = tokio::time::timeout(
                Duration::from_secs(2),
                chat.guest_prompt("Alex", "continue"),
            )
            .await;
            drop(release);
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::GuestPrompt { .. })
            ));
            assert_eq!(
                ack.context("received frame but writer still blocked the ack")??,
                GuestAck::Answered(expected)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn older_chats_are_remembered_as_such() -> anyhow::Result<()> {
        let (chat, _commands) = fake_chat(Some(Rejection::Unsupported))?;
        assert_eq!(
            chat.guest_prompt("Alex", "hi").await?,
            GuestAck::Unsupported
        );
        assert!(!chat.takes_guests());
        Ok(())
    }

    #[test]
    fn text_sheprd_would_refuse_is_refused_first() {
        let alex = sheprd_chat_protocol::Guest::new("Alex (g1)", TOOL);
        assert_eq!(precheck(&alex, "run the tests\nplease"), None);
        assert_eq!(precheck(&alex, "hi\u{202e}"), Some(Outcome::HiddenText));
        assert_eq!(precheck(&alex, "hi\r"), Some(Outcome::HiddenText));
        assert_eq!(precheck(&alex, "  "), Some(Outcome::Failed));
        let long = "a".repeat(MAX_GUEST_PROMPT_SIZE + 1);
        assert_eq!(precheck(&alex, &long), Some(Outcome::TooLong));
        let bad = sheprd_chat_protocol::Guest::new("<b>", TOOL);
        assert_eq!(precheck(&bad, "hi"), Some(Outcome::InvalidName));
    }
}
