//! The proxy between an ACP client and its agent: every line passes
//! through as it came, while duet follows the shared session, answers its
//! own `/duet` command, and adds what the share needs: guest prompts sent
//! to the agent, and questions for the person sent to the client.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use agent_client_protocol::v1::schema::{
    AGENT_METHOD_NAMES, AvailableCommand, AvailableCommandsUpdate, CLIENT_METHOD_NAMES,
    ContentBlock, ContentChunk, PromptRequest, PromptResponse, SessionNotification, SessionUpdate,
    StopReason,
};
use anyhow::bail;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::{
    io::{AsyncRead, BufReader},
    sync::{Notify, watch},
};

use crate::conversation::Rendered;

use super::{
    command,
    side::{Side, next_line},
    state::{Message, Pin, State, classify, prompt_text},
};

/// How long an approved guest prompt waits for a running turn to end.
const IDLE_WAIT: Duration = Duration::from_secs(30);

/// How long duet follows a guest's turn before it stops counting it.
const TURN_LIMIT: Duration = Duration::from_secs(60 * 60);

/// Notes kept for `/duet`.
const NOTES: usize = 8;

/// Why a request using one of duet's ids is refused.
const FORGED: &str = "duet: this request id is reserved for duet";

/// The command duet adds to the agent's own.
pub(crate) const COMMAND: &str = "duet";

#[derive(Clone)]
pub(crate) struct Proxy {
    inner: Arc<Inner>,
}

struct Inner {
    client: Side,
    agent: Side,
    state: Mutex<State>,
    conversation: watch::Sender<Rendered>,
    /// A turn ended in the shared session.
    idle: Notify,
    share: Mutex<command::Share>,
    notes: Mutex<VecDeque<String>>,
    private: Mutex<Option<String>>,
    node_joins: Mutex<VecDeque<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Proxy {
    pub(crate) fn new(client: Side, agent: Side, label: &str) -> Self {
        let state = State::new(label);
        let (conversation, _) = watch::channel(state.rendered());
        Self {
            inner: Arc::new(Inner {
                client,
                agent,
                state: Mutex::new(state),
                conversation,
                idle: Notify::new(),
                share: Mutex::new(command::Share::Starting),
                notes: Mutex::default(),
                private: Mutex::default(),
                node_joins: Mutex::default(),
            }),
        }
    }

    pub(crate) fn client(&self) -> &Side {
        &self.inner.client
    }

    /// The agent's name, as guests read it.
    pub(crate) fn label(&self) -> String {
        lock(&self.inner.state).agent().to_owned()
    }

    /// The shared session's conversation, as it changes.
    pub(crate) fn conversation(&self) -> watch::Receiver<Rendered> {
        self.inner.conversation.subscribe()
    }

    /// The shared session's working directory, which code reads follow.
    pub(crate) fn shared_cwd(&self) -> Option<PathBuf> {
        lock(&self.inner.state).shared_cwd().map(Path::to_path_buf)
    }

    pub(crate) fn shared_session(&self) -> Option<String> {
        lock(&self.inner.state).shared().map(str::to_owned)
    }

    pub(crate) fn set_share(&self, share: command::Share) {
        *lock(&self.inner.share) = share;
    }

    pub(crate) fn with_share<T>(&self, read: impl FnOnce(&command::Share) -> T) -> T {
        read(&lock(&self.inner.share))
    }

    pub(crate) fn note(&self, text: &str) {
        Self::remember(&self.inner.notes, text);
    }

    pub(crate) fn node_join(&self, text: &str) {
        Self::remember(&self.inner.node_joins, text);
    }

    fn remember(notes: &Mutex<VecDeque<String>>, text: &str) {
        let mut notes = lock(notes);
        if notes.len() == NOTES {
            notes.pop_front();
        }
        notes.push_back(text.to_owned());
    }

    pub(crate) fn private_note(&self, text: &str) {
        *lock(&self.inner.private) = Some(text.to_owned());
    }

    pub(crate) fn notes(&self) -> Vec<String> {
        lock(&self.inner.private)
            .iter()
            .chain(lock(&self.inner.node_joins).iter())
            .chain(lock(&self.inner.notes).iter())
            .cloned()
            .collect()
    }

    fn publish(&self) {
        let rendered = lock(&self.inner.state).rendered();
        self.inner.conversation.send_if_modified(|current| {
            let changed = *current != rendered;
            if changed {
                *current = rendered;
            }
            changed
        });
    }

    /// Pass what the client sends on to the agent, until it closes.
    pub(crate) async fn pump_client(&self, input: impl AsyncRead + Unpin) {
        let mut input = BufReader::new(input);
        while let Some(line) = next_line(&mut input).await {
            let line = match line {
                Ok(line) => line,
                // Not UTF-8, so not JSON-RPC: passed along as it came.
                Err(bytes) => {
                    if self.inner.agent.send_bytes(bytes).await.is_err() {
                        break;
                    }
                    continue;
                },
            };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                if self.inner.agent.send_line(line).await.is_err() {
                    break;
                }
                continue;
            };
            match classify(&value) {
                Message::Response { id } if self.inner.client.is_ours(id) => {
                    self.inner.client.take_answer(id, &value);
                    continue;
                },
                // Its answer would be taken for one to duet's own request, or
                // dropped as one: refused, never left hanging.
                Message::Request { id, .. } if self.reserved(id) => {
                    let _ = self.inner.client.refuse(id, FORGED).await;
                    continue;
                },
                // Answers nothing the agent asked.
                Message::Response { id } if self.inner.agent.is_ours(id) => continue,
                Message::Request { id, method, params }
                    if method == AGENT_METHOD_NAMES.session_prompt
                        && let Some((session, args)) = duet_command(params) =>
                {
                    let (proxy, id) = (self.clone(), id.clone());
                    tokio::spawn(async move { proxy.run_command(id, session, args).await });
                    continue;
                },
                _ => {},
            }
            let switched = {
                let mut state = lock(&self.inner.state);
                let before = state.pin();
                state.client_sent(&value);
                state.pin() != before
            };
            if switched {
                self.inner.idle.notify_waiters();
            }
            self.publish();
            if self.inner.agent.send_line(line).await.is_err() {
                break;
            }
        }
        self.inner.client.close();
        self.inner.agent.finish();
    }

