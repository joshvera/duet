//! `duet mcp`: a stdio MCP server that lets the agent running it share its
//! own session, whatever the harness: see `source` for what it finds.
//!
//! It is a two-way peer (`mcp_peer`): besides answering tool calls, it asks
//! the person through the client's own dialog (`elicit`) when the client
//! supports MCP elicitation forms.

use std::{sync::Arc, time::Duration};

use duet_protocol::{Mode, code::CodeAccess};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::BufReader, sync::mpsc, task::JoinHandle};

use crate::{
    Route, Transport,
    audit::AuditLog,
    catalog::{self, DuetCommand, MAX_TTL_MINUTES},
    channel,
    client_source::{self, Feed},
    elicit::Elicitation,
    guests, handoff, harness,
    host::{self, Event},
    inbox::Inbox,
    invite,
    mcp_peer::{Client, Peer},
    opencode::FormSurface,
    pair::Pair,
    reviews::{self, ReviewLog},
    rights::{self, Rights},
    room::{self, Room},
    sink::Sink,
    source::{self, Context, Kind, Source},
    specialist,
    surface::{Supervisor, Surface},
    usage::{self, Ledger},
};

mod display;
mod joined;
mod reply;

use reply::{
    NO_INBOX, NO_REVIEWERS, already_shared, error_result, guest_link, host_link_note, inbox_note,
    ok, read_inbox, recording_note, reviews_note, shared,
};

/// Longest text one `share_post` call adds.
const MAX_POST: usize = 8_000;

/// How long `share_wait` waits by default, and at most.
const DEFAULT_WAIT_SECS: u64 = 30;
const MAX_WAIT_SECS: u64 = 60;

struct Active {
    label: String,
    kind: Kind,
    /// How guests read and write, for `share_status`.
    about: String,
    /// Where the person sees and answers guest input, for the reply.
    approvals: &'static str,
    inbox: Option<Inbox>,
    /// The conversation an inbox share shows, written with `share_post`.
    posts: String,
    /// Whether guests may read the repository's code.
    code: CodeAccess,
    ttl: Duration,
    link: Option<String>,
    /// The person's name, for whose session the paste block says it is.
    host_name: Option<String>,
    /// The recording file, when recording.
    recording: Option<std::path::PathBuf>,
    review_link: Option<String>,
    reviews: ReviewLog,
    /// An owner-only file holding the private host page's link. The link
    /// itself never goes in a tool reply: guests may read this agent's
    /// conversation or screen.
    host_link_file: Option<invite::OwnerFile>,
    /// On a share with reviewers, an owner-only file holding the guests'
    /// paste block: reviewers read this agent's conversation, and the
    /// guest link would let them join as guests.
    guest_block_file: Option<invite::OwnerFile>,
    audit: AuditLog,
    /// What guests' prompts cost, and their caps.
    ledger: Ledger,
    /// The share's mode and each guest's rights, as the link checks them.
    rights: Rights,
    /// Where the person is asked before guests get more rights.
    supervisor: Supervisor,
    room: Room,
    events: mpsc::Sender<Event>,
    closer: host::Closer,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Active {
    fn rights(&self) -> rights::tools::Share<'_> {
        rights::tools::Share {
            events: &self.events,
            rights: &self.rights,
            supervisor: &self.supervisor,
        }
    }

    /// End the share, and give the link time to close it and finish its
    /// recording: returning first would drop the link mid-write.
    async fn stop(self) {
        self.closer.within(crate::share::CLOSE);
        let _ = self.events.send(Event::Stop).await;
        let _ = tokio::time::timeout(crate::share::CLOSE, self.task).await;
    }
}

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    pair: Option<String>,
    mode: Option<Mode>,
    ttl_minutes: Option<u64>,
    via: Option<Transport>,
    tailnet_node: Option<duet_protocol::identity::StableNodeId>,
    code: Option<CodeAccess>,
    max_guest_tokens: Option<u64>,
    max_guest_cost_usd: Option<f64>,
    record: Option<bool>,
    /// Also a reviewer link.
    #[serde(default)]
    reviewer: bool,
}

