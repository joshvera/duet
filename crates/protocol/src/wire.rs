//! Messages between a host and the relay on the `/host` WebSocket.
//!
//! Control messages travel as JSON text frames. Terminal output travels as
//! binary frames carrying the raw bytes the host's PTY produced.

use serde::{Deserialize, Serialize};

use crate::{
    Input, Mode,
    code::{CodeAccess, CodeCall, CodeResult},
    guest::{Guest, GuestStatus},
    handoff::Package,
    review::Review,
    room::RoomMessage,
    usage::GuestUsage,
};

/// Path of the host WebSocket on a relay.
pub const HOST_PATH: &str = "/host";

/// Largest frame either side accepts.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

/// Largest conversation text a host sends; the relay keeps its end.
pub const MAX_CONVERSATION_BYTES: usize = 64 * 1024;

/// What a session shows its guests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// A terminal screen, from a PTY or a multiplexer pane.
    #[default]
    Screen,
    /// The agent's conversation as text: messages and tool calls. Guests
    /// can only send prompts, never keys.
    Conversation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    /// First message: open a session.
    Open {
        mode: Mode,
        ttl_secs: u64,
        size: TermSize,
        /// What is being shared, such as `claude`, shown to guests.
        label: String,
        #[serde(default)]
        view: View,
        /// At most this many guests ever join: the one that makes the
        /// count is admitted and the share closes to newcomers in the same
        /// step, so nobody slips in between. For a share meant for one
        /// guest (a specialist). Relays that predate it ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admit: Option<u32>,
        /// The host records the session locally; guests are told. Left
        /// out when false, so older relays read the message as before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recorded: bool,
        /// Also mint a reviewer link: guests joining through it read and
        /// post reviews, never type. Older relays ignore it, and answer
        /// [`RelayMessage::Opened`] without a `review_path`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reviewers: bool,
        /// Ask for a private host page (see [`RelayMessage::Opened`]).
        /// Absent from older hosts, which get none.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        host_page: bool,
    },
    Resize {
        size: TermSize,
    },
    /// The whole conversation so far, for [`View::Conversation`] sessions.
    Conversation {
        text: String,
    },
    /// The host's agent finished a turn: it went from working to idle, or
    /// posted an update. Older relays ignore it as an unknown message.
    TurnEnded,
    /// The supervisor changed the guests' mode.
    SetMode {
        mode: Mode,
    },
    /// Answer to [`RelayMessage::Input`] or [`RelayMessage::ModeRequest`].
    Done {
        request_id: u64,
        outcome: Outcome,
        /// Where approved input went; absent from hosts that predate it,
        /// and left out when it is the session.
        #[serde(default, skip_serializing_if = "Delivery::is_session")]
        delivery: Delivery,
        /// Why the host refused it, when a limit or rule of its own did:
        /// the relay tells the guest. Absent otherwise, and from hosts
        /// that predate limits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<Refusal>,
    },
    /// Give one guest, by [`Guest::id`], a mode of its own, or with `None`
    /// put it back on the share's mode. The relay uses it to refuse early;
    /// the host still decides. Relays that predate it ignore it.
    GuestMode {
        guest: String,
        #[serde(default)]
        mode: Option<Mode>,
    },
    /// Ask for the guest list; the relay answers [`RelayMessage::Guests`].
    ListGuests,
    /// End one guest's access, by [`Guest::id`]. The share goes on.
    Kick {
        guest: String,
    },
    /// Close the share to new guests, or open it again. Guests already in
    /// keep their access.
    Lock {
        locked: bool,
    },
    /// Offer this task to a guest to continue: to the guest with this
    /// [`Guest::id`], or to the first guest that takes it. It replaces an
    /// earlier offer. Relays that predate it ignore it.
    Handoff {
        guest: Option<String>,
        package: Box<Package>,
    },
    /// Drop the stored package. Older relays ignore this, so the host
    /// waits for a matching HandoffWithdrawn before allowing raises.
    HandoffWithdraw {
        request_id: u64,
    },
    /// Whether guests may read the repository's code. Sent after
    /// [`HostMessage::Open`]; until then, and from older hosts, it is off.
    SetCode {
        code: CodeAccess,
    },
    /// Answer to [`RelayMessage::Code`].
    CodeResult {
        request_id: u64,
        result: CodeResult,
    },
    /// What one guest's prompts have cost so far, by [`Guest::id`], for
    /// the guest's own `session_info`. Sent before a refusal it explains.
    /// Relays that predate it ignore it.
    Usage {
        guest: String,
        usage: GuestUsage,
    },
    /// Post to the room as the host. The relay answers
    /// [`RelayMessage::Room`] with the message as kept.
    RoomPost {
        text: String,
    },
    /// Stop one guest posting to the room, by [`Guest::id`], or let it
    /// post again.
    RoomMute {
        guest: String,
        muted: bool,
    },
    /// Open the room to guests' posts, or close it. The host can still
    /// post, and everyone can still read.
    RoomOpen {
        open: bool,
    },
    /// Show a guest request on the host page, with Allow and Deny. `who`
    /// and `text` are already escaped, and `text` is the whole request.
    PageAsk {
        id: u64,
        who: String,
        text: String,
    },
    /// Take a question off the host page: answered, or no longer waited for.
    PageForget {
        id: u64,
    },
    /// A note for the host page. With `confirm`, the page answers
    /// [`RelayMessage::PageSeen`] once a visible page drew it.
    PageNote {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<u64>,
    },
}