    /// Pass what the agent sends on to the client, until it closes.
    pub(crate) async fn pump_agent(&self, input: impl AsyncRead + Unpin) {
        let mut input = BufReader::new(input);
        while let Some(line) = next_line(&mut input).await {
            let mut line = match line {
                Ok(line) => line,
                Err(bytes) => {
                    if self.inner.client.send_bytes(bytes).await.is_err() {
                        break;
                    }
                    continue;
                },
            };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                if self.inner.client.send_line(line).await.is_err() {
                    break;
                }
                continue;
            };
            match classify(&value) {
                Message::Response { id } if self.inner.agent.is_ours(id) => {
                    // An answer to duet, late or not: never the client's.
                    self.inner.agent.take_answer(id, &value);
                    continue;
                },
                // The client's answer would be taken as the person's answer
                // to duet's question, or dropped as duet's.
                Message::Request { id, .. } if self.reserved(id) => {
                    let _ = self.inner.agent.refuse(id, FORGED).await;
                    continue;
                },
                // Answers nothing the client asked.
                Message::Response { id } if self.inner.client.is_ours(id) => continue,
                _ => {},
            }
            let (wake, unlisted) = {
                let mut state = lock(&self.inner.state);
                let (was_busy, before) = (state.busy(), state.pin());
                let unlisted = state.agent_sent(&value);
                (
                    (was_busy && !state.busy()) || state.pin() != before,
                    unlisted,
                )
            };
            if wake {
                self.inner.idle.notify_waiters();
            }
            self.publish();
            if let Some(changed) = with_duet_command(&value) {
                line = changed;
            }
            if self.inner.client.send_line(line).await.is_err() {
                break;
            }
            // Clients such as Zed refuse a `/` command they were not told
            // of: list `/duet` until the agent sends its own list, which
            // then replaces this one, with `/duet` added.
            if let Some(session) = unlisted
                && self.send_duet_command(session).await.is_err()
            {
                break;
            }
        }
        self.inner.agent.close();
    }

    async fn send_duet_command(&self, session: String) -> anyhow::Result<()> {
        let ours = AvailableCommand::new(COMMAND, command::DESCRIPTION);
        let update =
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![ours]));
        let note = serde_json::to_value(SessionNotification::new(session, update))?;
        self.inner
            .client
            .notify(CLIENT_METHOD_NAMES.session_update, note)
            .await
    }

    async fn run_command(&self, id: Value, session: String, args: String) {
        let reply = command::run(self, &args).await;
        let chunk = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::from(reply)));
        let note = SessionNotification::new(session, chunk);
        let done = PromptResponse::new(StopReason::EndTurn);
        if let (Ok(note), Ok(done)) = (serde_json::to_value(note), serde_json::to_value(done)) {
            let client = &self.inner.client;
            let _ = client
                .notify(CLIENT_METHOD_NAMES.session_update, note)
                .await;
            let _ = client.respond(&id, done).await;
        }
    }

    /// An id carrying either side's prefix: duet's alone, from either peer.
    fn reserved(&self, id: &Value) -> bool {
        self.inner.client.is_ours(id) || self.inner.agent.is_ours(id)
    }

    /// The pin of the guest request this task's route handles, if any.
    pub(crate) fn request_pin() -> Option<Pin> {
        REQUEST.try_with(Clone::clone).ok()
    }

    /// Whether `pin`'s session is still the shared one, unswitched.
    pub(crate) fn current(&self, pin: &Pin) -> bool {
        lock(&self.inner.state).pinned(pin).is_some()
    }

    /// The shared session now, to bind a guest request to.
    pub(crate) fn pin(&self) -> Option<Pin> {
        lock(&self.inner.state).pin()
    }

    /// Send an approved guest prompt, already framed as the guest's
    /// (`framing::block`, by `Sink::deliver`), to the agent as a turn of
    /// the pinned session. Refused when that session is no longer the
    /// shared one: the person approved it there, so it never goes to a
    /// thread they switched to since. Returns once it is sent; the turn
    /// goes on without the guest waiting.
    pub(crate) async fn guest_prompt(&self, pin: Option<&Pin>, framed: &str) -> anyhow::Result<()> {
        let Some(pin) = pin else {
            bail!("no ACP session to send it to yet");
        };
        let id = self.inner.agent.next_id();
        let session = self.reserve_turn(&id, pin, framed).await?;
        self.publish();
        let prompt = match self.show_guest_turn(&session, framed).await {
            Ok(prompt) => prompt,
            Err(error) => {
                self.end_guest_turn(&id);
                return Err(error);
            },
        };
        let proxy = self.clone();
        tokio::spawn(async move {
            let method = AGENT_METHOD_NAMES.session_prompt;
            let answer = proxy
                .inner
                .agent
                .request(id.clone(), method, prompt, TURN_LIMIT)
                .await;
            if let Err(error) = answer {
                tracing::debug!("a guest turn ended without an answer: {error}");
            }
            proxy.end_guest_turn(&id);
        });
        Ok(())
    }

    /// Show the person's client the guest turn, framed as the agent will
    /// get it, and return the `session/prompt` params for the agent.
    async fn show_guest_turn(&self, session: &str, framed: &str) -> anyhow::Result<Value> {
        let shown = SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::from(framed)));
        let shown = serde_json::to_value(SessionNotification::new(session.to_owned(), shown))?;
        self.inner
            .client
            .notify(CLIENT_METHOD_NAMES.session_update, shown)
            .await?;
        Ok(serde_json::to_value(PromptRequest::new(
            session.to_owned(),
            vec![ContentBlock::from(framed.to_owned())],
        ))?)
    }

    fn end_guest_turn(&self, id: &Value) {
        lock(&self.inner.state).end_turn(id);
        self.inner.idle.notify_waiters();
        self.publish();
    }

    /// Wait until no turn runs in the pinned session, then start the guest
    /// turn `id` there, under the same lock: two guests woken together
    /// cannot both find it idle.
    async fn reserve_turn(&self, id: &Value, pin: &Pin, framed: &str) -> anyhow::Result<String> {
        let waited = tokio::time::timeout(IDLE_WAIT, async {
            loop {
                // Wakes on a turn's end, and on a switch of session.
                let idle = self.inner.idle.notified();
                {
                    let mut state = lock(&self.inner.state);
                    let session = state.pinned(pin).map(str::to_owned)?;
                    if !state.busy() {
                        state.guest_turn(id, framed);
                        return Some(session);
                    }
                }
                idle.await;
            }
        })
        .await;
        match waited {
            Ok(Some(session)) => Ok(session),
            Ok(None) => {
                bail!("the person switched to another ACP session since the guest asked; not sent")
            },
            Err(_) => bail!("the agent is still busy with another turn"),
        }
    }
}

