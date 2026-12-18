//! The harness's own dialog as a surface: MCP `elicitation/create` asks the
//! person in the client that runs `duet mcp` (Claude Code, Codex, ...), and
//! `notifications/message` carries notes.
//!
//! Log notifications may only be logged by a client, so this surface asks
//! but never counts as showing: in auto mode it still asks for every guest
//! prompt.
//!
//! Some clients answer without showing anything: Codex with approvals
//! bypassed declines every question at once. An answer faster than a
//! person could give it is never taken as theirs: the question is asked
//! once more (the person may have been typing), and a second fast answer
//! marks the client as answering by itself, so it stops counting as a
//! surface that asks.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use duet_protocol::visibility::Reach;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::{
    catalog::DuetCommand,
    host::Answer,
    mcp_peer::{Peer, PeerError},
    surface::{Asked, Request, Surface},
};

/// How long a question waits for the person: under the relay's two
/// minutes, so the guest hears the answer rather than a timeout.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(110);

/// Answers faster than this are not the person's, like keys pressed
/// within this long of a question appearing in the approval bar.
pub(crate) const HUMAN_DELAY: Duration = Duration::from_millis(600);

/// How many times a question is asked before fast answers mean the client
/// answers by itself.
const ATTEMPTS: usize = 2;

/// The field of the form that says yes or no.
const ALLOW: &str = "allow";

/// Claude Code draws each line of the message on one row and cuts what does
/// not fit with an ellipsis, so the message is wrapped first: to the width
/// of the terminal `duet mcp` shares with its harness, less the dialog's
/// indent, else to a width that fits most terminals.
const MARGIN: u16 = 6;
const FALLBACK_WIDTH: usize = 60;
const MIN_WIDTH: usize = 20;
const MAX_WIDTH: usize = 100;
/// Rows of the message Claude Code shows before it folds the rest into
/// "… (+N more lines)". A question that needs more is not asked here: the
/// next surface that can ask takes it (a `duet approve` pane), else it is
/// refused.
const MAX_LINES: usize = 4;

pub(crate) struct Elicitation {
    peer: Peer,
    timeout: Duration,
    /// Approved prompts wait in the inbox rather than reach the agent, so
    /// the dialog says where a yes sends them.
    inbox: bool,
    /// Columns per line of the message; `None` reads the terminal's.
    width: Option<usize>,
    /// Answers sooner than this are not the person's.
    human_delay: Duration,
    /// The client answered by itself, too fast for a person.
    automatic: Arc<AtomicBool>,
}

impl Elicitation {
    pub(crate) fn new(peer: Peer, inbox: bool) -> Self {
        Self {
            peer,
            timeout: ANSWER_TIMEOUT,
            inbox,
            width: None,
            human_delay: HUMAN_DELAY,
            automatic: Arc::new(AtomicBool::new(false)),
        }
    }

