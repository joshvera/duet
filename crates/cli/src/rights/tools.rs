//! The host tools that change guest rights: `share_guest_mode`,
//! `share_limits`, and `share_rules`, and the guest list with each
//! guest's rights.
//!
//! The host's agent calls them, and a guest's prompt may have asked it
//! to, so anything that gives guests more (a higher mode, a looser budget
//! or rule) is asked of the person first, on the share's surfaces; with
//! nobody to ask, it is refused. Taking rights away never asks.

use std::time::Duration;

use duet_protocol::{
    Mode,
    guest::{GuestStatus, Role},
};
use serde::Deserialize;
use tokio::sync::mpsc;

use super::{Budget, Rights, Rules, RulesSpec};
use crate::{
    catalog::MAX_TTL_MINUTES,
    guests,
    host::{Answer, BYPASS_LEASE, Event},
    surface::{Asked, Request, Supervisor},
    usage::Ledger,
};

const MODE_NOT_APPLIED: &str = "Mode did not change as requested. Check for an outstanding \
    handoff and use /duet withdraw to remove it.";

/// The longest a guest keeps bypass of its own, in minutes.
const MAX_BYPASS_MINUTES: u64 = 60;

/// What the tools need from a share.
pub(crate) struct Share<'a> {
    pub(crate) events: &'a mpsc::Sender<Event>,
    pub(crate) rights: &'a Rights,
    pub(crate) supervisor: &'a Supervisor,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuestModeArgs {
    guest: Option<String>,
    /// A mode, or `default` to follow the share's again.
    mode: String,
    minutes: Option<u64>,
}

/// `share_guest_mode`: one guest's mode, time-boxed or not, or with no
/// guest the share's mode, which newcomers get.
pub(crate) async fn guest_mode(share: &Share<'_>, args: GuestModeArgs) -> Result<String, String> {
    let mode = match args.mode.as_str() {
        "default" => None,
        other => Some(other.parse::<Mode>().map_err(|error| error.to_string())?),
    };
    let Some(query) = args.guest else {
        let Some(mode) = mode else {
            return Err("Name a guest to put back on the share's mode.".into());
        };
        if args.minutes.is_some() {
            return Err(
                "minutes apply to one guest; the share's bypass always ends after 10 minutes."
                    .into(),
            );
        }
        return share_mode(share, mode).await;
    };
    let list = guests::list(share.events).await?;
    let guest = guests::find(&list, &query)?.clone();
    // A reviewer never types, whatever its mode (`Mode::decide_as`): a
    // mode would change nothing, so none is given, or asked for.
    if guest.role == Role::Reviewer {
        return Err(format!(
            "{} ({}) is a reviewer: it reads and posts notes but never types, whatever its \
             mode, so a mode would change nothing. share_kick removes it.",
            guest.name, guest.id
        ));
    }
    let bound = share.rights.invite(&guest.id);
    if !share
        .rights
        .permits(&guest.id, mode.unwrap_or(Mode::ReadOnly))
    {
        return Err("Guest disconnected or mode exceeds the invite ceiling.".into());
    }
    let lasting = lasting(mode, args.minutes)?;
    let now = crate::clock::now();
    let share_mode = share.rights.fallback(&guest.id, share.rights.share_mode());
    let keeps = share
        .rights
        .fallback(&guest.id, share.rights.lasting_share_mode());
    let mut who = guests::who(Some(&guest));
    if let Some(invite) = &bound {
        who.push_str(&format!(" and all holders of invite {}", invite.id));
    }
    // Judged twice: against what the guest and the share have now, and
    // against what they keep once a running share bypass ends, which
    // takes no guest's own mode back (`Rights::lease_end`). So a grant
    // made during a bypass is asked as it would be without it, and one
    // whose time box ends inside the bypass counts that bypass.
    let (more_now, bypass_now) = gives(
        mode,
        lasting,
        share_mode,
        share.rights.mode_of(Some(&guest), now),
    );
    let (more_later, bypass_later) = gives(
        mode,
        lasting,
        keeps,
        share.rights.lasting_mode_of(Some(&guest), now),
    );
    let then = if keeps == share_mode {
        format!("the share's mode, {share_mode}")
    } else {
        format!("the share's mode, {share_mode} until its bypass ends, then {keeps}")
    };
    if more_now || more_later {
        let change = match (mode, lasting) {
            (Some(mode), Some(lasting)) => format!(
                "give {who} mode {mode} for {} min, then {then}",
                lasting.as_secs().div_ceil(60)
            ),
            (Some(mode), None) => format!("give {who} mode {mode}"),
            (None, _) => format!("put {who} back on {then}"),
        };
        let approval = confirm(share, change, bypass_now || bypass_later);
        if let Some(invite) = &bound {
            tokio::select! {
                biased;
                () = invite.cancelled() => return Err("Invite revoked.".into()),
                answer = approval => answer?,
            }
        } else {
            approval.await?;
        }
    }
    crate::host::Grant {
        guest: guest.id.clone(),
        invite: bound,
        who,
        mode,
        lasting,
    }
    .send(share.events)
    .await?;
    guests::applied(share.events).await?;
    Ok(match (mode, lasting) {
        (Some(mode), Some(lasting)) => format!(
            "{} ({}) now has mode {mode} for {} min, then goes back to {then}.",
            guest.name,
            guest.id,
            lasting.as_secs().div_ceil(60)
        ),
        (Some(mode), None) => format!("{} ({}) now has mode {mode}.", guest.name, guest.id),
        (None, _) => format!(
            "{} ({}) follows the share's mode again, {share_mode}.",
            guest.name, guest.id
        ),
    })
}