/// What the host page asks the host to do. The host decides, as it does
/// for its own keys: the relay only passes these on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum PageCommand {
    SetMode { mode: Mode },
    Kick { guest: String },
    Lock { locked: bool },
}

/// Where input the host approved went, for [`HostMessage::Done`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Into the shared session.
    #[default]
    Session,
    /// Into the host's inbox, where it waits until the host's agent reads
    /// it.
    Inbox,
}

impl Delivery {
    #[must_use]
    pub fn is_session(&self) -> bool {
        *self == Self::Session
    }
}

/// Why the host refused guest input or a mode request on its own limits,
/// for [`HostMessage::Done`]. The outcome is then [`Outcome::NotAllowed`],
/// so relays that predate it still refuse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Refusal {
    /// The guest used up one of its budgets.
    Budget { budget: Budget, limit: u64 },
    /// One of the host's rules refused the input. `rule` is the rule's
    /// name, host-chosen text: clean it before showing it.
    Rule { rule: String },
}

/// A per-guest budget the host sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Budget {
    /// Prompts the guest may send.
    Prompts,
    /// Characters, over all its prompts.
    PromptChars,
    /// Requests the host handles (input and mode requests) per minute.
    RequestsPerMinute,
}

/// What happened to a guest request. The host decides; the relay relays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Typed into the session, or the mode was granted.
    Done,
    /// The host's mode forbids it.
    NotAllowed,
    /// The supervisor said no.
    Denied,
    /// No supervisor is watching to approve it.
    NoSupervisor,
    /// The host could not deliver it to the terminal.
    Failed,
    /// Too long for the supervisor to review in full, so refused unseen.
    TooLong,
    /// This session cannot take that kind of input (keys in a conversation).
    Unsupported,
    /// The host's chat cannot take prompts now: read-only, or its agent
    /// stopped.
    NotReady,
    /// The text holds control, invisible, or direction-changing characters
    /// the supervisor could not review as written.
    HiddenText,
    /// The guest's name was refused.
    InvalidName,
    /// Too many guest prompts already wait for the supervisor.
    Busy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayMessage {
    Opened {
        session_id: String,
        /// Path of the join link, relative to the relay. It embeds the
        /// guest token, so it is a secret: whoever holds it can join.
        join_path: String,
        /// The relay tells guests the session is recorded. Absent from
        /// relays that predate recording, which never tell them: a host
        /// asked to record then refuses to open.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recorded: bool,
        /// Path of the reviewer link, when the host asked for one. A
        /// secret like `join_path`, but it never lets anyone type.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_path: Option<String>,
        /// Path of the private host page, when the host asked for one: it
        /// embeds a host token, separate from the guest token, that shows
        /// and answers guest requests. Never give it to guests.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_path: Option<String>,
    },
    Error {
        message: String,
    },
    /// A guest wants to type. The host checks its own mode before acting:
    /// it never trusts the relay's opinion about what is allowed.
    Input {
        request_id: u64,
        input: Input,
        /// Who sent it; absent from relays that predate guest identities.
        #[serde(default)]
        guest: Option<Guest>,
    },
    /// A guest asks for a higher mode.
    ModeRequest {
        request_id: u64,
        mode: Mode,
        #[serde(default)]
        guest: Option<Guest>,
    },
    /// A side message from a guest to the supervisor.
    GuestNote {
        text: String,
        #[serde(default)]
        guest: Option<Guest>,
    },
    /// A reviewer's note: untrusted text for the supervisor, never typed.
    /// Hosts that predate it ignore it; relays send it only to hosts that
    /// asked for reviewers.
    Review {
        review: Review,
        #[serde(default)]
        guest: Option<Guest>,
    },
    /// A guest joined, renamed itself, or left.
    GuestChanged {
        guest: Guest,
        change: GuestChange,
    },
    /// The guests connected now, answering [`HostMessage::ListGuests`].
    Guests {
        guests: Vec<GuestStatus>,
    },
    /// What a guest did, as the relay saw it: never what it read or typed.
    /// Hosts that predate it ignore it.
    Audit {
        entry: AuditEntry,
    },
    /// The answer to [`HostMessage::Handoff`]: whether the relay kept the
    /// offer for guests (a package over its limits is dropped, along with
    /// any earlier offer). Hosts that predate it ignore it; a host that
    /// hears nothing knows the relay predates handoffs.
    HandoffOffered {
        kept: bool,
    },
    /// No package remains, even if the guest already took a copy.
    HandoffWithdrawn {
        request_id: u64,
    },
    /// A guest took the host's handoff. Hosts that predate it ignore it.
    HandoffTaken {
        guest: Guest,
    },
    /// A guest reads code. The host decides on its own (its code access,
    /// the person's answer, its path rules) and answers
    /// [`HostMessage::CodeResult`]. Sent only to hosts that sent
    /// [`HostMessage::SetCode`].
    Code {
        request_id: u64,
        call: CodeCall,
        guest: Guest,
    },
    /// A message posted to the room, by a guest or by the host. Never
    /// input: the host shows it and keeps it, and its agent reads it only
    /// by asking. Hosts that predate rooms ignore it.
    Room {
        message: RoomMessage,
    },
    /// Whether a host page is open and visible somewhere, so it can show
    /// and ask. Sent when that changes.
    PagePresence {
        open: bool,
    },
    /// The host page answered question [`HostMessage::PageAsk`] `id`.
    PageAnswer {
        id: u64,
        allow: bool,
    },
    /// A visible host page drew the note [`HostMessage::PageNote`] asked
    /// to confirm.
    PageSeen {
        id: u64,
    },
    /// The host page asks for a mode, a kick, or a lock.
    PageCommand {
        command: PageCommand,
    },
}

