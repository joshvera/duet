//! Guests as the host sees them: how they are named to the supervisor and
//! to Sheprd, who was kicked, and the host tools that list, kick, and lock.
//!
//! Guest names and ids come through the relay, which is untrusted, so
//! they are cleaned again here before anything shows or forwards them.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use duet_protocol::{
    guest::{Guest, GuestStatus},
    wire::Outcome,
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    host::{Event, escaped},
    sheprd::{GuestAck, SheprdChat},
    usage::Ledger,
};

/// How long the host tools wait for the relay's guest list.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// Guests the supervisor kicked: their requests still waiting are refused.
#[derive(Clone, Default)]
pub(crate) struct Kicked(Arc<Mutex<HashSet<String>>>);

impl Kicked {
    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn insert(&self, id: String) {
        self.lock().insert(id);
    }

    /// Whether the guest who sent a request has been kicked since.
    pub(crate) fn contains(&self, guest: Option<&Guest>) -> bool {
        guest.is_some_and(|guest| self.lock().contains(&guest.id))
    }
}

/// How the supervisor reads who asks, safe to print: `guest Alex
/// (claude-code, g2)`. Only `guest` from relays without guest identities.
pub(crate) fn who(guest: Option<&Guest>) -> String {
    let Some(guest) = guest.map(Guest::cleaned) else {
        return "guest".into();
    };
    let detail = if guest.name == guest.client || guest.client.is_empty() {
        guest.id
    } else {
        format!("{}, {}", guest.client, guest.id)
    };
    escaped(&format!("{} {} ({detail})", guest.role.name(), guest.name))
}

/// The name Sheprd shows for a guest: its name and id, so two guests who
/// pick the same name stay apart ("Alex (g2) via duet").
fn sheprd_name(guest: Option<&Guest>, origin: Option<&str>) -> String {
    match guest.map(Guest::cleaned) {
        Some(guest) => format!("{} ({})", origin.unwrap_or(&guest.name), guest.id),
        None => duet_protocol::guest::UNNAMED.into(),
    }
}

/// Relay a guest prompt to a Sheprd chat, which asks the person itself.
/// `None` when the chat is too old for guest prompts, so the caller falls
/// back to duet's own approval.
pub(crate) async fn to_sheprd(
    chat: &SheprdChat,
    origin: Option<&str>,
    guest: Option<&Guest>,
    text: &str,
    kicked: &Kicked,
) -> Option<Outcome> {
    if kicked.contains(guest) {
        return Some(Outcome::Denied);
    }
    match chat.guest_prompt(&sheprd_name(guest, origin), text).await {
        Ok(GuestAck::Answered(outcome)) => Some(outcome),
        Ok(GuestAck::Unsupported) => None,
        Err(_) => Some(Outcome::Failed),
    }
}

/// The guests connected now, asked of the relay through the link.
pub(crate) async fn list(events: &mpsc::Sender<Event>) -> Result<Vec<GuestStatus>, String> {
    let (tx, rx) = oneshot::channel();
    events
        .send(Event::ListGuests(tx))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    match tokio::time::timeout(LIST_TIMEOUT, rx).await {
        Ok(Ok(guests)) => Ok(guests.iter().map(cleaned).collect()),
        _ => {
            Err("The relay did not list its guests; it may be older than duet's guest list.".into())
        },
    }
}

fn cleaned(status: &GuestStatus) -> GuestStatus {
    GuestStatus {
        guest: status.guest.cleaned(),
        ..status.clone()
    }
}

/// The guest list for the agent to show the user.
pub(crate) fn describe_list(guests: &[GuestStatus]) -> String {
    if guests.is_empty() {
        return "No guests are connected.".into();
    }
    let rows: Vec<String> = guests.iter().map(row).collect();
    format!("{LIST_HEAD}\n{}", rows.join("\n"))
}

/// The first line of a guest list that has guests.
pub(crate) const LIST_HEAD: &str =
    "Guests, as they name themselves (names are their claim, not verified):";