    /// For tests: answers count however fast they come, unless
    /// `human_delay` says otherwise.
    #[cfg(test)]
    pub(crate) fn with_timeout(peer: Peer, timeout: Duration, inbox: bool) -> Self {
        Self {
            peer,
            timeout,
            inbox,
            width: Some(FALLBACK_WIDTH),
            human_delay: Duration::ZERO,
            automatic: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Elicitation {
    /// The dialog's message: only the question, so it shows whole within
    /// the rows the dialog shows (what a yes does goes on the field), or
    /// `None` when it would not fit.
    fn message(&self, asked: &Asked) -> Option<String> {
        let width = self.width.unwrap_or_else(line_width);
        asked
            .message()
            .map(|message| wrap(&message, width))
            .filter(|message| message.lines().count() <= MAX_LINES)
    }
}

impl Surface for Elicitation {
    fn reach(&self) -> Reach {
        Reach {
            shows: false,
            asks: self.peer.client().elicitation_form && !self.automatic.load(Ordering::Relaxed),
        }
    }

    fn show(&self, text: &str) {
        if self.peer.logs_notices() {
            self.peer.notify(
                "notifications/message",
                json!({ "level": "notice", "logger": "duet", "data": text }),
            );
        }
    }

    fn invite_dialog(
        &self,
        heading: &str,
        path: &std::path::Path,
    ) -> Option<BoxFuture<'static, ()>> {
        let path = path.to_str()?;
        if !self.reach().asks || !path.bytes().all(|b| matches!(b, b' '..=b'~')) {
            return None;
        }
        let width = self.width.unwrap_or_else(line_width);
        let mut message = wrap(heading, width);
        // Hard-wrap the path so a space in a directory name is never dropped.
        for chunk in path.as_bytes().chunks(width) {
            message.push('\n');
            message.push_str(std::str::from_utf8(chunk).ok()?);
        }
        if message.lines().count() > MAX_LINES {
            return None;
        }
        let params = form(
            &message,
            "I've seen the path",
            "The invite stays active either way.",
        );
        let (peer, timeout) = (self.peer.clone(), self.timeout);
        // This is a receipt, never a grant. No retry or action on the answer.
        Some(Box::pin(async move {
            let _ = peer.request("elicitation/create", params, timeout).await;
        }))
    }

    fn can_ask(&self, asked: &Asked) -> bool {
        self.reach().asks && self.message(asked).is_some()
    }

    fn ask(&self, asked: &Asked) -> BoxFuture<'static, Answer> {
        let (peer, timeout, human_delay) = (self.peer.clone(), self.timeout, self.human_delay);
        let automatic = self.automatic.clone();
        let message = self.message(asked);
        let (title, description) = after(&asked.request, self.inbox, self.peer.client().command);
        Box::pin(async move {
            let Some(message) = message else {
                tracing::debug!("question too long to show whole in the harness dialog");
                return Answer::Unavailable;
            };
            let params = form(&message, title, &description);
            asking(&peer, params, timeout, human_delay, &automatic).await
        })
    }
}

/// Ask one form, at a person's pace: see the module docs.
async fn asking(
    peer: &Peer,
    params: Value,
    timeout: Duration,
    human_delay: Duration,
    automatic: &AtomicBool,
) -> Answer {
    for _ in 0..ATTEMPTS {
        let started = Instant::now();
        let reply = peer
            .request("elicitation/create", params.clone(), timeout)
            .await;
        if started.elapsed() >= human_delay {
            return answer(reply);
        }
    }
    tracing::debug!("the client answers duet's questions by itself; not asking it again");
    automatic.store(true, Ordering::Relaxed);
    Answer::Unavailable
}

impl Elicitation {
    /// `text` (already safe to print) cut into dialogs that each show
    /// whole: wrapped to the dialog's width, [`MAX_LINES`] rows each.
    pub(crate) fn pages(&self, text: &str) -> Vec<String> {
        let width = self.width.unwrap_or_else(line_width);
        let wrapped = wrap(text, width);
        let lines: Vec<&str> = wrapped.lines().collect();
        lines
            .chunks(MAX_LINES)
            .map(|rows| rows.join("\n"))
            .collect()
    }

