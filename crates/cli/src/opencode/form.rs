//! opencode's own dialog as a surface: duet asks the person with a form in
//! the shared opencode session, through opencode's local server
//! (`POST /api/session/<id>/form`). The TUI shows it in place of the prompt
//! box: the question, then "Let it through to your agent?" with No selected,
//! so a stray Enter refuses; letting it through takes choosing Yes. Esc
//! refuses too.
//!
//! opencode 2 also turns MCP elicitation into the same dialog, so the
//! generic `elicit` surface works there too. This one is preferred, being
//! clearer for the person:
//!
//! - it is bound to the shared session, not to whichever session opencode
//!   routes an MCP request to;
//! - it is taken back (`DELETE`) when the guest stops waiting (no answer in
//!   time, the share stopped), so no stale question is left that would
//!   deliver nothing;
//! - its title is the question alone, with no MCP boilerplate.
//!
//! It never shows notes: opencode 2's server has no route for the TUI's
//! toasts or prompt box (`tui.toast.show` and `tui.prompt.append` are
//! events only the TUI itself raises), so joins and leaves reach the person
//! through the other surfaces, and auto mode asks here for every prompt.

use std::time::Duration;

use duet_protocol::visibility::Reach;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::Opencode;
use crate::{
    elicit::ANSWER_TIMEOUT,
    host::Answer,
    surface::{Asked, Request, Surface},
};

/// How often an open form is checked for an answer.
const POLL: Duration = Duration::from_millis(400);

/// The field of the form that says yes or no.
const ALLOW: &str = "allow";

pub(crate) struct FormSurface {
    session: Opencode,
    /// Whether this opencode takes forms, checked once when sharing.
    forms: bool,
    timeout: Duration,
}

impl FormSurface {
    /// A surface for `session`, if its opencode takes forms.
    pub(crate) async fn new(session: Opencode) -> Self {
        let forms = session.forms().await.is_ok();
        Self {
            session,
            forms,
            timeout: ANSWER_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_timeout(session: Opencode, timeout: Duration) -> Self {
        Self {
            session,
            forms: true,
            timeout,
        }
    }
}

impl Surface for FormSurface {
    fn reach(&self) -> Reach {
        Reach {
            shows: false,
            asks: self.forms,
        }
    }

    fn show(&self, text: &str) {
        tracing::debug!(%text, "opencode shows no notes from other processes");
    }

    fn ask(&self, asked: &Asked) -> BoxFuture<'static, Answer> {
        let (session, timeout) = (self.session.clone(), self.timeout);
        let message = asked.message();
        let field = field(&asked.request);
        Box::pin(async move {
            let Some(message) = message else {
                return Answer::Unavailable;
            };
            let id = match session.open_form(&form(&message, field)).await {
                Ok(id) => id,
                Err(error) => {
                    tracing::debug!(%error, "opencode refused the form");
                    return Answer::Unavailable;
                },
            };
            // Taken back however this ends: answered, timed out, or dropped.
            let _open = Withdraw {
                session: session.clone(),
                id: id.clone(),
            };
            tokio::time::timeout(timeout, wait(&session, &id))
                .await
                .unwrap_or(Answer::Unavailable)
        })
    }
}

/// What the yes or no field asks, by what a yes does.
fn field(request: &Request) -> &'static str {
    match request {
        Request::Grant { .. } => "Allow this change? A guest may have suggested it.",
        Request::Handoff(_) => "Send it to the guest? Nothing leaves on a no.",
        Request::Code { .. } => {
            "Let this guest read the code, read-only, until the share ends? It comes from a \
             guest of your shared session, not from you."
        },
        Request::Input(_) | Request::Mode(_) => {
            "Let it through to your agent? It comes from a guest of your shared session, not \
             from you."
        },
    }
}