impl CreateArgs {
    fn preset(&mut self) -> anyhow::Result<Option<Pair>> {
        let Some(name) = self.pair.take() else {
            return Ok(None);
        };
        let pair = Pair::new(name)?.via(self.via.unwrap_or(Pair::VIA))?;
        anyhow::ensure!(
            self.mode.is_none_or(|mode| mode == Pair::MODE)
                && self.ttl_minutes.is_none_or(|ttl| ttl == Pair::MINUTES)
                && self.record.is_none_or(|record| record == Pair::RECORD)
                && !self.reviewer,
            "pair requires mode read-only, via sheprd or tailnet, ttl_minutes 120, record true and no reviewer"
        );
        self.mode = Some(Pair::MODE);
        self.ttl_minutes = Some(Pair::MINUTES);
        self.via.get_or_insert(Pair::VIA);
        self.record = Some(Pair::RECORD);
        Ok(Some(pair))
    }
}

pub(crate) async fn run(relay: Route) -> anyhow::Result<()> {
    let (peer, mut incoming) = Peer::spawn(BufReader::new(tokio::io::stdin()), tokio::io::stdout());
    let mut active: Option<Active> = None;
    let mut asks = specialist::Asks::default();
    // A share this agent joined as a guest, with `join`.
    let mut joined: Option<joined::Joined> = None;
    let feed = Feed::default();
    // Requests are served one at a time; the peer keeps reading meanwhile,
    // so answers to duet's own questions arrive while a tool call waits.
    while let Some(message) = incoming.recv().await {
        let Ok(request) = serde_json::from_value::<Request>(message) else {
            continue;
        };
        let Some(id) = request.id else {
            if request.method == "notifications/cancelled" {
                asks.cancel(&request.params["requestId"]);
            }
            notification(&peer, &feed, &request);
            continue;
        };
        if request.method == "tools/call" && request.params["name"] == "ask_specialist" {
            let arguments = request
                .params
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Null);
            asks.start(
                id,
                relay.clone(),
                peer.clone(),
                // A specialist only reads: it sends no prompts to count.
                context(
                    &peer,
                    &feed,
                    Ledger::new(duet_protocol::usage::Cap::default()),
                ),
                arguments,
            );
            continue;
        }
        let result = match request.method.as_str() {
            "initialize" => {
                let client = Client::from_initialize(&request.params);
                let reply = initialize(&request.params, client.command);
                peer.set_client(client);
                Ok(reply)
            },
            "ping" => Ok(json!({})),
            "logging/setLevel" => {
                peer.set_log_level(request.params["level"].as_str().unwrap_or("info"));
                Ok(json!({}))
            },
            "tools/list" => Ok(json!({ "tools": tool_list(joined.as_ref()) })),
            "prompts/list" => Ok(json!({ "prompts": catalog::prompts() })),
            "prompts/get" => {
                let name = request.params["name"].as_str().unwrap_or_default();
                catalog::prompt(peer.client().command, name, &request.params["arguments"])
                    .ok_or_else(|| format!("unknown prompt `{name}`"))
            },
            "tools/call"
                if let Some(result) = joined::call(&peer, &mut joined, &request.params).await =>
            {
                Ok(result)
            },
            "tools/call" => {
                let name = request.params["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let mut result = call(&relay, &peer, &feed, &mut active, request.params).await;
                let waiting = active
                    .as_ref()
                    .and_then(|share| share.inbox.as_ref())
                    .map_or(0, Inbox::len);
                let unread = active.as_ref().map_or(0, |share| share.reviews.unread());
                let notes = [inbox_note(&name, waiting), reviews_note(&name, unread)];
                if let Some(content) = result["content"].as_array_mut() {
                    for note in notes.into_iter().flatten() {
                        content.push(json!({ "type": "text", "text": note }));
                    }
                }
                Ok(result)
            },
            other => Err(format!("unknown method `{other}`")),
        };
        peer.reply(id, result).await;
    }
    if let Some(active) = active {
        active.stop().await;
    }
    if let Some(share) = joined {
        share.leave().await;
    }
    Ok(())
}

/// duet's own tools, `join` and `leave`, and the guest tools of a share
/// joined with `join`.
fn tool_list(joined: Option<&joined::Joined>) -> Value {
    let mut tools = catalog::tools();
    if let Some(list) = tools.as_array_mut() {
        list.extend(joined::tools());
        list.extend(
            joined
                .into_iter()
                .flat_map(|share| share.tools().iter().cloned()),
        );
    }
    tools
}