/// Whether giving a guest `mode` (`None`: the share's) for `lasting`
/// gives it more than `current`, on a share in `share_mode`, and whether
/// what it gives is bypass. A mode above the share's is more even when
/// the guest has it now: renewing it is giving it again. A time-boxed
/// mode ends on the share's, so that end counts too: a short read-only
/// lease on a guest held below the share would otherwise lift its
/// restriction unasked.
fn gives(
    mode: Option<Mode>,
    lasting: Option<Duration>,
    share_mode: Mode,
    current: Mode,
) -> (bool, bool) {
    let now = mode.unwrap_or(share_mode);
    let after = if lasting.is_some() { share_mode } else { now };
    let more = now > current || after > current || mode.is_some_and(|m| m > share_mode);
    (more, more && (now == Mode::Bypass || after == Mode::Bypass))
}

/// How long a guest keeps its own mode: as asked, and bypass never for
/// long (ten minutes unless told, an hour at most).
fn lasting(mode: Option<Mode>, minutes: Option<u64>) -> Result<Option<Duration>, String> {
    let minutes = match (mode, minutes) {
        (None, Some(_)) => return Err("minutes apply to a mode, not to `default`.".into()),
        (None, None) => return Ok(None),
        (Some(Mode::Bypass), None) => return Ok(Some(BYPASS_LEASE)),
        (Some(Mode::Bypass), Some(minutes)) if minutes > MAX_BYPASS_MINUTES => {
            return Err(format!(
                "bypass lasts {MAX_BYPASS_MINUTES} minutes at most."
            ));
        },
        (Some(_), None) => return Ok(None),
        (Some(_), Some(minutes)) => minutes,
    };
    if !(1..=MAX_TTL_MINUTES).contains(&minutes) {
        return Err(format!("minutes is 1 to {MAX_TTL_MINUTES}."));
    }
    Ok(Some(Duration::from_secs(minutes * 60)))
}

async fn share_mode(share: &Share<'_>, mode: Mode) -> Result<String, String> {
    // During a bypass, the share keeps the mode before it: a change made
    // then is compared with that, or it would outlast the bypass unasked.
    // Bypass itself is always asked, choosing it again included, since it
    // starts its time again.
    let lasting = share.rights.lasting_share_mode();
    if mode > lasting {
        confirm(
            share,
            format!("raise the share's mode, for new guests and guests without their own, from {lasting} to {mode}"),
            mode == Mode::Bypass,
        )
        .await?;
    }
    send(share, Event::SetMode(mode)).await?;
    if share.rights.share_mode() != mode {
        return Err(MODE_NOT_APPLIED.into());
    }
    Ok(format!(
        "New guests, and guests without a mode of their own, are now in mode {mode}.{}",
        if mode == Mode::Bypass {
            " Bypass ends after 10 minutes."
        } else {
            ""
        }
    ))
}