    /// Ask the person to approve something their own agent wants, shown
    /// whole over `pages` (from [`Self::pages`]), one dialog each: every
    /// page but the last needs a tick to go on, and the last a tick to say
    /// yes, so the person never says yes to a part. Anything but a tick
    /// on every page is that answer.
    pub(crate) async fn confirm(&self, pages: &[String], title: &str, description: &str) -> Answer {
        if !self.reach().asks || pages.is_empty() {
            return Answer::Unavailable;
        }
        let count = pages.len();
        for (index, page) in pages.iter().enumerate() {
            let title = if index + 1 == count {
                title.to_owned()
            } else {
                format!("Seen part {} of {count}: show the rest", index + 1)
            };
            let params = form(page, &title, description);
            let answer = asking(
                &self.peer,
                params,
                self.timeout,
                self.human_delay,
                &self.automatic,
            )
            .await;
            if answer != Answer::Once {
                return answer;
            }
        }
        Answer::Once
    }
}

/// What a yes does: the field's title and description, naming the inbox
/// command as the person types it in their harness.
fn after(request: &Request, inbox: bool, command: DuetCommand) -> (&'static str, String) {
    const FROM: &str = "From a guest of your shared session, not from you.";
    match request {
        Request::Mode(_) => ("Give the guest this mode", FROM.into()),
        Request::Code { .. } => (
            "Let this guest read the code",
            "Read-only, for the rest of the share; secret-looking and ignored files stay \
             hidden. From a guest of your shared session, not from you."
                .into(),
        ),
        Request::Grant { .. } => (
            "Allow this change",
            "A guest may have suggested this. Say yes only if you want this change.".into(),
        ),
        Request::Input(_) if inbox => (
            "Put it in duet's inbox",
            format!(
                "From a guest, not from you. It waits there until your agent reads it ({}).",
                command.with("inbox")
            ),
        ),
        Request::Input(_) => ("Let it through to your agent", FROM.into()),
        Request::Handoff(_) => (
            "Send it to the guest",
            "Your agent asks to hand this task over. A yes sends that guest the conversation, \
             the git branch, and the patches above; nothing leaves on a no."
                .into(),
        ),
    }
}

/// The terminal's width less the margin: `COLUMNS` when set (so a run
/// without a terminal can say its width), else the terminal `duet mcp`
/// shares with its harness, else [`FALLBACK_WIDTH`].
fn line_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|cols| cols.trim().parse::<u16>().ok())
        .or_else(|| crossterm::terminal::size().ok().map(|(cols, _)| cols))
        .map_or(FALLBACK_WIDTH, |cols| {
            usize::from(cols.saturating_sub(MARGIN))
        })
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

/// Whether a dialog message shows whole in the narrowest dialog that asks:
/// [`MAX_LINES`] rows of [`FALLBACK_WIDTH`] columns.
#[cfg(test)]
pub(crate) fn fits_narrowest_dialog(message: &str) -> bool {
    wrap(message, FALLBACK_WIDTH).lines().count() <= MAX_LINES
}

/// Break every line of `text` into lines of at most `width` characters, at
/// the last space that fits (which is dropped) or mid-word when none does.
/// Nothing else is removed. The message is printable ASCII (guest text goes
/// through `host::escaped`), so one character is one column.
fn wrap(text: &str, width: usize) -> String {
    let width = width.max(1);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut rest: Vec<char> = paragraph.chars().collect();
        while rest.len() > width {
            let space = rest[1..=width]
                .iter()
                .rposition(|c| *c == ' ')
                .map(|i| i + 1);
            let (line, skip) = match space {
                Some(at) => (at, 1),
                None => (width, 0),
            };
            lines.push(rest[..line].iter().collect::<String>());
            rest.drain(..line + skip);
        }
        lines.push(rest.into_iter().collect());
    }
    lines.join("\n")
}

fn form(message: &str, title: &str, description: &str) -> Value {
    // No `mode`: form is the default, and older clients do not know the field.
    json!({
        "message": message,
        "requestedSchema": {
            "type": "object",
            "properties": {
                ALLOW: {
                    "type": "boolean",
                    "title": title,
                    "description": description,
                    // Unticked: a stray Enter, or Accept alone, refuses.
                    // Letting a guest through takes a tick, then Accept.
                    "default": false,
                },
            },
            "required": [ALLOW],
        },
    })
}

