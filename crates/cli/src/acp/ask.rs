//! The ACP client's own permission dialog as a surface: duet asks the
//! person with `session/request_permission`, as the agent asks before a
//! tool runs, in the shared session.
//!
//! Every ACP client answers that request, so this surface asks whenever a
//! session is shared. The question is a tool call of its own (`duet-...`),
//! created first so any client can draw it, then marked done or failed
//! once answered. "No, refuse" is the first option: approving takes
//! picking "Let it through". Notes cannot be shown without writing into
//! the conversation, so this surface never counts as showing: auto mode
//! asks for every guest prompt here. Notes are kept for `/duet` instead.
//!
//! An answer faster than a person could give it (a client that approves
//! everything by itself) is not taken: the question is asked once more,
//! and a second fast answer stops this surface from asking.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{
    CLIENT_METHOD_NAMES, ContentBlock, PermissionOption, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SessionNotification, SessionUpdate, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use duet_protocol::visibility::Reach;
use futures_util::future::BoxFuture;
use serde_json::Value;

use super::{command, proxy::Proxy};
use crate::{
    elicit::{ANSWER_TIMEOUT, HUMAN_DELAY},
    host::Answer,
    surface::{Asked, Request, Surface},
};

const ALLOW: &str = "duet-allow";
const REFUSE: &str = "duet-refuse";

/// How many times a question is asked before fast answers mean the client
/// answers by itself.
const ATTEMPTS: usize = 2;

#[derive(Clone)]
pub(crate) struct ClientDialog {
    proxy: Proxy,
    timeout: Duration,
    human_delay: Duration,
    automatic: Arc<AtomicBool>,
}

impl ClientDialog {
    pub(crate) fn new(proxy: Proxy) -> Self {
        Self {
            proxy,
            timeout: ANSWER_TIMEOUT,
            human_delay: HUMAN_DELAY,
            automatic: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests(proxy: Proxy, timeout: Duration, human_delay: Duration) -> Self {
        Self {
            proxy,
            timeout,
            human_delay,
            automatic: Arc::default(),
        }
    }
}

impl Surface for ClientDialog {
    fn reach(&self) -> Reach {
        Reach {
            shows: false,
            asks: self.proxy.shared_session().is_some() && !self.automatic.load(Ordering::Relaxed),
        }
    }

    fn show(&self, text: &str) {
        self.proxy.note(text);
    }

    fn can_notify_privately(&self) -> bool {
        true
    }

    fn private_guest_note(&self, text: &str) -> bool {
        self.proxy.node_join(text);
        true
    }

    fn private_note(&self, text: &str) -> bool {
        // Read by the local /duet status command, outside the agent feed.
        self.proxy.private_note(text);
        true
    }

    fn ask(&self, asked: &Asked) -> BoxFuture<'static, Answer> {
        let (proxy, timeout, human_delay) = (self.proxy.clone(), self.timeout, self.human_delay);
        // The session the guest request is bound to (see `Target`); the
        // shared one now for a question outside a route.
        // (only a mode or code request, the host agent's grant of more
        // rights, or a handoff is asked outside a route: none is delivered
        // to the agent, so the shared session will do).
        let pin = Proxy::request_pin().or_else(|| match asked.request {
            Request::Mode(_)
            | Request::Code { .. }
            | Request::Grant { .. }
            | Request::Handoff(_) => proxy.pin(),
            Request::Input(_) => None,
        });
        let automatic = self.automatic.clone();
        // Clients may render tool call titles as Markdown.
        let message = asked.message().map(|m| command::markdown_escaped(&m));
        let allow = match asked.request {
            Request::Mode(_) => "Give the guest this mode",
            Request::Grant { .. } => "Give guests this",
            Request::Input(_) => "Let it through to the agent",
            Request::Handoff(_) => "Send it to the guest",
            Request::Code { .. } => "Let this guest read the code",
        };
        Box::pin(async move {
            let (Some(message), Some(pin)) = (message, pin) else {
                return Answer::Unavailable;
            };
            // The person switched sessions since the guest asked: it could
            // not be delivered, so it is not asked about either.
            if !proxy.current(&pin) {
                return Answer::Unavailable;
            }
            let session = pin.session().to_owned();
            for attempt in 1..=ATTEMPTS {
                let started = Instant::now();
                let Some((answer, card)) =
                    ask_once(&proxy, &session, &message, allow, timeout).await
                else {
                    return Answer::Unavailable;
                };
                // Whether it counts is decided first: the card then says
                // what duet did with the answer, not what the client sent.
                let counts = started.elapsed() >= human_delay;
                // An allow that came after a switch of session delivers
                // nothing: the card says so, never "allowed".
                let moved = counts && answer == Answer::Once && !proxy.current(&pin);
                let answer = if moved { Answer::Deny } else { answer };
                let (status, outcome) = match (counts, answer) {
                    _ if moved => (
                        ToolCallStatus::Failed,
                        "allowed, but you switched sessions since: not sent",
                    ),
                    (true, Answer::Once) => (ToolCallStatus::Completed, "allowed"),
                    (true, Answer::Unavailable) => {
                        (ToolCallStatus::Failed, "not answered, refused")
                    },
                    (true, Answer::Deny | Answer::Revoke) => (ToolCallStatus::Failed, "refused"),
                    (false, _) if attempt < ATTEMPTS => (
                        ToolCallStatus::Failed,
                        "answered too fast to be yours, asked again",
                    ),
                    (false, _) => (
                        ToolCallStatus::Failed,
                        "answered too fast to be yours, refused",
                    ),
                };
                card.mark(status, outcome).await;
                if counts {
                    return answer;
                }
            }
            tracing::debug!(
                "the ACP client answers duet's questions by itself; not asking it again"
            );
            automatic.store(true, Ordering::Relaxed);
            Answer::Unavailable
        })
    }
}

/// Show the question as a card and ask it; the answer and the card, or
/// nothing when it could not be asked.
async fn ask_once(
    proxy: &Proxy,
    session: &str,
    message: &str,
    allow: &str,
    timeout: Duration,
) -> Option<(Answer, Card)> {
    let client = proxy.client();
    let id = client.next_id();
    let call_id = id.as_str().unwrap_or("duet").to_owned();
    let content: Vec<ToolCallContent> = vec![ContentBlock::from(
        "From a guest of your shared session, not from you. Refuse unless you want your agent to \
         act on it.",
    )
    .into()];
    let call = ToolCall::new(call_id.clone(), message)
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .content(content.clone());
    let shown = update(session, SessionUpdate::ToolCall(call));
    let fields = ToolCallUpdateFields::new()
        .title(message.to_owned())
        .content(content);
    let options = vec![
        PermissionOption::new(REFUSE, "No, refuse", PermissionOptionKind::RejectOnce),
        PermissionOption::new(ALLOW, allow, PermissionOptionKind::AllowOnce),
    ];
    let request = RequestPermissionRequest::new(
        session.to_owned(),
        ToolCallUpdate::new(call_id.clone(), fields),
        options,
    );
    let (Some(shown), Ok(request)) = (shown, serde_json::to_value(request)) else {
        return None;
    };
    client
        .notify(CLIENT_METHOD_NAMES.session_update, shown)
        .await
        .ok()?;
    // Marked whatever happens next, dropped included.
    let card = Card {
        proxy: proxy.clone(),
        session: session.to_owned(),
        id: call_id,
        message: message.to_owned(),
        marked: false,
    };
    let method = CLIENT_METHOD_NAMES.session_request_permission;
    let reply = client.request(id, method, request, timeout).await;
    let answer = match reply {
        Ok(result) => answer(result),
        Err(error) => {
            tracing::debug!("no answer from the ACP client: {error}");
            Answer::Unavailable
        },
    };
    Some((answer, card))
}

/// A question's card in the client, marked with what came of it.
struct Card {
    proxy: Proxy,
    session: String,
    id: String,
    message: String,
    marked: bool,
}

/// How a card reads when its question was withdrawn: another surface (the
/// host page) answered first, or the share ended.
const WITHDRAWN: &str = "answered elsewhere: this card no longer counts";

impl Card {
    async fn mark(mut self, status: ToolCallStatus, outcome: &str) {
        self.marked = true;
        self.update(status, outcome).await;
    }