/// `share_limits`: the budget every guest gets, each counted apart. It
/// replaces the share's budget; a limit left out is no limit.
pub(crate) async fn limits(share: &Share<'_>, budget: Budget) -> Result<String, String> {
    let loosening = budget.loosening(&share.rights.budget());
    if !loosening.is_empty() {
        confirm(
            share,
            format!("loosen guest budgets: {}", loosening.join(", ")),
            false,
        )
        .await?;
    }
    share.rights.set_budget(budget);
    let text = format!("Guest budgets: {}.", budget.describe());
    share.supervisor.note(text.clone());
    Ok(format!(
        "{text} Each guest is counted apart; prompts count when the host takes them up, \
         approved or not."
    ))
}

/// `share_rules`: rules on guest input. They replace the share's rules.
pub(crate) async fn rules(share: &Share<'_>, spec: &RulesSpec) -> Result<String, String> {
    let rules = Rules::compile(spec)?;
    let loosening = rules.loosening(&share.rights.rules());
    if !loosening.is_empty() {
        confirm(
            share,
            format!("loosen guest rules: {}", loosening.join(", ")),
            false,
        )
        .await?;
    }
    let text = format!("Guest rules: {}.", rules.describe());
    share.rights.set_rules(rules);
    share.supervisor.note(text.clone());
    Ok(format!(
        "{text} Input a rule refuses never reaches the user; the guest hears which rule."
    ))
}

/// The guest list with each guest's rights, what is left of its budget
/// and, with a `ledger`, what its prompts cost so far; then the share's
/// own settings.
pub(crate) fn describe_list(
    guests: &[GuestStatus],
    rights: &Rights,
    ledger: Option<&Ledger>,
) -> String {
    if guests.is_empty() {
        return format!(
            "{}\n{}",
            guests::describe_list(&[]),
            rights.describe_share()
        );
    }
    let now = crate::clock::now();
    let rows: Vec<String> = guests
        .iter()
        .map(|status| {
            let id = &status.guest.id;
            let account = rights.identity(id);
            let rights = match status.guest.role {
                Role::Reviewer => rights.describe_reviewer(id, now),
                Role::Guest => rights.describe_guest(id, now),
            };
            let usage = ledger
                .zip(account)
                .map(|(ledger, key)| guests::usage_note(ledger, &key))
                .unwrap_or_default();
            format!("{}; {rights}{usage}", guests::row(status))
        })
        .collect();
    format!(
        "{}\n{}\n{}",
        guests::LIST_HEAD,
        rows.join("\n"),
        rights.describe_share()
    )
}

/// `share_lock { locked: false }` from the host's agent: opening a locked
/// share lets anyone with the link in, so a guest that used up its budget
/// rejoins with a fresh one, and a kicked guest can come back. A guest's
/// prompt may have asked the agent to, so the person is asked first; with
/// nobody to ask, it stays locked. Locking never asks.
pub(crate) async fn unlock(share: &Share<'_>, locked: bool) -> Result<(), String> {
    if locked || !share.rights.locked() {
        return Ok(());
    }
    confirm(
        share,
        "open the share to new guests again: anyone with the link can join, a guest that \
         rejoins starts a fresh budget, and a kicked guest can come back"
            .into(),
        false,
    )
    .await
}

/// The room tools (#21) that give guests more, called by the host's agent:
/// unmuting a guest the person muted, or opening a closed room. A guest's
/// prompt may have asked the agent to, so the person is asked first; with
/// nobody to ask, nothing changes. Muting and closing never ask, and the
/// person's own `/duet room` in an ACP client does not come here.
pub(crate) async fn room_change(
    share: &Share<'_>,
    room: &crate::room::Room,
    name: &str,
    arguments: &serde_json::Value,
) -> Result<(), String> {
    let change = match name {
        "share_room_mute" if arguments["muted"].as_bool() == Some(false) && room.has_muted() => {
            let guest = arguments["guest"].as_str().unwrap_or_default();
            format!(
                "let guest `{}` post in the room again",
                crate::host::escaped(guest)
            )
        },
        "share_room_close" if arguments["closed"].as_bool() == Some(false) && room.is_closed() => {
            "open the room to guests' posts again".into()
        },
        _ => return Ok(()),
    };
    confirm(share, change, false).await
}

/// The same grant question for agent changes and a local pairing decision.
pub(crate) fn ask_grant(who: &str, change: String, bypass: bool) -> Asked {
    Asked {
        who: who.into(),
        request: Request::Grant { change, bypass },
    }
}

