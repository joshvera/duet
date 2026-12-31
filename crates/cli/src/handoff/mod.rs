//! Handoffs: the host passes its task to a guest agent to continue.
//!
//! `share_handoff` (and `/duet handoff`) builds a package: the share's
//! conversation, the git state as patches, and the host's note
//! (`duet_protocol::handoff`). The person sees its whole summary and says
//! yes before anything leaves, as for guest input (see
//! `duet_protocol::visibility`): with nobody to ask, nothing is sent. The
//! relay keeps it for the guest, which takes it with `take_handoff`;
//! `duet handoff apply` puts it on a branch on the guest's side.

pub(crate) mod apply;
mod git;
mod secrets;

#[cfg(test)]
pub(crate) use self::secrets::holds_secret;
pub(crate) use self::secrets::{KEY_PREFIXES, is_secret_path};

use std::fmt::Write as _;

use duet_protocol::{
    Action, Decision, Mode,
    handoff::{MAX_CONVERSATION_BYTES, MAX_NOTE_CHARS, Package},
};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use crate::{
    guests,
    host::{Answer, Event, escaped, handoff::Ask},
    surface::{Asked, Request, Supervisor},
};

/// What the share does once the guest took the handoff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Then {
    /// Guests drop to read-only: the host follows the new driver, and its
    /// own session no longer takes their input.
    #[default]
    ReadOnly,
    /// The share ends.
    Stop,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Args {
    guest: Option<String>,
    note: Option<String>,
    then: Option<Then>,
}

pub(crate) const RAISE_REFUSED: &str = "Guests must stay read-only while a handoff is outstanding. \
    Withdraw it with /duet withdraw or share_handoff_withdraw before raising rights.";

pub(crate) async fn withdraw(events: &mpsc::Sender<Event>) -> Result<String, String> {
    let (reply, mut withdrawn) = oneshot::channel();
    events
        .send(Event::Handoff(Ask::Withdraw(reply)))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    // An old relay answers the list but ignores the withdrawal.
    guests::applied(events).await?;
    withdrawn.try_recv().map_err(|_| {
        "Withdrawal unconfirmed. The package may still be available. Retry /duet withdraw \
         ($duet withdraw in Codex) \
         or stop the share and update the relay before raising rights."
            .to_owned()
    })?;
    Ok("Handoff withdrawn. Guest rights are unchanged. A guest may already have a copy.".into())
}

/// Build the handoff, ask the person, and offer it. `label` is what the
/// share shows; the answer is for the agent.
pub(crate) async fn offer(
    events: &mpsc::Sender<Event>,
    supervisor: &Supervisor,
    label: &str,
    args: Args,
) -> Result<String, String> {
    let note = args.note.unwrap_or_default().trim().to_owned();
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(format!(
            "The note is limited to {MAX_NOTE_CHARS} characters."
        ));
    }
    let then = args.then.unwrap_or_default();
    let (target, who) = match args.guest.as_deref() {
        Some(query) => {
            let list = guests::list(events).await?;
            let guest = guests::find(&list, query)?;
            // The relay refuses them too; say so before the person is asked.
            if Mode::ReadOnly.decide_as(guest.role, &Action::TakeHandoff) == Decision::Deny {
                return Err(format!(
                    "Not handed off: {} is a reviewer, and reviewers never drive. Hand off to a \
                     guest.",
                    guests::who(Some(guest))
                ));
            }
            (Some(guest.id.clone()), guests::who(Some(guest)))
        },
        None => (None, "the first guest to take it".to_owned()),
    };
    let conversation = snapshot(events).await?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let git = git::collect(&cwd)
        .await
        .map_err(|error| format!("Not handed off: {error:#}."))?;
    let package = Package {
        from: label.to_owned(),
        note,
        conversation: tail(&conversation, MAX_CONVERSATION_BYTES).to_owned(),
        git,
    };
    package.check().map_err(|error| {
        format!("Not handed off: {error}. Commit and push the work, then hand off again.")
    })?;
    let Some(asked) = question(supervisor, &who, &package, then) else {
        return Err(
            "Not handed off: nothing here can show the user its summary whole (no duet question \
             in this harness, no approve pane, or a note too long for the dialog; the host \
             page, which the relay serves, never approves one), and a handoff never leaves \
             unseen."
                .into(),
        );
    };
    let summary = match &asked.request {
        Request::Handoff(summary) => summary.clone(),
        _ => String::new(),
    };
    match supervisor.ask(&asked).await {
        Answer::Once => {},
        Answer::Unavailable => {
            return Err(
                "Not handed off: nothing here could ask the user to review it (no duet question \
                 in this harness, no approve pane), and a handoff never leaves unseen."
                    .into(),
            );
        },
        Answer::Revoke => {
            let _ = events.send(Event::Stop).await;
            return Err("The user refused and ended the share; nothing was sent.".into());
        },
        Answer::Deny => return Err("The user said no; nothing was sent.".into()),
    }
    let (kept, mut offered) = oneshot::channel();
    events
        .send(Event::Handoff(Ask::Offer {
            guest: target,
            package: Box::new(package.clone()),
            then,
            kept,
        }))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    // The relay answers in order: by its guest list, it said whether it
    // kept the offer, unless it predates handoffs.
    guests::applied(events).await?;
    match offered.try_recv() {
        Ok(true) => Ok(report(&package, &who, then, &summary)),
        Ok(false) => Err(
            "Not handed off: the relay or duet refused the package, as over \
             the relay's limits or because it appears to contain an invite. Guests remain read-only."
                .into(),
        ),
        Err(_) => Err(
            "Not handed off: the relay did not take the offer; it predates handoffs and needs \
             an update. Guests remain read-only."
                .into(),
        ),
    }
}