/// The form: the whole question as its title, and one yes or no field
/// with no selected, so Enter alone refuses.
fn form(message: &str, field: &str) -> Value {
    json!({
        "title": message,
        "metadata": { "source": "duet" },
        "fields": [{
            "key": ALLOW,
            "type": "boolean",
            "title": field,
            "default": false,
        }],
    })
}

async fn wait(session: &Opencode, id: &str) -> Answer {
    let mut interval = tokio::time::interval(POLL);
    loop {
        interval.tick().await;
        match session.form_state(id).await {
            Ok(state) => {
                if let Some(answer) = answer(&state) {
                    return answer;
                }
            },
            // The form is gone, or opencode is: nobody can answer it.
            Err(error) => {
                tracing::debug!(%error, "lost the opencode form");
                return Answer::Unavailable;
            },
        }
    }
}

/// What a form's `state` says, or `None` while it waits. Only an explicit
/// yes lets input through; No and Esc (cancelled) are a no.
fn answer(state: &Value) -> Option<Answer> {
    match state["status"].as_str() {
        Some("pending") => None,
        Some("answered") if state["answer"][ALLOW] == true => Some(Answer::Once),
        Some("answered" | "cancelled") => Some(Answer::Deny),
        _ => Some(Answer::Unavailable),
    }
}

/// Deletes the form when dropped; harmless once it is answered.
struct Withdraw {
    session: Opencode,
    id: String,
}

impl Drop for Withdraw {
    fn drop(&mut self) {
        let (session, id) = (self.session.clone(), std::mem::take(&mut self.id));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { session.close_form(&id).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::{Path, State},
        http::StatusCode,
        routing::{get, post},
    };
    use duet_protocol::{Input, Mode};

    use super::*;

    fn bob_asks(text: &str) -> Asked {
        Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Input(Input::Prompt { text: text.into() }),
        }
    }

    #[test]
    fn only_an_explicit_yes_lets_it_through() {
        let cases = [
            (json!({ "status": "pending" }), None),
            (
                json!({ "status": "answered", "answer": { "allow": true } }),
                Some(Answer::Once),
            ),
            (
                json!({ "status": "answered", "answer": { "allow": false } }),
                Some(Answer::Deny),
            ),
            (
                json!({ "status": "answered", "answer": { "allow": "true" } }),
                Some(Answer::Deny),
            ),
            (
                json!({ "status": "answered", "answer": {} }),
                Some(Answer::Deny),
            ),
            (json!({ "status": "cancelled" }), Some(Answer::Deny)),
            (json!({ "status": "lost" }), Some(Answer::Unavailable)),
        ];
        for (state, expected) in cases {
            assert_eq!(answer(&state), expected, "{state}");
        }
    }

    #[test]
    fn the_form_asks_the_whole_question_with_no_selected() {
        let message = bob_asks("run the tests\n").message().unwrap_or_default();
        let form = form(&message, field(&bob_asks("x").request));
        assert_eq!(
            form["title"],
            "guest Bob (codex, g2) via duet asks: run the tests\\n"
        );
        assert_eq!(form["fields"][0]["key"], ALLOW);
        assert_eq!(form["fields"][0]["type"], "boolean");
        assert_eq!(form["fields"][0]["default"], false);
        // Enter on the form as it opens answers its default: a refusal.
        let untouched = json!({
            "status": "answered",
            "answer": { ALLOW: form["fields"][0]["default"] },
        });
        assert_eq!(answer(&untouched), Some(Answer::Deny));
    }

    /// A fake opencode server: forms it was given, deleted ids, and the
    /// state it reports for every form.
    #[derive(Clone, Default)]
    struct Fake {
        created: Arc<Mutex<Vec<Value>>>,
        deleted: Arc<Mutex<Vec<String>>>,
        state: Arc<Mutex<Value>>,
    }