/// Ask the person to allow a change that gives guests more; `bypass`
/// when it gives a guest bypass, which the host page never may.
pub(crate) async fn confirm(share: &Share<'_>, change: String, bypass: bool) -> Result<(), String> {
    let question = ask_grant("your agent", change, bypass);
    match share.supervisor.ask(&question).await {
        Answer::Once => Ok(()),
        Answer::Deny => Err("The user said no; nothing changed.".into()),
        Answer::Revoke => {
            let _ = share.events.send(Event::Stop).await;
            Err("The user said no and ended the share.".into())
        },
        Answer::Unavailable => Err(
            "Nothing changed: giving guests more needs the user's yes, and nothing here could \
             ask them (no approval pane, and no duet question in this harness)."
                .into(),
        ),
    }
}

/// Send a change to the link, and wait until the relay has it too.
async fn send(share: &Share<'_>, event: Event) -> Result<(), String> {
    share
        .events
        .send(event)
        .await
        .map_err(|_| "The share ended.".to_owned())?;
    guests::list(share.events).await.map(drop)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use duet_protocol::guest::Guest;

    use super::*;
    use crate::surface::tests::live_channel;

    #[test]
    fn bypass_is_always_short() {
        let min = |n: u64| Some(Duration::from_secs(n * 60));
        assert_eq!(lasting(Some(Mode::Bypass), None), Ok(Some(BYPASS_LEASE)));
        assert_eq!(lasting(Some(Mode::Bypass), Some(30)), Ok(min(30)));
        assert!(lasting(Some(Mode::Bypass), Some(61)).is_err());
        assert_eq!(lasting(Some(Mode::Auto), None), Ok(None));
        assert_eq!(lasting(Some(Mode::Auto), Some(5)), Ok(min(5)));
        assert!(lasting(Some(Mode::Auto), Some(0)).is_err());
        assert!(lasting(Some(Mode::Auto), Some(MAX_TTL_MINUTES + 1)).is_err());
        assert!(lasting(None, Some(5)).is_err());
        assert_eq!(lasting(None, None), Ok(None));
    }

    /// A share whose link is this test: it answers guest lists with
    /// `guests` and records every other event.
    fn fake_share(
        rights: &Rights,
        guests: Vec<GuestStatus>,
    ) -> (mpsc::Sender<Event>, mpsc::UnboundedReceiver<Event>) {
        let rights = rights.clone();
        let (events, mut incoming) = mpsc::channel::<Event>(8);
        let (seen_tx, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(event) = incoming.recv().await {
                match event {
                    Event::ListGuests(reply) => {
                        let _ = reply.send(guests.clone());
                    },
                    Event::GuestMode(grant, reply) => {
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                        let _ = seen_tx.send(Event::GuestMode(grant, None));
                    },
                    other => {
                        if let Event::SetMode(mode) = &other {
                            rights.set_share_mode(*mode, crate::clock::now());
                        }
                        let _ = seen_tx.send(other);
                    },
                }
            }
        });
        (events, seen)
    }

    fn alex() -> GuestStatus {
        GuestStatus {
            guest: Guest {
                id: "g1".into(),
                name: "Alex".into(),
                client: "codex".into(),
                role: Role::Guest,
            },
            joined_secs: 5,
            idle_secs: 1,
        }
    }

    fn args(guest: Option<&str>, mode: &str, minutes: Option<u64>) -> GuestModeArgs {
        GuestModeArgs {
            guest: guest.map(str::to_owned),
            mode: mode.into(),
            minutes,
        }
    }

    /// During a bypass that goes back to read-only, the share keeps
    /// read-only: raising it to auto then is asked, as it would be outside
    /// the bypass, or auto would outlast it. Lowering it is not asked.
    #[tokio::test]
    async fn a_mode_set_during_bypass_is_asked_against_the_lasting_one() {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::ReadOnly);
        rights.set_share_mode(Mode::Bypass, Instant::now());
        assert_eq!(rights.lasting_share_mode(), Mode::ReadOnly);
        let (events, mut seen) = fake_share(&rights, vec![]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        for raise in ["auto", "bypass"] {
            let refused = guest_mode(&share, args(None, raise, None)).await;
            assert!(
                refused.is_err_and(|e| e.contains("needs the user's yes")),
                "{raise} during a bypass was not asked"
            );
        }
        assert!(seen.try_recv().is_err(), "nothing changed");
        let lowered = guest_mode(&share, args(None, "read-only", None)).await;
        assert!(lowered.is_ok());
        assert!(matches!(
            seen.recv().await,
            Some(Event::SetMode(Mode::ReadOnly))
        ));
    }

    /// A guest's own mode given during a share bypass outlasts it, so it
    /// is asked against what the guest keeps after it, not against the
    /// bypass; a lowering still is not. The reply says where it goes back.
    #[tokio::test]
    async fn a_guest_mode_given_during_bypass_is_asked_against_the_lasting_one() {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::ReadOnly);
        rights.set_share_mode(Mode::Bypass, crate::clock::now());
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        for (raise, minutes) in [("auto", None), ("bypass", Some(60)), ("ask", Some(5))] {
            let refused = guest_mode(&share, args(Some("g1"), raise, minutes)).await;
            assert!(
                refused.is_err_and(|e| e.contains("needs the user's yes")),
                "{raise} for g1 during a bypass was not asked"
            );
        }
        assert!(seen.try_recv().is_err(), "nothing changed");
        let lowered = guest_mode(&share, args(Some("g1"), "read-only", Some(5))).await;
        assert_eq!(
            lowered.as_deref(),
            Ok(
                "Alex (g1) now has mode read-only for 5 min, then goes back to the share's mode, \
                 bypass until its bypass ends, then read-only."
            )
        );
    }

    #[tokio::test]
    async fn more_rights_need_the_persons_yes() -> anyhow::Result<()> {
        let (surface, mut asked, _notes, _live) = live_channel();
        let supervisor = Supervisor::new(vec![surface]);
        let rights = Rights::new(Mode::ReadOnly);
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        let answering = tokio::spawn(async move {
            let question = asked.recv().await?;
            let text = question.text.clone();
            let _ = question.reply.send(Answer::Deny);
            let question = asked.recv().await?;
            let _ = question.reply.send(Answer::Once);
            Some(text)
        });
        let refused = guest_mode(&share, args(Some("alex"), "auto", Some(5))).await;
        assert_eq!(refused, Err("The user said no; nothing changed.".into()));
        let granted = guest_mode(&share, args(Some("g1"), "auto", Some(5))).await;
        assert_eq!(
            granted.as_deref(),
            Ok(
                "Alex (g1) now has mode auto for 5 min, then goes back to the share's mode, read-only."
            )
        );
        assert_eq!(
            answering.await?.as_deref(),
            Some(
                "your agent wants to give guest Alex (codex, g1) mode auto for 5 min, then the \
                 share's mode, read-only"
            )
        );
        let Some(Event::GuestMode(
            crate::host::Grant {
                guest,
                mode,
                lasting,
                ..
            },
            _,
        )) = seen.recv().await
        else {
            anyhow::bail!("no grant reached the link");
        };
        assert_eq!(guest, "g1");
        assert_eq!(mode, Some(Mode::Auto));
        assert_eq!(lasting, Some(Duration::from_secs(300)));
        Ok(())
    }

    #[tokio::test]
    async fn fewer_rights_never_ask_and_nobody_means_no() -> anyhow::Result<()> {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::Auto);
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        let lowered = guest_mode(&share, args(Some("Alex"), "read-only", None)).await;
        assert!(lowered.is_ok(), "{lowered:?}");
        assert!(matches!(seen.recv().await, Some(Event::GuestMode(..))));
        let raised = guest_mode(&share, args(Some("Alex"), "bypass", None)).await;
        assert!(raised.is_err_and(|e| e.contains("needs the user's yes")));
        let tighter = Budget {
            max_prompts: Some(3),
            ..Budget::default()
        };
        assert!(limits(&share, tighter).await.is_ok());
        assert_eq!(rights.budget(), tighter);
        let looser = limits(&share, Budget::default()).await;
        assert!(looser.is_err(), "removing a limit asks");
        assert_eq!(rights.budget(), tighter, "and nothing changed");
        let deny = RulesSpec {
            deny: vec![super::super::rules::PatternSpec::Plain("push".into())],
            ..RulesSpec::default()
        };
        assert!(rules(&share, &deny).await.is_ok());
        assert!(rules(&share, &RulesSpec::default()).await.is_err());
        assert!(
            rules(
                &share,
                &RulesSpec {
                    deny: vec![super::super::rules::PatternSpec::Plain("(".into())],
                    ..RulesSpec::default()
                }
            )
            .await
            .is_err_and(|e| e.contains("deny-1"))
        );
        let share_wide = guest_mode(&share, args(None, "ask", None)).await;
        assert!(
            share_wide.is_ok(),
            "lowering the share's mode: {share_wide:?}"
        );
        assert!(matches!(seen.recv().await, Some(Event::SetMode(Mode::Ask))));
        assert!(
            guest_mode(&share, args(None, "default", None))
                .await
                .is_err()
        );
        assert!(
            guest_mode(&share, args(None, "ask", Some(3)))
                .await
                .is_err()
        );
        Ok(())
    }

    /// A guest held below the share's mode: a time-boxed lease, even of a
    /// lower mode, ends on the share's, so it gives more and asks. With
    /// nobody to ask, nothing changes.
    #[tokio::test]
    async fn a_time_box_cannot_lift_a_restriction_unasked() -> anyhow::Result<()> {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::Auto);
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        rights.grant("g1", Mode::ReadOnly, None, Instant::now());
        for (mode, minutes) in [("read-only", 1), ("ask", 5)] {
            let done = guest_mode(&share, args(Some("g1"), mode, Some(minutes))).await;
            assert!(
                done.is_err_and(|e| e.contains("needs the user's yes")),
                "{mode} for {minutes} min"
            );
        }
        assert!(seen.try_recv().is_err(), "a change reached the link");
        let later = Instant::now() + Duration::from_secs(3_600);
        assert_eq!(rights.mode_of(Some(&alex().guest), later), Mode::ReadOnly);
        // Held for good below the share, a permanent lower mode asks nobody.
        let lowered = guest_mode(&share, args(Some("g1"), "read-only", None)).await;
        assert!(lowered.is_ok(), "{lowered:?}");
        Ok(())
    }

    /// Renewing a mode above the share's gives it again, so it asks even
    /// when the guest has that mode now.
    #[tokio::test]
    async fn renewing_a_mode_above_the_share_asks() {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::Ask);
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        rights.grant(
            "g1",
            Mode::Auto,
            Some(Duration::from_secs(60)),
            Instant::now(),
        );
        for minutes in [Some(5), None] {
            let renewed = guest_mode(&share, args(Some("g1"), "auto", minutes)).await;
            assert!(
                renewed.is_err_and(|e| e.contains("needs the user's yes")),
                "{minutes:?}"
            );
        }
        assert!(seen.try_recv().is_err());
    }

    /// The host page (#17) never may give bypass, so a change that gives
    /// a guest bypass, now or when its time box ends on a bypass share, is
    /// never asked there; other changes are.
    #[tokio::test]
    async fn the_host_page_is_never_asked_to_give_bypass() -> anyhow::Result<()> {
        let (page, mut out) = crate::page::Page::new();
        page.set_open(true);
        let supervisor = Supervisor::new(vec![std::sync::Arc::new(page)]);
        let rights = Rights::new(Mode::ReadOnly);
        let (events, mut seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        let refused = [
            args(Some("g1"), "bypass", Some(5)),
            args(None, "bypass", None),
        ];
        for call in refused {
            let done = guest_mode(&share, call).await;
            assert!(done.is_err_and(|e| e.contains("needs the user's yes")));
        }
        assert!(out.try_recv().is_err(), "the page was asked for bypass");
        assert!(seen.try_recv().is_err(), "and nothing changed");
        // On a bypass share, a short lower lease ends on bypass: never
        // from the page either.
        rights.set_share_mode(Mode::Bypass, Instant::now());
        rights.grant("g1", Mode::ReadOnly, None, Instant::now());
        let ends_on_bypass = guest_mode(&share, args(Some("g1"), "ask", Some(1))).await;
        assert!(ends_on_bypass.is_err());
        assert!(out.try_recv().is_err(), "the page was asked for bypass");
        // Anything else is asked on the page.
        rights.set_share_mode(Mode::ReadOnly, Instant::now());
        let asking = tokio::spawn({
            let supervisor = supervisor.clone();
            async move {
                let asked = Asked {
                    who: "your agent".into(),
                    request: Request::Grant {
                        change: "give guest Alex (codex, g1) mode auto".into(),
                        bypass: false,
                    },
                };
                supervisor.ask(&asked).await
            }
        });
        assert!(
            matches!(
                out.recv().await,
                Some(duet_protocol::wire::HostMessage::PageAsk { .. })
            ),
            "other grants are asked on the page"
        );
        asking.abort();
        Ok(())
    }

    /// A reviewer (#19) never types, so it is given no mode, and nobody is
    /// asked; the list shows it as a reviewer, with its budget.
    #[tokio::test]
    async fn reviewers_get_no_mode_and_show_as_reviewers() -> anyhow::Result<()> {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::ReadOnly);
        let mut status = alex();
        status.guest.role = Role::Reviewer;
        let (events, mut seen) = fake_share(&rights, vec![status.clone()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        for mode in ["read-only", "bypass"] {
            let done = guest_mode(&share, args(Some("g1"), mode, None)).await;
            assert!(done.is_err_and(|e| e.contains("is a reviewer")), "{mode}");
        }
        assert!(seen.try_recv().is_err(), "nothing reached the link");
        rights.set_budget(Budget {
            requests_per_minute: Some(6),
            ..Budget::default()
        });
        let text = describe_list(&[status], &rights, None);
        assert!(
            text.contains("; a reviewer: never types; 0 of 6 requests this minute"),
            "{text}"
        );
        Ok(())
    }

    /// Unmuting a guest or opening a closed room (#21) gives guests more:
    /// with nobody to ask, the host's agent cannot; muting and closing
    /// never ask.
    #[tokio::test]
    async fn the_agent_cannot_unmute_or_reopen_the_room_unasked() -> anyhow::Result<()> {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::ReadOnly);
        let (events, _seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        let room = crate::room::Room::default();
        let call = |name: &'static str, arguments: serde_json::Value| {
            let (share, room) = (&share, &room);
            async move {
                room_change(share, room, name, &arguments).await?;
                crate::room::tool(name, share.events, room, &arguments).await
            }
        };
        let unmute = serde_json::json!({ "guest": "Alex", "muted": false });
        let open = serde_json::json!({ "closed": false });
        // Nothing to loosen yet: no question.
        assert!(
            room_change(&share, &room, "share_room_mute", &unmute)
                .await
                .is_ok()
        );
        assert!(
            room_change(&share, &room, "share_room_close", &open)
                .await
                .is_ok()
        );
        let muted = call(
            "share_room_mute",
            serde_json::json!({ "guest": "Alex", "muted": true }),
        );
        assert!(muted.await.is_ok(), "muting never asks");
        let closed = call("share_room_close", serde_json::json!({ "closed": true }));
        assert!(closed.await.is_ok(), "closing never asks");
        for (name, arguments) in [("share_room_mute", unmute), ("share_room_close", open)] {
            let done = call(name, arguments).await;
            assert!(
                done.is_err_and(|e| e.contains("needs the user's yes")),
                "{name}"
            );
        }
        assert!(room.has_muted() && room.is_closed(), "nothing changed");
        Ok(())
    }

    /// Opening a locked share gives guests more (a fresh budget on
    /// rejoining, a kicked guest back): with nobody to ask, it stays
    /// locked. Locking, and opening a share that is open, never ask.
    #[tokio::test]
    async fn the_agent_cannot_unlock_the_share_unasked() {
        let supervisor = Supervisor::default();
        let rights = Rights::new(Mode::ReadOnly);
        let (events, _seen) = fake_share(&rights, vec![alex()]);
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &supervisor,
        };
        assert_eq!(unlock(&share, false).await, Ok(()), "open already");
        rights.set_locked(true);
        assert_eq!(unlock(&share, true).await, Ok(()), "locking never asks");
        let opened = unlock(&share, false).await;
        assert!(opened.is_err_and(|e| e.contains("needs the user's yes")));
    }

    #[test]
    fn the_list_shows_rights_and_budgets() {
        let rights = Rights::new(Mode::ReadOnly);
        rights.set_budget(Budget {
            max_prompts: Some(10),
            ..Budget::default()
        });
        rights.grant("g1", Mode::Auto, None, Instant::now());
        let text = describe_list(&[alex()], &rights, None);
        assert!(
            text.contains(
                "- Alex (codex, id g1): joined 5s ago, last seen 1s ago; mode auto (its own); \
                 10 of 10 prompts left"
            ),
            "{text}"
        );
        assert!(
            text.ends_with(
                "New guests, and guests without a mode of their own, are in mode read-only. \
                 Budgets: at most 10 prompts per guest. Rules: none."
            ),
            "{text}"
        );
        assert!(describe_list(&[], &rights, None).starts_with("No guests are connected.\n"));
    }
}
