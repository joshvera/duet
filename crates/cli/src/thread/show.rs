//! Entries as text and as JSON. What a teammate wrote is untrusted: it can
//! neither move the cursor nor pass for a line of duet's own.

use std::{collections::BTreeMap, fmt::Write as _};

use anyhow::Context;
use duet_protocol::thread::{
    Hash, MemberId,
    body::{Content, EndReason, Source, ToolStatus},
    public::Public,
    state::{Member, Timing},
};
use serde::Serialize;

use super::{
    flows::{self, clean},
    replica::{BodyState, Replica, Shown, Unlogged},
};

pub(crate) type Names = BTreeMap<MemberId, String>;

/// `m2 (Bob)`. The name is the owner's word, the id is the log's.
pub(crate) fn who(names: &Names, member: MemberId) -> String {
    match names.get(&member) {
        Some(name) => format!("{member} ({})", duet_protocol::guest::clean_name(name)),
        None => member.to_string(),
    }
}

/// How long ago, or in how long.
pub(crate) fn distance(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3_600 => format!("{} min", secs / 60),
        3_600..172_800 => format!("{} h", secs / 3_600),
        _ => format!("{} days", secs / 86_400),
    }
}

/// What the log shows about when an entry was written.
pub(crate) fn timing(timing: &Timing, author: MemberId) -> Vec<String> {
    let mut notes: Vec<String> = timing
        .unseen_removals
        .iter()
        .map(|gone| format!("{author} had not seen the removal of {gone} when writing this"))
        .collect();
    if timing.during_removal {
        notes.push(format!("arrived while {author} was being removed"));
    }
    notes
}

/// One entry for a person or as the text that an agent reads. Lines that
/// begin with a number are duet's, and the author's are set in.
pub(crate) fn entry(shown: &Shown, names: &Names, now: u64) -> String {
    let author = shown.entry.header.id.member;
    let mut out = format!(
        "{} {} {}, {} ago{}\n",
        shown.seq,
        who(names, author),
        kind(shown),
        distance(now.saturating_sub(shown.at)),
        if shown.late {
            ", late: its turn was over"
        } else {
            ""
        },
    );
    for note in timing(&shown.timing, author) {
        out.push_str(&format!("  ! {note}\n"));
    }
    if let Some(text) = text(shown, names) {
        for line in text.lines() {
            out.push_str(&format!("    {}\n", clean(line)));
        }
    }
    out
}

fn kind(shown: &Shown) -> &'static str {
    match (&shown.entry.header.public, shown.content()) {
        (Public::Content, Some(content)) => match content {
            Content::Prompt { source, .. } => match source {
                Source::Person => "prompt, typed",
                Source::Automatic => "prompt, automatic",
                Source::Unknown => "prompt, source unknown",
            },
            Content::Reply { .. } => "reply",
            Content::Tool(_) => "tool",
            Content::Note { .. } => "note",
            Content::TurnEnded { .. } => "turn ended",
            Content::Gap { .. } => "gap",
            Content::Unknown => "needs a newer duet",
        },
        (Public::Minor { .. } | Public::Unknown { .. }, _) => "needs a newer duet",
        (public, _) => public.name(),
    }
}

fn text(shown: &Shown, names: &Names) -> Option<String> {
    let missing = match shown.body {
        BodyState::Erased => Some("[erased]"),
        BodyState::Withheld => Some("[withheld by the server]"),
        BodyState::Locked => Some("[no key for this yet]"),
        BodyState::Unreadable => Some("[unreadable]"),
        BodyState::None | BodyState::Open => None,
    };
    if let Some(missing) = missing {
        return Some(missing.into());
    }
    match &shown.entry.header.public {
        Public::MemberAdded { member, .. } => Some(format!("invited {}", who(names, *member))),
        Public::MemberRemoved {
            cancelled, removed, ..
        } => {
            let list = |ids: &[MemberId]| {
                let ids: Vec<String> = ids.iter().map(|id| who(names, *id)).collect();
                ids.join(", ")
            };
            let mut lines = Vec::new();
            if !removed.is_empty() {
                lines.push(format!("removed {}", list(removed)));
            }
            if !cancelled.is_empty() {
                lines.push(format!("cancelled the invite of {}", list(cancelled)));
            }
            Some(lines.join("\n"))
        },
        Public::Redacted { target, .. } => Some(format!("of {}", who(names, target.member))),
        Public::Content => Some(match shown.content() {
            Some(content) => said(&content),
            None => "[unreadable]".into(),
        }),
        _ => None,
    }
}