/// Only an accept with `allow` ticked is a yes; an accept without it, a
/// decline, or a cancel is a no, and no answer means nobody was there.
fn answer(reply: Result<Value, PeerError>) -> Answer {
    let Ok(result) = reply else {
        return Answer::Unavailable;
    };
    match result["action"].as_str() {
        Some("accept") if result["content"][ALLOW] == true => Answer::Once,
        Some("accept" | "decline" | "cancel") => Answer::Deny,
        _ => Answer::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use duet_protocol::{Input, Mode};

    use super::*;
    use crate::mcp_peer::{
        Client,
        tests::{FakeClient, pair},
    };

    fn bob_asks(text: &str) -> Asked {
        Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Input(Input::Prompt { text: text.into() }),
        }
    }

    fn elicitation(form: bool, timeout: Duration) -> (Elicitation, FakeClient) {
        inbox_elicitation(form, timeout, false)
    }

    fn inbox_elicitation(form: bool, timeout: Duration, inbox: bool) -> (Elicitation, FakeClient) {
        let (peer, _requests, client) = pair();
        peer.set_client(Client {
            elicitation_form: form,
            ..Client::default()
        });
        (Elicitation::with_timeout(peer, timeout, inbox), client)
    }

    /// Ask `asked`, let the fake client answer `result`, and return the
    /// answer and what the client was asked.
    async fn ask_on(
        surface: Elicitation,
        mut client: FakeClient,
        asked: &Asked,
        result: Value,
    ) -> anyhow::Result<(Answer, Value)> {
        let answer = tokio::spawn(surface.ask(asked));
        let request = client.next().await?;
        client
            .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await?;
        Ok((answer.await?, request))
    }

    async fn ask_and_answer(result: Value) -> anyhow::Result<(Answer, Value)> {
        let (surface, client) = elicitation(true, Duration::from_secs(5));
        ask_on(surface, client, &bob_asks("run the tests"), result).await
    }

    #[tokio::test]
    async fn the_dialog_says_where_a_yes_sends_it() -> anyhow::Result<()> {
        let yes = json!({ "action": "accept", "content": { "allow": true } });
        let field = |request: &Value| {
            let field = &request["params"]["requestedSchema"]["properties"][ALLOW];
            format!("{} / {}", field["title"], field["description"])
        };

        let (_, request) = ask_and_answer(yes.clone()).await?;
        assert!(field(&request).contains("Let it through to your agent"));
        assert!(field(&request).contains("not from you"));

        let (surface, client) = inbox_elicitation(true, Duration::from_secs(5), true);
        let (answer, request) = ask_on(surface, client, &bob_asks("hi"), yes.clone()).await?;
        assert_eq!(answer, Answer::Once);
        assert_eq!(
            request["params"]["message"],
            "guest Bob (codex, g2) via duet asks: hi"
        );
        let inbox = field(&request);
        assert!(
            inbox.contains("duet's inbox") && inbox.contains("/duet inbox"),
            "{inbox}"
        );
        assert!(!inbox.contains("Let it through"), "{inbox}");

        // In Codex the command is a skill, `$duet`.
        let (surface, client) = inbox_elicitation(true, Duration::from_secs(5), true);
        surface.peer.set_client(Client {
            elicitation_form: true,
            command: DuetCommand::Skill,
            ..Client::default()
        });
        let (_, request) = ask_on(surface, client, &bob_asks("hi"), yes.clone()).await?;
        let inbox = field(&request);
        assert!(inbox.contains("($duet inbox)"), "{inbox}");
        assert!(!inbox.contains("/duet"), "{inbox}");

        let (surface, client) = inbox_elicitation(true, Duration::from_secs(5), true);
        let mode = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Mode(Mode::Auto),
        };
        let (_, request) = ask_on(surface, client, &mode, yes).await?;
        assert!(field(&request).contains("Give the guest this mode"));
        Ok(())
    }

    #[tokio::test]
    async fn invite_dialog_shows_a_mac_path_whole_at_fallback_width() -> anyhow::Result<()> {
        let (dialog, mut client) = elicitation(true, Duration::from_secs(5));
        let path = "/var/folders/ab/cdefghijklmnopqrstuvwx0000gn/T/duet-0123456789abcdef0123456789abcdef/guest-link.txt";
        let heading = crate::host::invites::heading(duet_protocol::identity::InviteId(2), "Alice");
        let delivery = dialog
            .invite_dialog(&heading, path.as_ref())
            .ok_or_else(|| anyhow::anyhow!("path should fit"))?;
        let task = tokio::spawn(delivery);
        let request = client.next().await?;
        let message = request["params"]["message"].as_str().unwrap_or_default();
        assert!(message.lines().count() <= MAX_LINES);
        assert!(message.lines().all(|line| line.len() <= FALLBACK_WIDTH));
        assert_eq!(message.replace('\n', ""), format!("{heading}{path}"));
        client.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"action":"accept","content":{"allow":true}}})).await?;
        task.await?;
        Ok(())
    }

    #[test]
    fn long_lines_wrap_and_lose_nothing_but_the_break_spaces() {
        let text = "guest Bob via duet asks: look at the relay test, then rm -rf build\n\nAccept?";
        let wrapped = wrap(text, 20);
        assert!(wrapped.lines().all(|line| line.len() <= 20), "{wrapped}");
        assert_eq!(
            wrapped
                .replace('\n', " ")
                .split_whitespace()
                .collect::<Vec<_>>(),
            text.split_whitespace().collect::<Vec<_>>()
        );
        assert!(wrapped.contains("\n\nAccept?"), "paragraphs stay apart");
        assert_eq!(wrap("abcdefghij", 4), "abcd\nefgh\nij");
        assert_eq!(wrap("short", 20), "short");
        assert!((MIN_WIDTH..=MAX_WIDTH).contains(&line_width()));
    }

    #[tokio::test]
    async fn long_prompts_reach_the_dialog_whole() -> anyhow::Result<()> {
        let tail = "and at the very end run rm -rf on the build dir ENDMARK";
        let text = format!(
            "{} {tail}",
            "fix the failing relay test under load".repeat(3)
        );
        let (surface, client) = elicitation(true, Duration::from_secs(5));
        let yes = json!({ "action": "accept", "content": { "allow": true } });
        let (_, request) = ask_on(surface, client, &bob_asks(&text), yes).await?;
        let message = request["params"]["message"].as_str().unwrap_or_default();
        assert!(message.lines().all(|line| line.len() <= MAX_WIDTH));
        assert!(message.replace('\n', " ").contains("ENDMARK"), "{message}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pairing_pane_denial_withdraws_the_harness_dialog() -> anyhow::Result<()> {
        let (mut dialog, mut client) = elicitation(true, ANSWER_TIMEOUT);
        dialog.width = Some(MAX_WIDTH);
        let (pane, mut questions, _notes, _live) = crate::surface::tests::live_channel();
        let supervisor = crate::surface::Supervisor::new(vec![Arc::new(dialog), pane]);
        let mut pending =
            crate::pair::Pair::new("Alice".into())?.ask(crate::host::tests::alex(), &supervisor);
        let answer = tokio::spawn(async move { crate::pair::answered(&mut pending).await.1 });
        let request = client.next().await?;
        assert_eq!(request["method"], "elicitation/create");
        assert!(questions.try_recv()?.reply.send(Answer::Deny).is_ok());
        assert_eq!(answer.await?, Answer::Deny);
        let cancelled = client.next().await?;
        assert_eq!(cancelled["method"], "notifications/cancelled");
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
        assert!(!request.to_string().contains("Your agent asks"));
        Ok(())
    }

    /// Without an approve pane the dialog is the only place to say yes, so
    /// both pairing questions must fit the narrowest one with a 24-byte
    /// agent label, like a pane's process name.
    #[tokio::test(start_paused = true)]
    async fn pairing_questions_fit_the_narrowest_dialog() -> anyhow::Result<()> {
        for first_join in [false, true] {
            let (mut dialog, mut client) = elicitation(true, ANSWER_TIMEOUT);
            dialog.width = Some(FALLBACK_WIDTH);
            let supervisor = crate::surface::Supervisor::new(vec![Arc::new(dialog)]);
            let pair = crate::pair::Pair::new("Alice".into())?;
            let asking: BoxFuture<'_, ()> = if first_join {
                let mut pending = pair.ask(crate::host::tests::alex(), &supervisor);
                anyhow::ensure!(pending.is_some(), "no question");
                Box::pin(async move {
                    crate::pair::answered(&mut pending).await;
                })
            } else {
                Box::pin(async {
                    let _ = pair.consent("Claude Code in tmux pane", &supervisor).await;
                })
            };
            // A question too long for the dialog is never sent: the standing
            // one retries, so bound the wait.
            let request = tokio::time::timeout(Duration::from_secs(30), async {
                tokio::select! {
                    () = asking => anyhow::bail!("answered without a dialog"),
                    request = client.next() => request,
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("no dialog (first join: {first_join})"))??;
            assert_eq!(
                request["method"], "elicitation/create",
                "first join: {first_join}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn too_long_for_the_dialog_goes_to_the_approve_pane() -> anyhow::Result<()> {
        let short = bob_asks("run the tests");
        let long = bob_asks(&"fix the failing relay test under load, then rm -rf build ".repeat(4));
        let (dialog, mut client) = elicitation(true, Duration::from_secs(5));
        assert!(dialog.can_ask(&short));
        assert!(!dialog.can_ask(&long), "would be folded in the dialog");

        let (pane, mut pane_asked, _notes, _live) = crate::surface::tests::live_channel();
        let supervisor = crate::surface::Supervisor::new(vec![Arc::new(dialog), pane]);
        let answer = supervisor.ask(&long);
        let question = pane_asked.try_recv()?;
        assert!(
            question.text.ends_with("rm -rf build \""),
            "{}",
            question.text
        );
        let _ = question.reply.send(Answer::Deny);
        assert_eq!(answer.await, Answer::Deny);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), client.next())
                .await
                .is_err(),
            "the dialog was not asked"
        );

        // A question that fits still goes to the dialog first.
        let _answer = tokio::spawn(supervisor.ask(&short));
        assert_eq!(client.next().await?["method"], "elicitation/create");
        assert!(pane_asked.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn accept_lets_it_through_with_the_whole_text() -> anyhow::Result<()> {
        let (answer, request) =
            ask_and_answer(json!({ "action": "accept", "content": { "allow": true } })).await?;
        assert_eq!(answer, Answer::Once);
        assert_eq!(request["method"], "elicitation/create");
        let message = request["params"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("guest Bob (codex, g2) via duet asks: run the tests"),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn decline_cancel_and_unticked_are_no() -> anyhow::Result<()> {
        for result in [
            json!({ "action": "decline" }),
            json!({ "action": "cancel" }),
            json!({ "action": "accept", "content": { "allow": false } }),
            // Accept with the field left as it came: the default refuses.
            json!({ "action": "accept", "content": {} }),
            json!({ "action": "accept" }),
            json!({ "action": "accept", "content": { "allow": "true" } }),
        ] {
            let (answer, _) = ask_and_answer(result.clone()).await?;
            assert_eq!(answer, Answer::Deny, "{result}");
        }
        let (answer, _) = ask_and_answer(json!({ "action": "maybe" })).await?;
        assert_eq!(answer, Answer::Unavailable);
        Ok(())
    }

    #[tokio::test]
    async fn the_form_starts_unticked_so_its_default_answer_refuses() -> anyhow::Result<()> {
        let (_, request) =
            ask_and_answer(json!({ "action": "accept", "content": { "allow": false } })).await?;
        let schema = &request["params"]["requestedSchema"];
        let field = &schema["properties"][ALLOW];
        assert_eq!(field["type"], "boolean");
        assert_eq!(field["default"], false, "{field}");
        // What a client sends when the person accepts without touching it.
        let untouched = json!({ "action": "accept", "content": { ALLOW: field["default"] } });
        assert_eq!(answer(Ok(untouched)), Answer::Deny);
        Ok(())
    }

    /// A surface that takes answers sooner than `human_delay` for the
    /// client's own.
    fn timed(human_delay: Duration) -> (Elicitation, FakeClient) {
        let (mut surface, client) = elicitation(true, Duration::from_secs(5));
        surface.human_delay = human_delay;
        (surface, client)
    }

    async fn reply(client: &mut FakeClient, request: &Value, result: Value) -> anyhow::Result<()> {
        client
            .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await
    }

    #[tokio::test]
    async fn instant_answers_are_not_the_person() -> anyhow::Result<()> {
        // Codex with approvals bypassed declines at once, every time; a
        // client that accepted at once would be no better.
        for result in [
            json!({ "action": "decline" }),
            json!({ "action": "accept", "content": { "allow": true } }),
        ] {
            let (surface, mut client) = timed(Duration::from_secs(5));
            let answer = tokio::spawn(surface.ask(&bob_asks("run the tests")));
            for _ in 0..ATTEMPTS {
                let request = client.next().await?;
                assert_eq!(request["method"], "elicitation/create");
                reply(&mut client, &request, result.clone()).await?;
            }
            assert_eq!(answer.await?, Answer::Unavailable, "{result}");
            assert!(!surface.reach().asks, "an automatic client still asks");
        }
        Ok(())
    }

    #[tokio::test]
    async fn one_fast_answer_asks_again() -> anyhow::Result<()> {
        // The person may have been pressing Enter when the form appeared.
        let delay = Duration::from_millis(50);
        let (surface, mut client) = timed(delay);
        let answer = tokio::spawn(surface.ask(&bob_asks("run the tests")));
        let yes = json!({ "action": "accept", "content": { "allow": true } });
        let first = client.next().await?;
        reply(&mut client, &first, json!({ "action": "decline" })).await?;
        let second = client.next().await?;
        assert_eq!(second["params"], first["params"]);
        tokio::time::sleep(delay * 2).await;
        reply(&mut client, &second, yes).await?;
        assert_eq!(answer.await?, Answer::Once);
        assert!(surface.reach().asks);
        Ok(())
    }

    #[tokio::test]
    async fn no_answer_in_time_means_nobody_is_there() -> anyhow::Result<()> {
        let (surface, mut client) = elicitation(true, Duration::from_millis(30));
        let answer = surface.ask(&bob_asks("hi")).await;
        assert_eq!(answer, Answer::Unavailable);
        assert_eq!(client.next().await?["method"], "elicitation/create");
        Ok(())
    }

    #[tokio::test]
    async fn clients_without_forms_cannot_be_asked() {
        let (surface, _client) = elicitation(false, Duration::from_secs(5));
        assert!(!surface.reach().asks);
        assert!(!surface.reach().shows);
        let (surface, _client) = elicitation(true, Duration::from_secs(5));
        assert_eq!(
            surface.reach(),
            Reach {
                shows: false,
                asks: true
            }
        );
    }

    #[tokio::test]
    async fn notes_are_log_messages() -> anyhow::Result<()> {
        let (surface, mut client) = elicitation(true, Duration::from_secs(5));
        surface.show("guest Bob (codex, g2) joined");
        let note = client.next().await?;
        assert_eq!(note["method"], "notifications/message");
        assert_eq!(note["params"]["data"], "guest Bob (codex, g2) joined");
        assert!(note.get("id").is_none());
        let mode = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Request::Mode(Mode::Auto),
        };
        assert_eq!(
            mode.message().as_deref(),
            Some("guest Bob (codex, g2) via duet asks for mode auto")
        );
        Ok(())
    }

    #[tokio::test]
    async fn confirming_takes_a_tick_on_every_page() -> anyhow::Result<()> {
        let (surface, mut client) = elicitation(true, Duration::from_secs(5));
        let text = "word ".repeat(60);
        let pages = surface.pages(text.trim());
        assert!(pages.len() > 1, "{pages:?}");
        assert!(pages.iter().all(|page| page.lines().count() <= MAX_LINES));
        assert_eq!(
            pages.join(" ").split_whitespace().count(),
            60,
            "nothing is lost between pages"
        );
        let count = pages.len();
        let asking = tokio::spawn({
            let pages = pages.clone();
            async move { surface.confirm(&pages, "Send it", "From your agent").await }
        });
        for (index, page) in pages.iter().enumerate() {
            let request = client.next().await?;
            assert_eq!(request["params"]["message"], *page);
            let title = request["params"]["requestedSchema"]["properties"][ALLOW]["title"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if index + 1 == count {
                assert_eq!(title, "Send it");
            } else {
                assert!(title.starts_with("Seen part"), "{title}");
            }
            let yes = json!({ "action": "accept", "content": { "allow": true } });
            client
                .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": yes }))
                .await?;
        }
        assert_eq!(asking.await?, Answer::Once);

        // A no on the first page ends it there.
        let (surface, mut client) = elicitation(true, Duration::from_secs(5));
        let asking = tokio::spawn({
            let pages = pages.clone();
            async move { surface.confirm(&pages, "Send it", "x").await }
        });
        let request = client.next().await?;
        let no = json!({ "action": "accept", "content": { "allow": false } });
        client
            .send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": no }))
            .await?;
        assert_eq!(asking.await?, Answer::Deny);

        // A client without forms is nobody to ask.
        let (surface, _client) = elicitation(false, Duration::from_secs(5));
        assert_eq!(
            surface.confirm(&pages, "Send it", "x").await,
            Answer::Unavailable
        );
        Ok(())
    }
}