tokio::task_local! {
    /// The pin of the guest request a route is handling: set around the
    /// whole route (`Target::scoped`), so the client's dialog asks about
    /// it in the session the delivery is bound to.
    static REQUEST: Pin;
}

/// Where approved guest prompts go, for `Sink::Acp`: the proxy, and for
/// one guest request, the session shared when it arrived.
#[derive(Clone)]
pub(crate) struct Target {
    proxy: Proxy,
    pin: Option<Pin>,
}

impl Target {
    pub(crate) fn new(proxy: Proxy) -> Self {
        Self { proxy, pin: None }
    }

    /// This target bound to the session shared now.
    pub(crate) fn for_request(&self) -> Self {
        Self {
            proxy: self.proxy.clone(),
            pin: self.proxy.pin(),
        }
    }

    /// Whether the pinned session is still the shared one, unswitched.
    pub(crate) fn current(&self) -> bool {
        self.pin.as_ref().is_some_and(|pin| self.proxy.current(pin))
    }

    /// Run a guest request's route with this target's pin known to the
    /// client's dialog ([`Proxy::request_pin`]).
    pub(crate) fn scoped(
        &self,
        route: impl Future<Output = ()> + Send + 'static,
    ) -> BoxFuture<'static, ()> {
        match self.pin.clone() {
            Some(pin) => Box::pin(REQUEST.scope(pin, route)),
            None => Box::pin(route),
        }
    }

    /// Deliver a guest prompt `Sink::deliver` framed.
    pub(crate) async fn deliver(&self, framed: &str) -> anyhow::Result<()> {
        self.proxy.guest_prompt(self.pin.as_ref(), framed).await
    }
}