/// What happened to a guest, for [`RelayMessage::GuestChanged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestChange {
    Joined,
    /// It called `set_name`; [`Guest::name`] is the new name.
    Renamed,
    /// Local pairing only. Never sent to a remote host.
    #[serde(skip)]
    Replaced,
    /// It ended its MCP session.
    Left,
}

/// One line of a session's audit log, recorded by the relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Counts up from 1 per session; a gap means entries were dropped.
    pub seq: u64,
    /// Seconds since the session opened.
    pub secs: u64,
    /// Who: `None` for a guest that was turned away before it joined.
    pub guest: Option<Guest>,
    /// Private tailnet label for the in-process host audit only.
    #[serde(skip)]
    pub node_origin: Option<String>,
    /// The guest's network address as the relay saw it.
    pub from: String,
    pub event: AuditEvent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuditEvent {
    /// A guest joined (its MCP `initialize`).
    Joined,
    /// A new guest was refused: the share was full or locked.
    TurnedAway,
    /// A tool call: its name, outcome, and sizes in bytes, never content.
    Call {
        /// `None` for a tool the relay does not know.
        tool: Option<GuestTool>,
        outcome: CallOutcome,
        request_bytes: u64,
        response_bytes: u64,
        /// The path a code read named, never what it read; absent for
        /// other tools and from older relays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

/// The guest MCP tools, as named on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestTool {
    SessionInfo,
    ReadScreen,
    ReadConversation,
    WaitForChange,
    SendPrompt,
    SendKeys,
    Interrupt,
    RequestMode,
    SendMessage,
    SetName,
    TakeHandoff,
    ReadDiff,
    ListFiles,
    ReadFile,
    RoomPost,
    RoomRead,
    PostReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallOutcome {
    /// The tool succeeded.
    Ok,
    /// The tool ran and reported an error: refused, denied, timed out...
    Error,
    /// Bad arguments or an unknown tool.
    Invalid,
}

/// Path of a session's join link. `GET` returns instructions for humans
/// and agents; the same path plus [`MCP_SUFFIX`] is the guest MCP endpoint.
#[must_use]
pub fn join_path(session_id: &str, guest_token: &str) -> String {
    format!("/j/{session_id}/{guest_token}")
}

/// Path of a session's private host page, for [`RelayMessage::Opened`].
#[must_use]
pub fn host_path(session_id: &str, host_token: &str) -> String {
    format!("/h/{session_id}/{host_token}")
}

/// Appended to a join link to get its MCP endpoint.
pub const MCP_SUFFIX: &str = "/mcp";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_says_inbox_only_when_it_is_and_old_hosts_mean_session() -> Result<(), serde_json::Error>
    {
        let session = HostMessage::Done {
            request_id: 3,
            outcome: Outcome::Done,
            delivery: Delivery::Session,
            refusal: None,
        };
        let json = serde_json::to_string(&session)?;
        assert!(
            !json.contains("delivery"),
            "older relays see what they know: {json}"
        );
        let old = r#"{"type":"done","request_id":3,"outcome":"done"}"#;
        assert_eq!(serde_json::from_str::<HostMessage>(old)?, session);
        let inbox = HostMessage::Done {
            request_id: 3,
            outcome: Outcome::Done,
            delivery: Delivery::Inbox,
            refusal: None,
        };
        let json = serde_json::to_string(&inbox)?;
        assert!(json.contains(r#""delivery":"inbox""#), "{json}");
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, inbox);
        Ok(())
    }

    #[test]
    fn usage_reports_are_tagged_json() -> Result<(), serde_json::Error> {
        let usage = HostMessage::Usage {
            guest: "g2".into(),
            usage: GuestUsage {
                prompts: 1,
                ..GuestUsage::default()
            },
        };
        let json = serde_json::to_string(&usage)?;
        assert!(json.contains(r#""type":"usage""#), "{json}");
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, usage);
        Ok(())
    }

    #[test]
    fn refusals_are_optional_and_name_what_refused() -> Result<(), serde_json::Error> {
        let done = HostMessage::Done {
            request_id: 4,
            outcome: Outcome::NotAllowed,
            delivery: Delivery::Session,
            refusal: Some(Refusal::Rule {
                rule: "no-push".into(),
            }),
        };
        let json = serde_json::to_string(&done)?;
        assert!(
            json.contains(r#""refusal":{"kind":"rule","rule":"no-push"}"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, done);
        let budget = Refusal::Budget {
            budget: Budget::RequestsPerMinute,
            limit: 6,
        };
        let json = serde_json::to_string(&budget)?;
        assert_eq!(
            json,
            r#"{"kind":"budget","budget":"requests_per_minute","limit":6}"#
        );
        let mode = HostMessage::GuestMode {
            guest: "g2".into(),
            mode: None,
        };
        let json = serde_json::to_string(&mode)?;
        assert_eq!(json, r#"{"type":"guest_mode","guest":"g2","mode":null}"#);
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, mode);
        Ok(())
    }

    #[test]
    fn room_messages_are_tagged_json() -> Result<(), serde_json::Error> {
        for message in [
            HostMessage::RoomPost { text: "hi".into() },
            HostMessage::RoomMute {
                guest: "g2".into(),
                muted: true,
            },
            HostMessage::RoomOpen { open: false },
        ] {
            let json = serde_json::to_string(&message)?;
            assert!(json.contains(r#""type":"room_"#), "{json}");
            assert_eq!(serde_json::from_str::<HostMessage>(&json)?, message);
        }
        let posted = RelayMessage::Room {
            message: RoomMessage {
                id: 1,
                secs: 3,
                author: crate::room::Author::Host,
                text: "hi".into(),
            },
        };
        let json = serde_json::to_string(&posted)?;
        assert!(
            json.starts_with(r#"{"type":"room","message":{"id":1"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<RelayMessage>(&json)?, posted);
        assert_eq!(
            serde_json::to_string(&GuestTool::RoomPost)?,
            r#""room_post""#
        );
        Ok(())
    }

    #[test]
    fn host_open_is_tagged_json() -> Result<(), serde_json::Error> {
        let open = HostMessage::Open {
            mode: Mode::Auto,
            ttl_secs: 60,
            size: TermSize { cols: 80, rows: 24 },
            label: "claude".into(),
            view: View::Conversation,
            admit: None,
            recorded: false,
            reviewers: false,
            host_page: false,
        };
        let json = serde_json::to_string(&open)?;
        assert!(
            !json.contains("host_page"),
            "older relays see what they know"
        );
        assert!(json.contains("\"type\":\"open\""));
        assert!(json.contains("\"mode\":\"auto\""));
        assert!(!json.contains("admit"), "left out unless set: {json}");
        assert!(!json.contains("recorded"), "left out when false: {json}");
        assert!(
            !json.contains("reviewers"),
            "older relays see what they know"
        );
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, open);
        let once = HostMessage::Open {
            mode: Mode::ReadOnly,
            ttl_secs: 60,
            size: TermSize { cols: 80, rows: 24 },
            label: "claude".into(),
            view: View::Screen,
            admit: Some(1),
            recorded: false,
            host_page: false,
            reviewers: false,
        };
        let json = serde_json::to_string(&once)?;
        assert!(json.contains("\"admit\":1"), "{json}");
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, once);
        let recorded = HostMessage::Open {
            mode: Mode::Auto,
            ttl_secs: 60,
            size: TermSize { cols: 80, rows: 24 },
            label: "claude".into(),
            view: View::Screen,
            recorded: true,
            admit: None,
            reviewers: false,
            host_page: false,
        };
        let json = serde_json::to_string(&recorded)?;
        assert!(json.contains("\"recorded\":true"), "{json}");
        assert_eq!(serde_json::from_str::<HostMessage>(&json)?, recorded);
        // A relay that predates recording never confirms it.
        let old: RelayMessage =
            serde_json::from_str(r#"{"type":"opened","session_id":"s","join_path":"/j/s/t"}"#)?;
        assert!(matches!(
            old,
            RelayMessage::Opened {
                recorded: false,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn host_pages_are_opt_in_and_older_relays_offer_none() -> Result<(), serde_json::Error> {
        let old = r#"{"type":"opened","session_id":"s","join_path":"/j/s/t"}"#;
        assert_eq!(
            serde_json::from_str::<RelayMessage>(old)?,
            RelayMessage::Opened {
                session_id: "s".into(),
                join_path: "/j/s/t".into(),
                review_path: None,
                host_path: None,
                recorded: false,
            }
        );
        let command = RelayMessage::PageCommand {
            command: PageCommand::SetMode { mode: Mode::Ask },
        };
        let json = serde_json::to_string(&command)?;
        assert!(json.contains(r#""command":"set_mode""#), "{json}");
        assert_eq!(serde_json::from_str::<RelayMessage>(&json)?, command);
        assert_eq!(host_path("s", "h"), "/h/s/h");
        Ok(())
    }

    #[test]
    fn requests_from_older_relays_have_no_guest() -> Result<(), serde_json::Error> {
        let old = r#"{"type":"input","request_id":3,"input":{"kind":"interrupt"}}"#;
        assert_eq!(
            serde_json::from_str::<RelayMessage>(old)?,
            RelayMessage::Input {
                request_id: 3,
                input: Input::Interrupt,
                guest: None,
            }
        );
        Ok(())
    }

    #[test]
    fn reviewer_fields_are_optional_both_ways() -> Result<(), serde_json::Error> {
        let old = r#"{"type":"opened","session_id":"s","join_path":"/j/s/t"}"#;
        let RelayMessage::Opened { review_path, .. } = serde_json::from_str(old)? else {
            return Err(serde::de::Error::custom("not opened"));
        };
        assert_eq!(review_path, None);
        assert_eq!(
            serde_json::to_string(&HostMessage::TurnEnded)?,
            r#"{"type":"turn_ended"}"#
        );
        let open = r#"{"type":"open","mode":"ask","ttl_secs":60,"size":{"cols":80,"rows":24},"label":"x","reviewers":true}"#;
        assert!(matches!(
            serde_json::from_str::<HostMessage>(open)?,
            HostMessage::Open {
                reviewers: true,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn audit_entries_round_trip() -> Result<(), serde_json::Error> {
        let audit = RelayMessage::Audit {
            entry: AuditEntry {
                seq: 3,
                node_origin: None,
                secs: 12,
                guest: Some(Guest {
                    id: "g1".into(),
                    name: "Alex".into(),
                    client: "claude-code".into(),
                    role: crate::guest::Role::Guest,
                }),
                from: "203.0.113.7".into(),
                event: AuditEvent::Call {
                    tool: Some(GuestTool::ReadScreen),
                    outcome: CallOutcome::Ok,
                    request_bytes: 80,
                    response_bytes: 2_000,
                    path: None,
                },
            },
        };
        let json = serde_json::to_string(&audit)?;
        assert!(json.contains("\"tool\":\"read_screen\""), "{json}");
        assert!(json.contains("\"kind\":\"call\""), "{json}");
        assert!(
            !json.contains("path"),
            "older hosts see what they know: {json}"
        );
        assert_eq!(serde_json::from_str::<RelayMessage>(&json)?, audit);
        Ok(())
    }
}