/// The conversation the share shows now, from the link.
async fn snapshot(events: &mpsc::Sender<Event>) -> Result<String, String> {
    let (tx, rx) = oneshot::channel();
    events
        .send(Event::Handoff(Ask::Snapshot(tx)))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    rx.await.map_err(|_| "The share ended.".to_owned())
}

/// The end of `text`, at most `max` bytes, cut at a character.
fn tail(text: &str, max: usize) -> &str {
    let start = text.len().saturating_sub(max);
    let start = (start..=text.len())
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(text.len());
    &text[start..]
}

/// What the person reviews, whole and safe to print: everything that
/// would leave, by size, and with `names` the files by name.
fn summary(package: &Package, then: Then, names: bool) -> String {
    let mut out = String::new();
    match &package.git {
        Some(git) => {
            let branch = git.branch.as_deref().unwrap_or("detached head");
            let _ = write!(out, "branch {}", escaped(branch));
            if let Some(base) = &git.base {
                let _ = write!(
                    out,
                    ", {} commits not on {}{}",
                    git.commits.len(),
                    escaped(&base.name),
                    if git.pushed.is_some() {
                        " (pushed)"
                    } else {
                        ""
                    }
                );
            }
            let files = git.files();
            let bytes = git.committed.len() + git.uncommitted.len();
            let _ = write!(out, ", {} files {}", files.len(), size(bytes));
            if names && !files.is_empty() {
                let _ = write!(out, " ({})", listed(&files));
            }
            if !git.withheld.is_empty() {
                let _ = write!(out, ", {} withheld", git.withheld.len());
                if names {
                    let _ = write!(out, " ({})", listed(&git.withheld));
                }
            }
        },
        None => out.push_str("no git repository"),
    }
    let _ = write!(
        out,
        ", conversation {}; guests become read-only before sending{}",
        size(package.conversation.len()),
        match then {
            Then::ReadOnly => "",
            Then::Stop => ", share stops on take notification",
        }
    );
    if !package.note.is_empty() {
        let _ = write!(out, ". Note: \"{}\"", escaped(&package.note));
    }
    out
}