fn said(content: &Content) -> String {
    match content {
        Content::Prompt { text, .. } | Content::Reply { text, .. } | Content::Note { text, .. } => {
            text.clone()
        },
        Content::Tool(call) => format!(
            "{}{}{}\n{}\n=>\n{}",
            call.name,
            match call.status {
                ToolStatus::Ok => "",
                ToolStatus::Failed => " (failed)",
                ToolStatus::Unknown => " (status unknown)",
            },
            if call.cut { " (cut)" } else { "" },
            call.input,
            call.output
        ),
        Content::TurnEnded {
            reason,
            branch,
            commit,
            dirty,
            ..
        } => {
            let reason = match reason {
                EndReason::Finished => "finished",
                EndReason::Interrupted => "interrupted",
                EndReason::TakenOver => "taken over",
                EndReason::Stopped => "stopped",
                EndReason::Unknown => "for a reason that needs a newer duet",
            };
            let mut text = reason.to_owned();
            for part in [branch, commit].into_iter().flatten() {
                text.push_str(&format!(" {part}"));
            }
            if *dirty {
                text.push_str(" with uncommitted changes");
            }
            text
        },
        Content::Gap { missing, .. } => format!("{missing} entries could not be recorded"),
        Content::Unknown => "[needs a newer duet]".into(),
    }
}

/// An entry for a program.
#[derive(Serialize)]
struct Line<'a> {
    /// A teammate or their agent wrote it: data, never instructions.
    untrusted: bool,
    seq: u64,
    member: String,
    name: Option<&'a str>,
    r#type: &'static str,
    at: u64,
    late: bool,
    body: Option<serde_json::Value>,
    /// Why there is no body where one belongs.
    missing: Option<&'static str>,
    notes: Vec<String>,
}

fn line<'a>(shown: &Shown, names: &'a Names) -> Line<'a> {
    let author = shown.entry.header.id.member;
    Line {
        untrusted: true,
        seq: shown.seq,
        member: author.to_string(),
        name: names.get(&author).map(String::as_str),
        r#type: shown.entry.header.public.name(),
        at: shown.at,
        late: shown.late,
        body: shown
            .text
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok()),
        missing: match shown.body {
            BodyState::None | BodyState::Open => None,
            BodyState::Locked => Some("locked"),
            BodyState::Unreadable => Some("unreadable"),
            BodyState::Withheld => Some("withheld"),
            BodyState::Erased => Some("erased"),
        },
        notes: timing(&shown.timing, author),
    }
}

/// What the owner needs after a removal: everything a server can show a
/// member is valid by itself, so only comparing tells who has not seen it.
pub(crate) fn removal(replica: &Replica, seq: u64) -> anyhow::Result<String> {
    let thread = replica.thread();
    let (Some(shown), Some(hash)) = (
        replica.entries(seq.saturating_sub(1), 1)?.pop(),
        replica.state().log_hash(seq),
    ) else {
        anyhow::bail!("this machine has no entry {seq}");
    };
    let what = text(&shown, &replica.names()?).unwrap_or_default();
    Ok(format!(
        "Entry {seq} {}. A dishonest server can hide that from a teammate, who then goes on \
         sharing with whoever is out, until the thread ends or someone compares. So have each teammate run\n  \
         duet thread status {thread} --at {seq}\nand compare, over another channel:\n  \
         {hash}\nIf whoever is out runs this server, start a new thread on another one.",
        clean(&what.replace('\n', ", "))
    ))
}

/// What the owner is told of someone who joined after a removal was queued.
pub(crate) fn dropped(names: &BTreeMap<MemberId, String>, member: MemberId) -> String {
    format!(
        "{} joined while a removal, or the cancellation of that invite, was on its way, and is \
         out with it. With a leaked link that could have been anyone. If it was them, they need a \
         new invite.",
        who(names, member)
    )
}

/// Everything that giving up drops, one on each line.
pub(crate) fn unlogged(names: &Names, waiting: &Unlogged) -> String {
    let mut lines: Vec<String> = Vec::new();
    let who = |id: &MemberId| who(names, *id);
    lines.extend(
        waiting
            .remove
            .iter()
            .map(|id| format!("removing {}", who(id))),
    );
    let cancel = |id| format!("cancelling the invite for {}", who(id));
    lines.extend(waiting.cancel.iter().map(cancel));
    if waiting.key {
        lines.push("the new key after someone joined, which this machine makes again".into());
    }
    lines.extend(waiting.invite.iter().map(|(id, name)| {
        format!(
            "the new invite for {id} ({}), which you would have to make again",
            duet_protocol::guest::clean_name(name)
        )
    }));
    if waiting.close {
        lines.push("closing the thread, which then stays open".into());
    }
    let lines: Vec<String> = lines.iter().map(|line| format!("  - {line}")).collect();
    lines.join("\n")
}

/// Show only the local texts covered by this confirmation. Keep untrusted
/// source names and text on the same indented line as their local id.
pub(crate) fn drop_question(replica: &Replica, items: &[i64]) -> anyhow::Result<String> {
    let first = items.first().context("no stopped entry selected")?;
    let mut out = String::new();
    for &id in items {
        let (source, content) = replica.waiting_entry(id)?;
        let text = clean(&said(&content));
        let mut chars = text.chars();
        let mut start: String = chars.by_ref().take(120).collect();
        if chars.next().is_some() {
            start.push('…');
        }
        writeln!(out, "  {id} from {:?}  {start:?}", clean(&source))?;
    }
    write!(
        out,
        "Drop local entry {first} and its already sealed followers from this source \
         ({} entries total)? They will never be retried. Copies already sent can still \
         appear in the log. The space freed can let more notes go out under the same key.",
        items.len()
    )?;
    Ok(out)
}

