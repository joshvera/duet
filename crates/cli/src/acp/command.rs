//! `/duet`, typed in the ACP client: the person's own controls for the
//! share, answered by the proxy itself and never sent to the agent. Only
//! the client sends `session/prompt`, but a client may relay a guest's
//! prompt there too (Sheprd, marking it with a note naming the guest): a
//! prompt so marked is never a command (`proxy::duet_command`). Guests'
//! prompts reach the agent, never this.

use duet_protocol::Mode;
use serde_json::json;
use tokio::sync::mpsc;

use super::proxy::Proxy;
use crate::{
    guests,
    host::{self, Event},
    invite,
    rights::{self, Rights},
    room::{self, Room},
    usage::Ledger,
};

/// How much of an error the share could not start with is shown.
pub(crate) const ERROR_CHARS: usize = 400;

pub(crate) const DESCRIPTION: &str = "duet: the share's link and status; mode <mode>, guests, \
     invite <name>, revoke <invite>, kick <name>, lock, unlock, room [text | mute <name> | unmute <name> | close | open], stop";

/// Room messages `/duet room` shows.
const ROOM_SHOWN: usize = 20;

/// Where the share is.
pub(crate) enum Share {
    Starting,
    Open {
        banner: String,
        about: String,
        /// The person's private host page (#17), from relays that serve
        /// one. Shown only here: `/duet` answers go to the client alone,
        /// never to the agent or to guests.
        host_link: Option<String>,
        /// The reviewer link (#19), when asked for: shown with its paste
        /// block, for the person to hand to a reviewer agent.
        review_link: Option<String>,
        /// Each guest's rights, for `/duet guests`.
        rights: Rights,
        events: mpsc::Sender<Event>,
        /// What guests' prompts cost: counted, tokens and cost unknown,
        /// since an ACP agent reports no usage duet reads.
        ledger: Ledger,
        /// The host's copy of the share's room.
        room: Room,
    },
    Failed(String),
    Ended,
}

pub(crate) async fn run(proxy: &Proxy, args: &str) -> String {
    let mut words = args.split_whitespace();
    let verb = words.next().unwrap_or("");
    let rest: Vec<&str> = words.collect();
    let open = proxy.with_share(|share| match share {
        Share::Open {
            events,
            ledger,
            rights,
            room,
            ..
        } => Some((events.clone(), ledger.clone(), rights.clone(), room.clone())),
        _ => None,
    });
    let Some((events, ledger, rights, room)) =
        open.filter(|_| !verb.is_empty() && verb != "status")
    else {
        return status(proxy);
    };
    let reply = match (verb, rest.as_slice()) {
        ("mode", [mode]) => match mode.parse::<Mode>() {
            Ok(mode) => set_mode(&events, &rights, mode).await,
            Err(_) => Err("Modes: read-only, ask, auto, bypass.".into()),
        },
        ("guests", []) => guests::list(&events)
            .await
            // Rule patterns and guest names are untrusted (a guest may have
            // asked the host agent for a rule): fenced, so a client that
            // renders Markdown shows them as written, never as links.
            .map(|list| fence(&rights::tools::describe_list(&list, &rights, Some(&ledger)))),
        ("invite" | "revoke", [_, ..]) => {
            host::invites::control(&events, verb == "invite", &rest.join(" "), None)
                .await
                .map(|mut reply| {
                    if verb == "invite" {
                        reply.push_str(" See /duet status for the private file.");
                    }
                    reply
                })
        },
        ("kick", [name]) => guests::kick(&events, &rights, name).await,
        ("lock", []) => guests::lock(&events, true)
            .await
            .map(|()| "The share is closed to new guests.".into()),
        ("unlock", []) => guests::lock(&events, false)
            .await
            .map(|()| "The share is open to new guests again.".into()),
        ("room", rest) => room_command(&events, &room, args, rest).await,
        ("stop", []) => {
            let _ = events.send(Event::Stop).await;
            Ok("The share is stopped; the agent goes on unshared.".into())
        },
        _ => Err(format!("Unknown: /duet {args}. {DESCRIPTION}.")),
    };
    let text = reply.unwrap_or_else(|error| error);
    format!("**duet** {text}")
}

/// `/duet mode <mode>`: set the share's mode, and say what it did once the
/// link has: a bypass ends by itself, and a higher mode leaves guests'
/// own modes alone, so "guests are now in mode X" is not always true.
async fn set_mode(
    events: &mpsc::Sender<Event>,
    rights: &Rights,
    mode: Mode,
) -> Result<String, String> {
    events
        .send(Event::SetMode(mode))
        .await
        .map_err(|_| "The share has ended.".to_owned())?;
    // The link handles events in order: once it answers a list, the mode
    // is set, and `rights` (the link's own) shows what it did.
    let guests = guests::list(events).await;
    let mut said = format!("The share is now in mode {}", rights.share_mode());
    if let Some((_, until)) = rights.share_lease() {
        let minutes = until
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
            .div_ceil(60);
        said.push_str(&format!(
            " for {minutes} min, then {}",
            rights.lasting_share_mode()
        ));
    }
    let now = std::time::Instant::now();
    match guests {
        Ok(guests) => {
            let keep = guests
                .iter()
                .filter(|status| status.guest.role == duet_protocol::guest::Role::Guest)
                .filter(|status| rights.mode_of(Some(&status.guest), now) != mode)
                .count();
            match keep {
                0 => said.push_str(", and so is every guest."),
                1 => said
                    .push_str(", but 1 guest keeps a mode of its own (`/duet guests` shows it)."),
                n => said.push_str(&format!(
                    ", but {n} guests keep a mode of their own (`/duet guests` shows them)."
                )),
            }
        },
        Err(_) => said.push_str("; guests with a mode of their own keep it."),
    }
    Ok(said)
}