/// Notifications from the client: a conversation snapshot from a client
/// that said it sends them; everything else is ignored.
fn notification(peer: &Peer, feed: &Feed, request: &Request) {
    let client = peer.client();
    if request.method == client_source::CONVERSATION && client.feeds_source {
        feed.apply(&client_label(&client), &request.params);
    }
}

/// What a client that feeds its conversation is called in the share.
fn client_label(client: &Client) -> String {
    let name = client
        .name
        .as_deref()
        .map(duet_protocol::guest::clean_name)
        .unwrap_or_default();
    if name.is_empty() {
        "agent".into()
    } else {
        name
    }
}

/// MCP revisions `duet mcp` answers with, newest first. Claude Code does not
/// register a channel server that connects on 2026-07-28 or later, so a
/// newer or unknown request gets the newest of these.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn protocol_version(requested: Option<&str>) -> &'static str {
    PROTOCOL_VERSIONS
        .into_iter()
        .find(|known| requested == Some(*known))
        .unwrap_or(PROTOCOL_VERSIONS[0])
}

fn initialize(params: &Value, command: DuetCommand) -> Value {
    let version = protocol_version(params.get("protocolVersion").and_then(Value::as_str));
    json!({
        "protocolVersion": version,
        // Claude Code delivers channel events only when the session loads
        // this server as a channel; other clients ignore the capability.
        // `logging`: notes for the person go out as `notifications/message`.
        "capabilities": {
            // `listChanged`: a share joined with `join` adds its guest tools.
            "tools": { "listChanged": true },
            "prompts": {},
            "logging": {},
            "experimental": { (channel::CAPABILITY): {} },
        },
        "serverInfo": { "name": "duet", "version": env!("CARGO_PKG_VERSION") },
        "instructions": catalog::instructions(command),
    })
}

