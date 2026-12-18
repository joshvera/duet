//! The join link in a browser: the session, live and read-only.
//!
//! Each open viewer is a guest, named `web viewer`: the host is told it
//! joined, sees it in the guest list, and can kick it like any guest. It
//! only reads; it has no way to type.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use duet_protocol::guest::Guest;

use super::{
    html, snapshot,
    stream::{Step, Wakes, sse},
};
use crate::{
    AppState,
    client::Client,
    guest::{JoinError, Summary, authenticate},
    mcp::{admit, leave_guest},
    session::{SharedSession, lock},
};

pub(crate) const TEMPLATE: &str = include_str!("assets/viewer.html");

/// How web viewers are named among the guests.
const CLIENT: &str = "web viewer";

/// The viewer page; `instructions` is the markdown agents get, shown as
/// text for whoever wants to connect an agent instead.
pub(crate) fn page(summary: &Summary, instructions: &str) -> Response {
    if summary.locked {
        let body = super::fill(CLOSED, &[("label", &summary.label)]);
        return html(StatusCode::FORBIDDEN, body);
    }
    let recorded = if summary.recorded { RECORDED } else { "" };
    let body = super::fill(
        TEMPLATE,
        &[
            ("label", &summary.label),
            ("recorded", recorded),
            ("instructions", instructions),
        ],
    );
    html(StatusCode::OK, body)
}

/// What a viewer of a recorded share is told, above the screen's notes.
const RECORDED: &str = "The host records this session: what it shares, and what its guests do, \
                        this viewer joining included.";

const CLOSED: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>duet: closed</title><link rel=\"stylesheet\" href=\"/static/duet.css\"></head>\
<body><main><h1>{{label}}</h1><p>The host closed this share to new guests.</p></main></body></html>";

/// One open viewer: it leaves the guest list when the page goes away.
struct Watcher {
    session: SharedSession,
    guest: Guest,
    token: String,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        leave_guest(&self.session, self.guest.clone());
    }
}

pub(crate) async fn events(
    State(state): State<AppState>,
    client: Client,
    Path((session_id, token)): Path<(String, String)>,
) -> Response {
    // A viewer joins as its link's role: through the reviewer link, a
    // reviewer, in the reviewers' own slots. It reads only, either way.
    let (session, role) = match authenticate(&state, &session_id, &token) {
        Ok(joined) => joined,
        Err(status) => return status.into_response(),
    };
    let (feed, joined) = {
        let mut guard = lock(&session);
        let joined = admit(&mut guard, CLIENT, role, client, None);
        (guard.changes.feed(), joined)
    };
    let (guest, guest_token) = match joined {
        Ok((guest, token, _)) => (guest, token),
        Err(JoinError::Locked) => return StatusCode::FORBIDDEN.into_response(),
        Err(JoinError::Full) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(JoinError::Token) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let watcher = Watcher {
        session,
        guest,
        token: guest_token,
    };
    let wakes = Wakes {
        first: feed,
        second: None,
    };
    let mut response = sse(watcher, wakes, step).into_response();
    super::secure(response.headers_mut());
    response
}

fn step(watcher: &mut Watcher) -> Step {
    {
        let mut guard = lock(&watcher.session);
        if guard.is_expired() || guard.changes.ended() {
            return Step::End("The share ended.");
        }
        if guard.guests.touch(&watcher.token).is_none() {
            return Step::End("The host removed this viewer.");
        }
    }
    match serde_json::to_string(&snapshot(&watcher.session)) {
        Ok(json) => Step::State(json),
        Err(_) => Step::End("The relay could not draw the session."),
    }
}