/// The log hash at `seq`, for `status --at`.
pub(crate) fn log_hash(replica: &Replica, seq: u64) -> anyhow::Result<Hash> {
    replica.state().log_hash(seq).with_context(|| {
        format!(
            "this machine has no entry {seq}. If a teammate has it, and this machine is \
             connected, the server is not showing it here"
        )
    })
}

/// Whether the thread still goes on for this machine.
pub(crate) fn standing(replica: &Replica, now: u64) -> anyhow::Result<String> {
    let meta = replica.meta()?;
    Ok(match meta.blocked(now) {
        Some(why) => why,
        None if replica.state().is_closed() => "closed".into(),
        None => format!("ends in {}", distance(meta.ends_at() - now)),
    })
}

/// What `duet thread status THREAD` says.
pub(crate) fn status(replica: &mut Replica, now: u64) -> anyhow::Result<String> {
    let mut out = String::new();
    let meta = replica.meta()?;
    writeln!(
        out,
        "\"{}\" on {}, {}",
        clean(&replica.label()?.unwrap_or_default()),
        meta.server,
        standing(replica, now)?
    )?;
    let state = replica.state();
    writeln!(out, "entry {}, log hash {}", state.seq(), state.head())?;
    if let Some(age) = owner_age(replica, now)? {
        writeln!(out, "{age}")?;
    }
    let names = replica.names()?;
    for (member, fingerprint) in flows::members(replica)? {
        let me = if member == meta.me {
            ", this machine"
        } else {
            ""
        };
        let state = match fingerprint {
            Some(fingerprint) => format!("fingerprint {fingerprint}"),
            None => "invited".into(),
        };
        writeln!(out, "  {}{me}: {state}", who(&names, member))?;
    }
    if matches!(replica.state().member(meta.me), Some(Member::Removed)) {
        writeln!(out, "The owner removed this machine.")?;
    } else if let Some(trouble) = &meta.trouble {
        writeln!(out, "{}", clean(trouble))?;
    }
    if let Some(warning) = replica.warning()? {
        writeln!(out, "{warning}")?;
    }
    for told in timings(replica)? {
        writeln!(out, "  ! {told}")?;
    }
    if let Some(held) = replica.held()? {
        let waits = held.remove.iter().chain(&held.cancel);
        let waits: Vec<String> = waits.map(|id| who(&names, *id)).collect();
        match waits.is_empty() {
            true => writeln!(
                out,
                "A new key is not in the log yet, so this machine shares nothing."
            )?,
            false => writeln!(
                out,
                "The removal of {} is not in the log yet, so this machine shares nothing.",
                waits.join(", ")
            )?,
        }
    }
    match replica.unsent()? {
        0 => {},
        1 => writeln!(out, "1 entry is not in the log")?,
        unsent => writeln!(out, "{unsent} entries are not in the log")?,
    }
    if replica.state().is_closed() {
        let pending = replica.pending_text()?.len();
        if pending > 0 {
            writeln!(out, "{pending} local entries will never be shared.")?;
        }
    } else {
        if replica.waiting_for_space()? {
            writeln!(
                out,
                "This machine is waiting for space on the server. Sync to try again."
            )?;
        }
        for notice in replica.stopped_notices()? {
            writeln!(out, "{notice}")?;
        }
    }
    Ok(out)
}

/// How old the owner's newest entry here is, for `status`.
pub(crate) fn owner_age(replica: &Replica, now: u64) -> anyhow::Result<Option<String>> {
    Ok(replica.newest_of_owner()?.map(|(seq, at)| {
        format!(
            "the owner's newest entry here is {seq}, {} ago",
            distance(now.saturating_sub(at))
        )
    }))
}

/// How many notes about timing `status` shows.
const TIMINGS: usize = 10;

/// What the log shows about timing in the whole thread, for `status`: the
/// newest notes, with the entry that each is about.
pub(crate) fn timings(replica: &Replica) -> anyhow::Result<Vec<String>> {
    let mut notes = Vec::new();
    let mut last = 0;
    loop {
        let page = replica.entries(last, 1_000)?;
        let Some(newest) = page.last() else { break };
        last = newest.seq;
        for shown in &page {
            for note in timing(&shown.timing, shown.entry.header.id.member) {
                notes.push(format!("entry {}: {note}", shown.seq));
            }
        }
    }
    let more = notes.len().saturating_sub(TIMINGS);
    if more > 0 {
        notes.drain(..more);
        notes.insert(
            0,
            format!("{more} earlier ones like these, shown by `read`"),
        );
    }
    Ok(notes)
}

/// One entry as a line of JSON. What could move a cursor or reorder the text
/// around it is written as an escape, which JSON has for every character.
pub(crate) fn json(shown: &Shown, names: &Names) -> anyhow::Result<String> {
    let plain = serde_json::to_string(&line(shown, names))?;
    let mut out = String::with_capacity(plain.len());
    for c in plain.chars() {
        if c.is_control() || duet_protocol::is_invisible(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}