async fn call(
    relay: &Route,
    peer: &Peer,
    feed: &Feed,
    active: &mut Option<Active>,
    params: Value,
) -> Value {
    if active
        .as_ref()
        .is_some_and(|share| share.task.is_finished())
    {
        *active = None;
    }
    let name = params["name"].as_str().unwrap_or_default();
    if name == "specialists" {
        return specialist::list();
    }
    match name {
        "share" => {
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args: CreateArgs = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => return error_result(format!("bad arguments: {error}")),
            };
            if let Some(share) = active.as_ref() {
                if args.pair.is_some() {
                    return error_result(
                        "Pairing requires a fresh share. Call share_stop first.".into(),
                    );
                }
                return already_shared(share, args.reviewer);
            }
            match create(relay, peer, feed, args).await {
                Ok(share) => {
                    let text = shared(&share);
                    *active = Some(share);
                    ok(text)
                },
                Err(error) => error_result(format!("{error:#}")),
            }
        },
        "share_status" => ok(match active.as_ref() {
            Some(share) => format!(
                "Shared as {} ({}, code {}) {}{}\nHow it works: {}.{}{}\n{}",
                share.label,
                share.rights.share_mode(),
                share.code,
                guest_link(share),
                share
                    .review_link
                    .as_deref()
                    .map(|link| format!("\nReviewer link: {link}"))
                    .unwrap_or_default(),
                share.about,
                recording_note(share.recording.as_deref()),
                host_link_note(share),
                share.ledger.report(),
            ),
            None => "Not shared.".into(),
        }),
        "share_cap" => match active.as_ref() {
            Some(share) => {
                match usage::tool::set_cap(&share.rights(), &share.ledger, &params["arguments"])
                    .await
                {
                    Ok(text) => ok(text),
                    Err(message) => error_result(message),
                }
            },
            None => ok("Not shared.".into()),
        },
        "share_inbox" => match active.as_ref().and_then(|share| share.inbox.as_ref()) {
            Some(inbox) => read_inbox(inbox),
            None => error_result(NO_INBOX.into()),
        },
        "share_wait" => {
            let Some(inbox) = active.as_ref().and_then(|share| share.inbox.clone()) else {
                return error_result(NO_INBOX.into());
            };
            let secs = params["arguments"]["timeout_secs"]
                .as_u64()
                .unwrap_or(DEFAULT_WAIT_SECS)
                .clamp(1, MAX_WAIT_SECS);
            if inbox.wait(Duration::from_secs(secs)).await {
                read_inbox(&inbox)
            } else {
                ok("No guest messages yet; call share_wait again to keep waiting.".into())
            }
        },
        "share_reviews" => match active.as_ref() {
            Some(share) if share.review_link.is_some() => ok(share.reviews.report()),
            Some(_) => error_result(NO_REVIEWERS.into()),
            None => ok("Not shared.".into()),
        },
        "share_forward_review" => {
            let Some(share) = active.as_ref().filter(|share| share.review_link.is_some()) else {
                return error_result(NO_REVIEWERS.into());
            };
            let Some(id) = params["arguments"]["id"].as_u64() else {
                return error_result("Say which note: its number from share_reviews.".into());
            };
            forward_review(share, id).await
        },
        "share_audit" => match active.as_ref() {
            Some(share) => ok(share.audit.report()),
            None => ok("Not shared.".into()),
        },
        "share_post" => {
            let Some(share) = active.as_mut().filter(|share| share.kind == Kind::Inbox) else {
                return error_result(
                    "Nothing to post: this share already shows the session itself.".into(),
                );
            };
            let text: String = params["arguments"]["text"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(MAX_POST)
                .collect();
            share.posts.push_str(&text);
            share.posts.push_str("\n\n");
            let posts = Event::Conversation {
                text: share.posts.clone(),
                idle: None,
            };
            // The agent posts when it is done with a step: a turn for
            // reviewers waiting on one.
            let _ = share.events.send(posts).await;
            let _ = share.events.send(Event::TurnEnded).await;
            ok("Posted for your guests.".into())
        },
        "share_guests" => match active.as_ref() {
            Some(share) => match guests::list(&share.events).await {
                Ok(list) => ok(rights::tools::describe_list(
                    &list,
                    &share.rights,
                    Some(&share.ledger),
                )),
                Err(message) => error_result(message),
            },
            None => ok("Not shared.".into()),
        },
        "share_guest_mode" | "share_limits" | "share_rules" => {
            let Some(share) = active.as_ref() else {
                return ok("Not shared.".into());
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let share = share.rights();
            let done = match name {
                "share_guest_mode" => match serde_json::from_value(arguments) {
                    Ok(args) => rights::tools::guest_mode(&share, args).await,
                    Err(error) => Err(format!("bad arguments: {error}")),
                },
                "share_limits" => match serde_json::from_value(arguments) {
                    Ok(budget) => rights::tools::limits(&share, budget).await,
                    Err(error) => Err(format!("bad arguments: {error}")),
                },
                _ => match serde_json::from_value(arguments) {
                    Ok(spec) => rights::tools::rules(&share, &spec).await,
                    Err(error) => Err(format!("bad arguments: {error}")),
                },
            };
            match done {
                Ok(text) => ok(text),
                Err(message) => error_result(message),
            }
        },
        "share_invite" | "share_revoke" => {
            let Some(share) = active.as_ref() else {
                return error_result("Not shared.".into());
            };
            let issue = name == "share_invite";
            let field = if issue { "name" } else { "invite" };
            let Some(query) = params["arguments"][field].as_str() else {
                return error_result(format!("Missing {field}."));
            };
            let pin = match params["arguments"].get("tailnet_node") {
                Some(value) if issue => match serde_json::from_value(value.clone()) {
                    Ok(pin) => Some(pin),
                    Err(_) => return error_result("Invalid tailnet_node.".into()),
                },
                _ => None,
            };
            match host::invites::control(&share.events, issue, query, pin).await {
                Ok(text) => ok(text),
                Err(message) => error_result(message),
            }
        },
        "share_kick" => {
            let Some(share) = active.as_ref() else {
                return ok("Not shared.".into());
            };
            let Some(query) = params["arguments"]["guest"].as_str() else {
                return error_result("Say which guest: a name or an id from share_guests.".into());
            };
            match guests::kick(&share.events, &share.rights, query).await {
                Ok(text) => ok(text),
                Err(message) => error_result(message),
            }
        },
        "share_lock" => {
            let Some(share) = active.as_ref() else {
                return ok("Not shared.".into());
            };
            let locked = params["arguments"]["locked"].as_bool().unwrap_or(true);
            if let Err(message) = rights::tools::unlock(&share.rights(), locked).await {
                return error_result(message);
            }
            if let Err(message) = guests::lock(&share.events, locked).await {
                return error_result(message);
            }
            ok(if locked {
                "Closed to new guests: the link no longer lets anyone new in. Guests already \
                 connected stay; share_kick removes one."
            } else {
                "Open to new guests again: the link works for anyone who has it."
            }
            .into())
        },
        "share_handoff" => {
            let Some(share) = active.as_ref() else {
                return error_result("Not shared: share first, then hand off to a guest.".into());
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args: handoff::Args = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => return error_result(format!("bad arguments: {error}")),
            };
            match handoff::offer(&share.events, &share.supervisor, &share.label, args).await {
                Ok(text) => ok(text),
                Err(message) => error_result(message),
            }
        },
        "share_room_post" | "share_room_read" | "share_room_mute" | "share_room_close" => {
            let Some(share) = active.as_ref() else {
                return ok("Not shared.".into());
            };
            let arguments = &params["arguments"];
            if let Err(message) =
                rights::tools::room_change(&share.rights(), &share.room, name, arguments).await
            {
                return error_result(message);
            }
            match room::tool(name, &share.events, &share.room, arguments).await {
                Ok(text) => ok(text),
                Err(message) => error_result(message),
            }
        },
        "share_stop" => match active.take() {
            Some(share) => {
                share.stop().await;
                ok("Sharing stopped; the link no longer works.".into())
            },
            None => ok("Not shared.".into()),
        },
        other => error_result(format!("unknown tool `{other}`")),
    }
}

/// Ask the person whether to send review note `id` into the session, and
/// deliver it on a yes. The agent asks; only the person decides.
async fn forward_review(share: &Active, id: u64) -> Value {
    let Some(asked) = share.reviews.forwarding(id) else {
        return error_result(format!("No review note #{id}: see share_reviews."));
    };
    let (reply, answer) = tokio::sync::oneshot::channel();
    if share
        .events
        .send(Event::Forward { asked, reply })
        .await
        .is_err()
    {
        return error_result("The share ended.".into());
    }
    match answer.await {
        Ok((outcome, delivery)) => match reviews::forwarded(outcome, delivery) {
            Ok(text) => ok(text),
            Err(text) => error_result(text),
        },
        Err(_) => error_result("The share ended.".into()),
    }
}

/// Where the user sees and answers guest input, for the `share` reply.
fn approvals(kind: Kind, takes_input: bool, elicits: bool, pane: bool) -> &'static str {
    if !takes_input {
        return "This opencode (1.x) cannot show guest input to the user, so guests can read what \
                you post but not send. opencode 2, or opencode run in a tmux or Herdr pane, can \
                take guest prompts.";
    }
    if kind == Kind::SheprdChat {
        return "Guest prompts wait for the user's approval in Sheprd, on desktop and phone; a \
                `duet approve` pane below this one answers mode requests.";
    }
    match (elicits, pane) {
        (true, true) => {
            "Guest input waits for the user's answer here, as a duet question in this harness \
             (a `duet approve` pane below this one also shows it): nothing reaches you unless the \
             user saw it and said yes."
        },
        (true, false) => {
            "Guest input waits for the user's answer here, as a duet question in this harness: \
             nothing reaches you unless the user saw it and said yes."
        },
        (false, true) => {
            "A `duet approve` pane opened below this one: guest input waits for the user there, \
             and is refused while nobody watches it."
        },
        (false, false) => {
            "Nothing here can show guest input to the user (no approval pane, and this harness \
             does not show MCP questions, or answers them itself with its approvals off), so \
             guests can read but not send."
        },
    }
}