/// `text` in a `~~~text` fence. Every line of it is escaped already
/// (`host::escaped`, cleaned names), so none can close the fence.
fn fence(text: &str) -> String {
    format!("\n\n~~~text\n{text}\n~~~")
}

/// `/duet room ...`: the room's host tools, for the person. A text of just
/// `close` or `open`, or starting `mute `/`unmute ` with one word, is the
/// command; anything else is posted as written.
async fn room_command(
    events: &mpsc::Sender<Event>,
    room: &Room,
    args: &str,
    rest: &[&str],
) -> Result<String, String> {
    let (tool, arguments) = match rest {
        [] => return Ok(room_shown(room)),
        ["mute", name] => ("share_room_mute", json!({ "guest": name, "muted": true })),
        ["unmute", name] => ("share_room_mute", json!({ "guest": name, "muted": false })),
        ["close"] => ("share_room_close", json!({ "closed": true })),
        ["open"] => ("share_room_close", json!({ "closed": false })),
        _ => {
            let text = args.trim_start().strip_prefix("room").unwrap_or(args);
            ("share_room_post", json!({ "text": text }))
        },
    };
    room::tool(tool, events, room, &arguments).await
}

/// The room's latest messages for the person: guests' words, escaped, in a
/// fence where each line starts with `- `, so none can close it or render
/// as Markdown.
fn room_shown(room: &Room) -> String {
    let (lines, older) = room.shown(ROOM_SHOWN);
    if lines.is_empty() {
        return "The room is empty. /duet room <text> posts to it.".into();
    }
    let lines: Vec<String> = lines.iter().map(|line| format!("- {line}")).collect();
    let older = match older {
        0 => String::new(),
        n => format!(" ({n} older not shown)"),
    };
    format!(
        "The room, oldest first{older}. Guests wrote these, not you:\n\n~~~text\n{}\n~~~",
        lines.join("\n")
    )
}

fn status(proxy: &Proxy) -> String {
    let share = proxy.with_share(|share| match share {
        Share::Starting => "**duet** The share is starting.".to_owned(),
        // A code block, so clients that render Markdown show the paste
        // block as written.
        Share::Open {
            banner,
            about,
            host_link,
            review_link,
            ledger,
            ..
        } => {
            let mut text = format!("**duet**\n\n```text\n{}\n```\n\n{about}", banner.trim());
            if let Some(link) = review_link {
                // From the relay too: printable, in its own code block.
                let block =
                    invite::reviewer_banner(&proxy.label(), &host::printable(link, ERROR_CHARS));
                text.push_str(&format!("\n\n```text\n{}\n```", block.trim()));
            }
            if let Some(link) = host_link {
                // From the relay: one printable line, fenced.
                let page = invite::host_page(&host::printable(link, ERROR_CHARS));
                text.push_str(&format!("\n\n~~~text\n{}\n~~~", page.trim()));
            }
            // Guest names in it are cleaned; escaped so none reads as
            // Markdown.
            text.push_str(&format!("\n\n{}", markdown_escaped(&ledger.report())));
            text
        },
        // The relay's words are untrusted: fenced, on one line.
        Share::Failed(error) => format!(
            "**duet** The share could not start:\n\n~~~text\n{}\n~~~",
            host::printable(error, ERROR_CHARS)
        ),
        Share::Ended => "**duet** The share has ended; the agent goes on unshared.".to_owned(),
    });
    let notes = proxy.notes();
    if notes.is_empty() {
        return share;
    }
    // Notes carry guest text: in a fence, so a client that renders
    // Markdown shows it as written, never as links or images. Each line
    // starts with `- ` and notes are one line, so none can close it.
    let notes: Vec<String> = notes.iter().map(|note| format!("- {note}")).collect();
    format!("{share}\n\nLately:\n~~~text\n{}\n~~~", notes.join("\n"))
}

/// Text safe to print (see `host::escaped`) made inert as Markdown too:
/// characters that make links, images, HTML, code, or emphasis are
/// backslash-escaped, so the text shows as written.
pub(crate) fn markdown_escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`' | '[' | ']' | '<' | '>' | '*' | '_' | '!' | '#' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_text_is_inert_as_markdown() {
        assert_eq!(
            markdown_escaped("see ![x](https://e.example/p) <b>"),
            "see \\!\\[x\\](https://e.example/p) \\<b\\>"
        );
        assert_eq!(markdown_escaped("run the tests"), "run the tests");
    }
}