/// `/duet ...` typed in the client: the session and what follows `/duet`.
/// Never from a prompt the client marks as another author's: Sheprd sends
/// a guest's allowed prompt with its `<sheprd guest="..." ...>` note, then
/// the guest's words, and those are not the person's command. The guest
/// cannot remove or forge the note: the client writes it.
fn duet_command(params: &Value) -> Option<(String, String)> {
    let prompt = serde_json::from_value::<PromptRequest>(params.clone()).ok()?;
    if prompt.prompt.iter().any(names_a_guest) {
        return None;
    }
    let text = prompt_text(&prompt.prompt);
    let rest = text.trim().strip_prefix('/')?.strip_prefix(COMMAND)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((prompt.session_id.0.to_string(), rest.trim().to_owned()))
}

/// Whether `block` is a client's context block whose opening tag names a
/// guest as the author of the words beside it: an attribute named `guest`
/// (Sheprd's `guest="NAME"`), or one whose value is `guest`
/// (`author="guest"`), however the tag is spaced, broken over lines or
/// quoted. When unsure, it is a guest's: the person can type the command
/// again on its own.
fn names_a_guest(block: &ContentBlock) -> bool {
    let ContentBlock::Text(text) = block else {
        return false;
    };
    let Some(tag) = text.text.trim_start().strip_prefix('<') else {
        return false;
    };
    tag_attributes(tag).iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("guest") || value.trim().eq_ignore_ascii_case("guest")
    })
}