/// What finding the session to share needs to know about the client.
fn context(peer: &Peer, feed: &Feed, ledger: Ledger) -> Context {
    let client = peer.client();
    Context {
        client_version: client.version.clone(),
        notifications: peer.sender(),
        client_feed: client
            .feeds_source
            .then(|| feed.connect(peer.clone(), client_label(&client))),
        ledger,
    }
}

async fn create(
    relay: &Route,
    peer: &Peer,
    feed: &Feed,
    mut args: CreateArgs,
) -> anyhow::Result<Active> {
    let pair = args.preset()?;
    let mode = args.mode.unwrap_or(Mode::ReadOnly);
    let code = agent_code_access(args.code);
    let cap = usage::tool::cap_of(args.max_guest_tokens, args.max_guest_cost_usd)
        .map_err(anyhow::Error::msg)?;
    let ledger = Ledger::new(cap);
    let ttl = Duration::from_secs(args.ttl_minutes.unwrap_or(30).clamp(1, MAX_TTL_MINUTES) * 60);
    let client = peer.client();
    let source = Source::detect(&context(peer, feed, ledger.clone())).await?;
    ledger
        .measurable(&cap)
        .map_err(|message| anyhow::anyhow!("not shared: {message}"))?;
    let mut via = relay.via(args.via.unwrap_or_else(|| relay.transport()))?;
    if let Some(pin) = args.tailnet_node {
        let host::Via::Tailnet(expected) = &mut via else {
            anyhow::bail!("tailnet_node requires tailnet")
        };
        anyhow::ensure!(
            expected.as_ref().is_none_or(|id| id == &pin),
            "conflicting tailnet node pins"
        );
        *expected = Some(pin);
    }
    let (events_tx, events_rx) = mpsc::channel(256);
    // The person is asked in the harness's own dialog when it has one
    // (opencode's session forms, else MCP elicitation), then in a
    // `duet approve` pane beside the agent when it runs in a pane (a Sheprd
    // chat does too). With none, or a source that cannot show input at
    // all, guest input is refused.
    let mut surfaces: Vec<Arc<dyn Surface>> = Vec::new();
    if source.takes_input {
        if let Sink::Opencode(session) = &source.sink {
            surfaces.push(Arc::new(FormSurface::new(session.clone()).await));
        }
        // A harness that answers its questions itself (Codex with
        // approvals off) never shows them: it is no surface.
        if client.elicitation_form
            && !harness::detect().is_some_and(|found| found.answers_questions_itself())
        {
            let inbox = source.inbox().is_some();
            surfaces.push(Arc::new(Elicitation::new(peer.clone(), inbox)));
        }
    }
    let elicits = surfaces.iter().any(|surface| surface.reach().asks);
    let person_pane =
        match source.takes_input || matches!(via, host::Via::Sheprd(_) | host::Via::Tailnet(_)) {
            true => source::person_pane(harness::detect().as_ref()).await,
            false => None,
        };
    let pane = person_pane.is_some();
    let mut starting = display::prepare(
        &via,
        pair.as_ref(),
        &source.label,
        person_pane.as_ref(),
        &mut surfaces,
        &events_tx,
    )
    .await?;
    let offer = match &pair {
        Some(pair) => pair.offer(code),
        None => host::Offer {
            reviewers: args.reviewer,
            code,
            ..Default::default()
        },
    };
    let mut link = host::open(
        &via,
        mode,
        ttl,
        source.size,
        &source.label,
        source.view,
        offer,
        args.record
            .unwrap_or(false)
            .then(crate::recording::Store::open)
            .transpose()?,
    )
    .await?;
    let join_link = link.join_link.clone();
    let recording = link.recording.clone();
    let review_link = link.review_link.clone();
    let reviews = link.reviews.clone();
    let host_link_file = match &link.host_link {
        Some(host_link) => Some(invite::OwnerFile::host_page(host_link)?),
        None => None,
    };
    let host_name = crate::person::name().await;
    // Other invite holders can see this conversation. Never publish the
    // first credential (which may have the pairing grant) into it.
    let mut guest_block_file =
        if review_link.is_some() || matches!(via, host::Via::Sheprd(_) | host::Via::Tailnet(_)) {
            Some(invite::OwnerFile::guest_block(&invite::banner(
                &source.label,
                mode,
                ttl,
                &join_link,
                host_name.as_deref(),
            ))?)
        } else {
            None
        };
    let audit = link.audit.clone();
    let rights = link.rights.clone();
    let room = link.room.clone();

    if starting.is_none()
        && let Some(found) = &person_pane
    {
        let pane = display::approval_pane(found, Some(&join_link), &events_tx).await?;
        surfaces.push(pane.surface.clone());
        starting = Some(pane);
    }
    if let Some(pane) = starting {
        pane.started(&join_link);
    }
    link.pair = pair;
    let supervisor = supervisor(surfaces, link.page_surface(), source.takes_input);
    let delivery = link.first_file(&supervisor, &mut guest_block_file)?;
    source.start_feed(events_tx.clone());
    let closer = link.closer();
    let mut task = tokio::spawn(link.run(
        events_rx,
        events_tx.clone(),
        source.sink.clone(),
        supervisor.clone(),
        ledger.clone(),
    ));
    // A receipt can outlast a short share. Serve guests in the meantime.
    tokio::select! {
        biased;
        _ = &mut task => {
            anyhow::bail!("Share ended during invite delivery.");
        },
        () = delivery => {},
    }
    Ok(Active {
        host_name,
        label: source.label.clone(),
        kind: source.kind,
        about: source.describe(),
        approvals: approvals(source.kind, source.takes_input, elicits, pane),
        inbox: source.inbox(),
        posts: String::new(),
        code,
        ttl,
        link: (!matches!(via, host::Via::Sheprd(_) | host::Via::Tailnet(_))).then_some(join_link),
        recording,
        review_link,
        reviews,
        host_link_file,
        guest_block_file,
        audit,
        ledger,
        rights,
        supervisor,
        room,
        events: events_tx,
        closer,
        task,
    })
}