fn listed(paths: &[String]) -> String {
    paths
        .iter()
        .map(|path| escaped(path))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The question for the person: the summary with file names when the
/// surface can show it whole, else with counts only; `None` when no
/// surface can show even that.
fn question(supervisor: &Supervisor, who: &str, package: &Package, then: Then) -> Option<Asked> {
    [true, false]
        .into_iter()
        .map(|names| Asked {
            who: who.to_owned(),
            request: Request::Handoff(summary(package, then, names)),
        })
        .find(|asked| supervisor.can_ask(asked))
}

/// What the agent tells the user once the handoff waits for the guest.
fn report(package: &Package, who: &str, then: Then, summary: &str) -> String {
    let mut out = format!("Handed off to {who}, with the user's yes: {summary}.\n");
    if let Some(git) = &package.git {
        let files = git.files();
        if !files.is_empty() {
            let _ = writeln!(out, "Files in the patches: {}.", files.join(", "));
        }
        if !git.withheld.is_empty() {
            let _ = writeln!(
                out,
                "Left out (secret names or keys, unreadable, or too large): {}.",
                git.withheld.join(", ")
            );
        }
    }
    let _ = write!(
        out,
        "Guests are now read-only. The offer stays available until taken with `take_handoff` \
         or withdrawn with `share_handoff_withdraw`. Guests waiting on the session are woken. \
         {}. Tell the user so. Check `share_audit` for the take.",
        match then {
            Then::ReadOnly => "The share stays open to follow along",
            Then::Stop => "The share stops when the host hears of the take",
        }
    );
    out
}

fn size(bytes: usize) -> String {
    match bytes {
        0..1_024 => format!("{bytes} B"),
        _ => format!("{} KB", bytes.div_ceil(1_024)),
    }
}

#[cfg(test)]
mod tests {
    use duet_protocol::handoff::{Base, Commit, GitState};

    use super::*;

    fn package() -> Package {
        Package {
            from: "claude".into(),
            note: "finish \u{202e}it".into(),
            conversation: "x".repeat(2_000),
            git: Some(GitState {
                branch: Some("feat-x".into()),
                head: "b".repeat(40),
                base: Some(Base {
                    name: "origin/main".into(),
                    commit: "a".repeat(40),
                }),
                commits: vec![Commit::default(); 2],
                uncommitted: "diff --git a/src/a.rs b/src/a.rs\n+x\n".into(),
                withheld: vec![".env".into()],
                ..GitState::default()
            }),
        }
    }

    #[test]
    fn the_person_reviews_everything_that_leaves_escaped() {
        assert_eq!(
            summary(&package(), Then::ReadOnly, true),
            "branch feat-x, 2 commits not on origin/main, 1 files 36 B (src/a.rs), 1 withheld \
             (.env), conversation 2 KB; guests become read-only before sending. Note: \
             \"finish \\u{202e}it\""
        );
        let bare = Package {
            from: "codex".into(),
            ..Package::default()
        };
        assert_eq!(
            summary_of(&bare),
            "no git repository, conversation 0 B; guests become read-only before sending, \
             share stops on take notification"
        );
    }

    fn summary_of(package: &Package) -> String {
        summary(package, Then::Stop, true)
    }

    #[test]
    fn a_summary_too_long_for_the_surface_drops_names_never_cuts() {
        let mut package = package();
        if let Some(git) = package.git.as_mut() {
            git.uncommitted = (0..40)
                .map(|i| format!("diff --git a/src/file{i}.rs b/src/file{i}.rs\n"))
                .collect();
        }
        let (surface, _asked, _notes, _live) = crate::surface::tests::live_channel();
        let roomy = Supervisor::new(vec![surface]);
        let asked = question(&roomy, "guest Bob (codex, g2)", &package, Then::ReadOnly);
        let line = asked.and_then(|asked| asked.line()).unwrap_or_default();
        assert!(line.contains("src/file39.rs"), "{line}");
        assert!(
            line.starts_with("your agent asks to hand this task to guest Bob"),
            "{line}"
        );
        let counted = summary(&package, Then::ReadOnly, false);
        assert!(
            counted.contains("40 files") && !counted.contains("file1.rs"),
            "{counted}"
        );
        assert!(question(&Supervisor::default(), "x", &package, Then::ReadOnly).is_none());
    }

    #[tokio::test]
    async fn a_guest_list_alone_does_not_confirm_withdrawal() {
        let (events, mut requests) = mpsc::channel(2);
        let old_relay = async {
            let Some(Event::Handoff(Ask::Withdraw(_pending))) = requests.recv().await else {
                panic!("expected withdrawal");
            };
            let Some(Event::ListGuests(reply)) = requests.recv().await else {
                panic!("expected guest list");
            };
            let _ = reply.send(Vec::new());
        };
        let (result, ()) = tokio::join!(withdraw(&events), old_relay);
        assert!(result.is_err_and(|message| message.contains("unconfirmed")
            && message.contains("Retry /duet withdraw")
            && message.contains("$duet withdraw")));
    }

    #[test]
    fn the_conversation_keeps_its_end() {
        assert_eq!(tail("héllo", 3), "llo");
        assert_eq!(tail("hé", 1), "");
        assert_eq!(tail("abc", 10), "abc");
    }

    #[test]
    fn then_reads_as_the_tool_says() -> Result<(), serde_json::Error> {
        let args: Args = serde_json::from_value(serde_json::json!({ "then": "stop" }))?;
        assert_eq!(args.then, Some(Then::Stop));
        assert!(serde_json::from_value::<Args>(serde_json::json!({ "then": "x" })).is_err());
        Ok(())
    }
}