    fn update(&self, status: ToolCallStatus, outcome: &str) -> impl Future<Output = ()> + 'static {
        let fields = ToolCallUpdateFields::new()
            .status(status)
            .title(format!("{} ({outcome})", self.message));
        let done = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(self.id.clone(), fields));
        let done = update(&self.session, done);
        let proxy = self.proxy.clone();
        async move {
            if let Some(done) = done {
                let _ = proxy
                    .client()
                    .notify(CLIENT_METHOD_NAMES.session_update, done)
                    .await;
            }
        }
    }
}

/// A question dropped unanswered (the host page answered first) leaves no
/// card waiting in the client: ACP v1 cannot withdraw the request, so the
/// card says its answer no longer counts.
impl Drop for Card {
    fn drop(&mut self) {
        if self.marked {
            return;
        }
        let done = self.update(ToolCallStatus::Failed, WITHDRAWN);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(done);
        }
    }
}

fn update(session: &str, update: SessionUpdate) -> Option<Value> {
    serde_json::to_value(SessionNotification::new(session.to_owned(), update)).ok()
}

/// Only picking "Let it through" is a yes.
fn answer(result: Value) -> Answer {
    match serde_json::from_value::<RequestPermissionResponse>(result) {
        Ok(response) => match response.outcome {
            RequestPermissionOutcome::Selected(selected) if &*selected.option_id.0 == ALLOW => {
                Answer::Once
            },
            _ => Answer::Deny,
        },
        Err(_) => Answer::Deny,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_the_allow_option_is_a_yes() {
        let pick = |id: &str| json!({ "outcome": { "outcome": "selected", "optionId": id } });
        assert_eq!(answer(pick(ALLOW)), Answer::Once);
        assert_eq!(answer(pick(REFUSE)), Answer::Deny);
        assert_eq!(answer(pick("allow")), Answer::Deny);
        assert_eq!(
            answer(json!({ "outcome": { "outcome": "cancelled" } })),
            Answer::Deny
        );
        assert_eq!(answer(json!("yes")), Answer::Deny);
    }
}