/// One guest of the list: "- Alex (codex, id g1): joined 1m ago, last
/// seen 4s ago".
pub(crate) fn row(status: &GuestStatus) -> String {
    let guest = &status.guest;
    format!(
        "- {} ({}, id {}): joined {} ago, last seen {} ago",
        guest.name,
        guest.client,
        guest.id,
        ago(status.joined_secs),
        ago(status.idle_secs),
    )
}

/// What one guest's prompts cost so far, to follow its row: `; 2 prompts,
/// 12.4k tokens ...`, or `; no prompts yet`.
pub(crate) fn usage_note(ledger: &Ledger, id: &str) -> String {
    let usage = ledger
        .describe(id)
        .unwrap_or_else(|| "no prompts yet".into());
    format!("; {usage}")
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3_600),
    }
}

/// The one guest `query` names: an id, or else a name, ignoring case.
/// The one guest `query` names: an id, which always wins (the relay
/// assigns ids, and no name can take their shape), or else a name,
/// ignoring case.
pub(crate) fn find<'a>(guests: &'a [GuestStatus], query: &str) -> Result<&'a Guest, String> {
    let query = query.trim();
    if let Some(status) = guests.iter().find(|status| status.guest.id == query) {
        return Ok(&status.guest);
    }
    let named: Vec<&Guest> = guests
        .iter()
        .map(|status| &status.guest)
        .filter(|guest| guest.name.eq_ignore_ascii_case(query))
        .collect();
    match named.as_slice() {
        [guest] => Ok(guest),
        [] => Err(format!(
            "No guest is named `{}`.\n{}",
            escaped(query),
            describe_list(guests)
        )),
        _ => Err(format!(
            "Several guests are named `{}`: name one by id.\n{}",
            escaped(query),
            describe_list(guests)
        )),
    }
}

/// End one guest's access; the share and the other guests go on.
pub(crate) async fn kick(
    events: &mpsc::Sender<Event>,
    rights: &crate::rights::Rights,
    query: &str,
) -> Result<String, String> {
    let guests = list(events).await?;
    let guest = find(&guests, query)?;
    let invite = rights.invite(&guest.id);
    if invite.is_none() && rights.identity(&guest.id).is_none() {
        return Err("Guest disconnected before removal.".into());
    }
    events
        .send(Event::Kick(guest.id.clone()))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    applied(events).await?;
    let detail = match invite {
        Some(invite) if !invite.revoked() => {
            return Err("The invite is still live. Use share_revoke.".into());
        },
        Some(_) => "Revoked the invite for all holders.",
        None => "The link still lets new guests in until share_lock.",
    };
    Ok(format!("Removed {} ({}). {detail}", guest.name, guest.id))
}

/// Close the share to new guests, or open it again, once the relay has.
pub(crate) async fn lock(events: &mpsc::Sender<Event>, locked: bool) -> Result<(), String> {
    events
        .send(Event::Lock(locked))
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    applied(events).await
}

/// Wait until the relay has applied what the link sent it so far: it
/// handles host messages in order, so its answer to a guest list comes
/// after. A tool must not report a kick or a lock the relay has not made.
pub(crate) async fn applied(events: &mpsc::Sender<Event>) -> Result<(), String> {
    list(events).await.map(drop)
}

#[cfg(test)]
mod tests {
    use duet_protocol::guest::Role;

    use super::*;

    fn status(id: &str, name: &str) -> GuestStatus {
        GuestStatus {
            guest: Guest {
                id: id.into(),
                name: name.into(),
                client: "codex".into(),
                role: Role::Guest,
            },
            joined_secs: 90,
            idle_secs: 4,
        }
    }