/// Code access a share started by the agent gets. The model asks for it,
/// so a prompt injection could too: `on` is taken as `ask`, and the person
/// still approves each guest's first read. Only `duet share --code on`, the
/// person's own command line, lets every guest read unasked.
fn agent_code_access(asked: Option<CodeAccess>) -> CodeAccess {
    match asked {
        Some(CodeAccess::Off) => CodeAccess::Off,
        Some(CodeAccess::Ask | CodeAccess::On) | None => CodeAccess::Ask,
    }
}

/// The host page, while open, is asked alongside `surfaces`; never for a
/// source that cannot show guest input at all, whose input stays refused.
fn supervisor(
    surfaces: Vec<Arc<dyn Surface>>,
    page: Option<Arc<dyn Surface>>,
    takes_input: bool,
) -> Supervisor {
    Supervisor::new(surfaces).with_companion(page.filter(|_| takes_input))
}

#[cfg(test)]
mod tests {
    use duet_protocol::{Input, wire::HostMessage};

    use super::*;
    use crate::{
        host::Answer,
        page::Page,
        surface::{Asked, Request as Asking},
    };

    #[test]
    fn an_agent_cannot_open_the_code_without_the_person() -> anyhow::Result<()> {
        assert_eq!(agent_code_access(None), CodeAccess::Ask);
        assert_eq!(agent_code_access(Some(CodeAccess::Off)), CodeAccess::Off);
        assert_eq!(
            agent_code_access(Some(CodeAccess::On)),
            CodeAccess::Ask,
            "a prompt injection asking for on still asks the person"
        );
        let args: CreateArgs = serde_json::from_value(json!({ "code": "off" }))?;
        assert_eq!(args.code, Some(CodeAccess::Off));
        Ok(())
    }