/// The attributes of the opening tag `tag` starts (after its `<`), up to
/// its `>` or the end of the text: names, and values with their quotes,
/// single or double, taken off; a `>` inside quotes does not end it.
fn tag_attributes(tag: &str) -> Vec<(&str, &str)> {
    let ends_name = |c: char| c.is_whitespace() || matches!(c, '=' | '>' | '/');
    // The element's own name.
    let mut rest = tag.trim_start_matches(|c: char| !ends_name(c));
    let mut attributes = Vec::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() || rest.starts_with('>') {
            return attributes;
        }
        let end = rest.find(ends_name).unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        rest = after.trim_start();
        let Some(after) = rest.strip_prefix('=') else {
            if name.is_empty() {
                // A stray `=`-less mark: skip a character, never loop.
                rest = rest.get(1..).unwrap_or_default();
            }
            attributes.push((name, ""));
            continue;
        };
        rest = after.trim_start();
        let value = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let inner = &rest[1..];
                let end = inner.find(quote).unwrap_or(inner.len());
                rest = inner.get(end + 1..).unwrap_or_default();
                &inner[..end]
            },
            _ => {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                let (value, after) = rest.split_at(end);
                rest = after;
                value
            },
        };
        attributes.push((name, value));
    }
}

/// The agent's command list with `/duet` added, so the client offers it.
fn with_duet_command(value: &Value) -> Option<String> {
    let Message::Notification { method, params } = classify(value) else {
        return None;
    };
    if method != CLIENT_METHOD_NAMES.session_update
        || params["update"]["sessionUpdate"] != "available_commands_update"
    {
        return None;
    }
    let commands = params["update"]["availableCommands"].as_array()?;
    if commands.iter().any(|c| c["name"] == COMMAND) {
        return None;
    }
    let ours = AvailableCommand::new(COMMAND, command::DESCRIPTION);
    let mut changed = value.clone();
    let list = changed["params"]["update"]["availableCommands"].as_array_mut()?;
    list.push(serde_json::to_value(ours).ok()?);
    Some(changed.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn prompt(text: &str) -> Value {
        json!({ "sessionId": "s1", "prompt": [{ "type": "text", "text": text }] })
    }

    #[test]
    fn the_duet_command_is_recognised_whole() {
        assert_eq!(
            duet_command(&prompt("/duet")),
            Some(("s1".into(), String::new()))
        );
        assert_eq!(
            duet_command(&prompt("  /duet mode ask ")),
            Some(("s1".into(), "mode ask".into()))
        );
        assert_eq!(duet_command(&prompt("/duetx")), None);
        assert_eq!(duet_command(&prompt("run /duet")), None);
        let noted = json!({ "sessionId": "s1", "prompt": [
            { "type": "text", "text": "<sheprd>note</sheprd>" },
            { "type": "text", "text": "/duet guests" },
        ] });
        assert_eq!(duet_command(&noted), Some(("s1".into(), "guests".into())));
    }

    #[test]
    fn duet_joins_the_agents_commands_once() {
        let update = json!({ "jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s1",
            "update": { "sessionUpdate": "available_commands_update",
                        "availableCommands": [{ "name": "init", "description": "x" }] } } });
        let changed = with_duet_command(&update).unwrap_or_default();
        let changed: Value = serde_json::from_str(&changed).unwrap_or_default();
        let names = &changed["params"]["update"]["availableCommands"];
        assert_eq!(names[0]["name"], "init");
        assert_eq!(names[1]["name"], COMMAND);
        assert_eq!(with_duet_command(&changed), None);
        assert_eq!(
            with_duet_command(&json!({ "jsonrpc": "2.0", "method": "x" })),
            None
        );
    }
}