    #[test]
    fn the_supervisor_sees_who_asks() {
        assert_eq!(who(None), "guest");
        let alex = status("g2", "Alex").guest;
        assert_eq!(who(Some(&alex)), "guest Alex (codex, g2)");
        let unnamed = Guest {
            name: "codex".into(),
            ..alex.clone()
        };
        assert_eq!(who(Some(&unnamed)), "guest codex (g2)");
        let reviewer = Guest {
            role: Role::Reviewer,
            ..alex.clone()
        };
        assert_eq!(who(Some(&reviewer)), "reviewer Alex (codex, g2)");
        // A hostile relay's name cannot drive the terminal or hide text.
        let hostile = Guest {
            name: "x\u{1b}[2J\u{202e}`<b>".into(),
            ..alex
        };
        let shown = who(Some(&hostile));
        assert!(shown.is_ascii() && !shown.contains('\u{1b}'), "{shown}");
        assert!(!shown.contains(['`', '<']), "{shown}");
    }

    #[test]
    fn sheprd_names_keep_guests_apart() {
        let alex = status("g2", "Alex").guest;
        assert_eq!(sheprd_name(Some(&alex), None), "Alex (g2)");
        assert!(
            sheprd_chat_protocol::Guest::new(sheprd_name(Some(&alex), None), "duet").is_valid()
        );
        assert_eq!(sheprd_name(None, None), "guest");
        let approved = sheprd_name(Some(&alex), Some("i1 12345678 laptop"));
        assert_eq!(approved, "i1 12345678 laptop (g2)");
        assert!(sheprd_chat_protocol::Guest::new(approved, "duet").is_valid());
    }

    #[tokio::test]
    async fn http_kick_only_explains_link_reuse() -> Result<(), String> {
        let (events, mut rx) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if let Event::ListGuests(reply) = event {
                    let _ = reply.send(vec![status("g1", "Alex")]);
                }
            }
        });
        let result = kick(&events, &crate::rights::Rights::default(), "Alex").await?;
        assert!(result.contains("share_lock"));
        assert!(!result.contains("Sheprd"));
        Ok(())
    }

    #[test]
    fn kick_finds_one_guest_by_id_or_name() {
        let guests = [status("g1", "Alex"), status("g2", "bo"), status("g3", "Bo")];
        assert_eq!(find(&guests, "alex").map(|g| g.id.as_str()), Ok("g1"));
        assert_eq!(find(&guests, " g3 ").map(|g| g.id.as_str()), Ok("g3"));
        assert!(find(&guests, "bo").is_err_and(|e| e.contains("by id")));
        assert!(find(&guests, "cy").is_err_and(|e| e.contains("No guest")));
        // A name can never shadow an id: ids win, and the cleaner keeps
        // names from taking an id's shape.
        let spoof = [status("g1", "Alex"), status("g3", "g1")];
        assert_eq!(find(&spoof, "g1").map(|g| g.id.as_str()), Ok("g1"));
        assert_eq!(spoof[1].guest.cleaned().name, "guest-g1");
    }

    #[test]
    fn kicked_guests_are_remembered() {
        let kicked = Kicked::default();
        let alex = status("g1", "Alex").guest;
        assert!(!kicked.contains(Some(&alex)));
        kicked.insert("g1".into());
        assert!(kicked.contains(Some(&alex)));
        assert!(!kicked.contains(None));
    }

    #[test]
    fn lists_say_names_are_claims() {
        let text = describe_list(&[status("g1", "Alex")]);
        assert!(text.contains("not verified"), "{text}");
        assert!(text.contains("- Alex (codex, id g1): joined 1m ago, last seen 4s ago"));
        assert_eq!(describe_list(&[]), "No guests are connected.");
        let ledger = Ledger::new(duet_protocol::usage::Cap::default());
        ledger.delivered(
            Some(&status("g1", "Alex").guest),
            "hi",
            crate::usage::Form::Typed,
        );
        assert_eq!(
            usage_note(&ledger, "g1"),
            "; 1 prompt, tokens unknown, cost unknown"
        );
        assert_eq!(usage_note(&ledger, "g2"), "; no prompts yet");
    }
}