    #[test]
    fn opencode_1_shares_say_guests_cannot_send() {
        let text = approvals(Kind::Inbox, false, true, true);
        assert!(text.contains("guests can read what you post but not send"));
        assert!(approvals(Kind::Transcript, true, true, false).contains("as a duet question"));
    }

    #[tokio::test]
    async fn the_host_page_cannot_approve_input_a_source_refuses() {
        let (page, mut out) = Page::new();
        page.set_open(true);
        let asked = Asked {
            who: "guest Bob (codex, g2)".into(),
            request: Asking::Input(Input::Prompt {
                text: "run the tests".into(),
            }),
        };
        let page: Arc<dyn Surface> = Arc::new(page);
        let refusing = supervisor(Vec::new(), Some(page.clone()), false);
        let refused = tokio::time::timeout(Duration::from_secs(1), refusing.ask(&asked)).await;
        assert!(matches!(refused, Ok(Answer::Unavailable)), "{refused:?}");
        assert!(out.try_recv().is_err(), "the page was asked");
        let taking = supervisor(Vec::new(), Some(page), true);
        drop(taking.ask(&asked));
        assert!(
            matches!(out.try_recv(), Ok(HostMessage::PageAsk { .. })),
            "the page is asked when the source takes input"
        );
    }

    #[test]
    fn share_takes_a_transport() -> anyhow::Result<()> {
        let args: CreateArgs = serde_json::from_value(json!({ "via": "sheprd" }))?;
        assert_eq!(args.via, Some(Transport::Sheprd));
        let mut args: CreateArgs =
            serde_json::from_value(json!({"via":"tailnet","pair":"Alice","tailnet_node":"nPeer"}))?;
        assert!(args.preset()?.is_some());
        assert_eq!(args.via, Some(Transport::Tailnet));
        assert_eq!(
            args.tailnet_node,
            Some("nPeer".parse().map_err(anyhow::Error::msg)?)
        );
        assert!(
            serde_json::from_value::<CreateArgs>(json!({"via":"tailnet","tailnet_node":"alice"}))
                .is_err()
        );
        let args: CreateArgs = serde_json::from_value(json!({}))?;
        assert_eq!(args.via, None);
        assert!(!args.reviewer);
        let args: CreateArgs = serde_json::from_value(json!({ "reviewer": true }))?;
        assert!(args.reviewer);
        assert!(serde_json::from_value::<CreateArgs>(json!({ "via": "carrier pigeon" })).is_err());
        let recorded: CreateArgs = serde_json::from_value(json!({ "record": true }))?;
        assert_eq!(recorded.record, Some(true));
        assert!(recording_note(None).is_empty());
        assert!(
            recording_note(Some(std::path::Path::new("/r/x.cast")))
                .contains("Recording to /r/x.cast")
        );
        Ok(())
    }