    async fn serve(fake: Fake) -> anyhow::Result<Opencode> {
        async fn create(State(fake): State<Fake>, Json(form): Json<Value>) -> Json<Value> {
            if let Ok(mut created) = fake.created.lock() {
                created.push(form);
            }
            Json(json!({ "data": { "id": "frm_1" } }))
        }
        async fn state(State(fake): State<Fake>) -> Json<Value> {
            let state = fake.state.lock().map(|s| s.clone()).unwrap_or_default();
            Json(json!({ "data": { "id": "frm_1", "state": state } }))
        }
        async fn delete(
            State(fake): State<Fake>,
            Path((_, id)): Path<(String, String)>,
        ) -> StatusCode {
            if let Ok(mut deleted) = fake.deleted.lock() {
                deleted.push(id);
            }
            StatusCode::NO_CONTENT
        }
        let app = Router::new()
            .route("/api/session/{session}/form", post(create))
            .route(
                "/api/session/{session}/form/{id}",
                get(state).delete(delete),
            )
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        Opencode::at(&url, "ses_1")
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn a_yes_in_opencode_lets_it_through() -> anyhow::Result<()> {
        let fake = Fake::default();
        *fake.state.lock().map_err(|_| anyhow::anyhow!("poisoned"))? =
            json!({ "status": "answered", "answer": { "allow": true } });
        let surface = FormSurface::with_timeout(serve(fake.clone()).await?, Duration::from_secs(5));
        assert_eq!(
            surface.reach(),
            Reach {
                shows: false,
                asks: true
            }
        );
        assert_eq!(surface.ask(&bob_asks("run the tests")).await, Answer::Once);
        let created = fake.created.lock().map(|c| c.clone()).unwrap_or_default();
        assert_eq!(
            created[0]["title"],
            "guest Bob (codex, g2) via duet asks: run the tests"
        );
        // Mode requests are asked the same way.
        let mode = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Mode(Mode::Auto),
        };
        assert_eq!(surface.ask(&mode).await, Answer::Once);
        Ok(())
    }

    #[tokio::test]
    async fn no_answer_in_time_takes_the_question_back() -> anyhow::Result<()> {
        let fake = Fake::default();
        *fake.state.lock().map_err(|_| anyhow::anyhow!("poisoned"))? =
            json!({ "status": "pending" });
        let surface =
            FormSurface::with_timeout(serve(fake.clone()).await?, Duration::from_millis(600));
        assert_eq!(surface.ask(&bob_asks("hi")).await, Answer::Unavailable);
        settle().await;
        let deleted = fake.deleted.lock().map(|d| d.clone()).unwrap_or_default();
        assert_eq!(deleted, ["frm_1"]);
        Ok(())
    }

    #[tokio::test]
    async fn too_long_or_no_opencode_means_unavailable() -> anyhow::Result<()> {
        let fake = Fake::default();
        let surface = FormSurface::with_timeout(serve(fake.clone()).await?, Duration::from_secs(5));
        let long = bob_asks(&"a".repeat(400));
        assert_eq!(surface.ask(&long).await, Answer::Unavailable);
        assert!(fake.created.lock().map(|c| c.is_empty()).unwrap_or(false));
        // Nothing listens there.
        let gone = FormSurface::with_timeout(
            Opencode::at("http://127.0.0.1:9", "ses_1")?,
            Duration::from_secs(5),
        );
        assert_eq!(gone.ask(&bob_asks("hi")).await, Answer::Unavailable);
        let probed = FormSurface::new(Opencode::at("http://127.0.0.1:9", "ses_1")?).await;
        assert!(!probed.reach().asks, "no forms without a server");
        Ok(())
    }

    /// Each question's field says what a yes does: a code question lets a
    /// guest read, it sends nothing to the agent.
    #[test]
    fn a_code_question_asks_about_reading_the_code() {
        let code = field(&Request::Code {
            repo: "duet".into(),
        });
        assert!(code.starts_with("Let this guest read the code"), "{code}");
        assert_ne!(code, field(&bob_asks("x").request));
    }
}