    #[test]
    fn other_tool_replies_tell_the_agent_about_waiting_messages() {
        assert_eq!(inbox_note("share_status", 0), None);
        assert_eq!(inbox_note("share_inbox", 2), None);
        assert_eq!(inbox_note("share_wait", 1), None);
        let one = inbox_note("share_status", 1).unwrap_or_default();
        assert!(one.starts_with("duet: 1 guest message the user approved waits in share_inbox"));
        let two = inbox_note("share_guests", 2).unwrap_or_default();
        assert!(two.starts_with("duet: 2 guest messages the user approved wait in share_inbox"));
    }

    #[test]
    fn replies_count_unread_reviews_but_never_quote_them() {
        assert_eq!(reviews_note("share_status", 0), None);
        assert_eq!(reviews_note("share_reviews", 3), None);
        let one = reviews_note("share_guests", 1).unwrap_or_default();
        assert!(
            one.starts_with("duet: 1 new review note from a reviewer"),
            "{one}"
        );
    }

    #[test]
    fn a_channel_server_never_agrees_to_the_stateless_revision() {
        let version = |requested: &str| {
            initialize(&json!({ "protocolVersion": requested }), DuetCommand::Slash)["protocolVersion"].clone()
        };
        assert_eq!(version("2025-11-25"), "2025-11-25");
        assert_eq!(version("2025-06-18"), "2025-06-18");
        assert_eq!(version("2026-07-28"), "2025-11-25");
        assert_eq!(version("1999-01-01"), "2025-11-25");
        assert_eq!(
            initialize(&json!({}), DuetCommand::Slash)["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(
            initialize(&json!({}), DuetCommand::Slash)["capabilities"]["experimental"]
                [channel::CAPABILITY],
            json!({})
        );
    }

    #[test]
    fn codex_is_told_to_type_its_skill() {
        let params = json!({ "clientInfo": { "name": "codex-mcp-client", "version": "0.171.0" } });
        let command = Client::from_initialize(&params).command;
        let instructions = initialize(&params, command)["instructions"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(instructions.contains("`$duet inbox`"), "{instructions}");
        assert!(!instructions.contains("/duet"), "{instructions}");
    }
}
