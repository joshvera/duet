//! `share_cap`, the host agent's tool for guests' caps. A cap that would
//! let a guest spend more asks the person first, as every other grant
//! does (`rights::tools::confirm`): a guest past its cap could have asked
//! the host's agent to raise it.

use duet_protocol::usage::{Cap, describe_cap};
use serde_json::Value;

use super::{Ledger, dollars_to_micros, loosens};
use crate::{guests, host::Event, rights::tools::Share};

/// Set one guest's cap (by name or id), or every guest's with no guest.
/// Every surface is told; the answer is the share's usage report.
pub(crate) async fn set_cap(
    share: &Share<'_>,
    ledger: &Ledger,
    arguments: &Value,
) -> Result<String, String> {
    let cap = cap_of(
        arguments["max_tokens"].as_u64(),
        arguments["max_cost_usd"].as_f64(),
    )?;
    let guest = match arguments["guest"].as_str() {
        Some(query) => {
            let list = guests::list(share.events).await?;
            let mut guest = guests::find(&list, query)?.clone();
            guest.id = share
                .rights
                .identity(&guest.id)
                .ok_or("Guest disconnected.")?;
            Some(guest)
        },
        None => None,
    };
    let whom = guest.as_ref().map_or_else(
        || "every guest".to_owned(),
        |guest| guests::who(Some(guest)),
    );
    let what = describe_cap(&cap).unwrap_or_else(|| match guest {
        Some(_) => "the share's default".into(),
        None => "none".into(),
    });
    let old = ledger.cap(guest.as_ref());
    // A guest's cap set to none falls back to the share's.
    let new = match guest {
        Some(_) if cap.is_none() => ledger.cap(None),
        _ => cap,
    };
    if loosens(&old, &new) {
        let from = describe_cap(&old).unwrap_or_else(|| "none".into());
        let change = format!("raise the cap for {whom} from {from} to {what}");
        crate::rights::tools::confirm(share, change, false).await?;
    }
    ledger
        .set_cap(guest.as_ref(), cap)
        .map_err(|message| format!("No cap set: {message}."))?;
    let note = format!("cap for {whom} is now {what}");
    let _ = share.events.send(Event::Note(note.clone())).await;
    Ok(format!("The {note}.\n{}", ledger.report()))
}

/// A cap from tool arguments; a cost must be a positive amount.
pub(crate) fn cap_of(tokens: Option<u64>, dollars: Option<f64>) -> Result<Cap, String> {
    let cost_micros = match dollars {
        Some(dollars) => Some(
            dollars_to_micros(dollars)
                .ok_or_else(|| "max_cost_usd must be a positive amount".to_owned())?,
        ),
        None => None,
    };
    Ok(Cap {
        tokens,
        cost_micros,
    })
}

#[cfg(test)]
mod tests {
    use duet_protocol::{
        Mode,
        guest::{Guest, GuestStatus, Role},
    };
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        host::Answer,
        rights::Rights,
        surface::{Supervisor, tests::live_channel},
        usage::Measures,
    };

    /// A link that answers guest lists with Alex, and drops the rest.
    fn link() -> mpsc::Sender<Event> {
        let (events, mut incoming) = mpsc::channel::<Event>(8);
        tokio::spawn(async move {
            while let Some(event) = incoming.recv().await {
                if let Event::ListGuests(reply) = event {
                    let alex = GuestStatus {
                        guest: Guest {
                            id: "g1".into(),
                            name: "Alex".into(),
                            client: "codex".into(),
                            role: Role::Guest,
                        },
                        joined_secs: 5,
                        idle_secs: 1,
                    };
                    let _ = reply.send(vec![alex]);
                }
            }
        });
        events
    }

    fn ledger(tokens: u64) -> Ledger {
        let ledger = Ledger::new(Cap {
            tokens: Some(tokens),
            cost_micros: None,
        });
        ledger.set_measures(Measures::TOKENS);
        ledger
    }

    /// Lowering a cap asks nobody. Raising it, lifting it, or putting a
    /// guest back on a looser share cap needs the person's yes: with
    /// nobody to ask, or a no, nothing changes.
    #[tokio::test]
    async fn only_the_person_lets_guests_spend_more() -> anyhow::Result<()> {
        let events = link();
        let rights = Rights::new(Mode::Auto);
        let nobody = Supervisor::default();
        let share = Share {
            events: &events,
            rights: &rights,
            supervisor: &nobody,
        };
        let ledger = ledger(100_000);
        let lower = set_cap(&share, &ledger, &json!({ "max_tokens": 50_000 })).await;
        assert!(lower.is_ok(), "{lower:?}");
        assert_eq!(ledger.cap(None).tokens, Some(50_000));
        for raise in [
            json!({ "max_tokens": 80_000 }),
            json!({}),
            json!({ "max_cost_usd": 1.0 }),
        ] {
            let raised = set_cap(&share, &ledger, &raise).await;
            assert!(raised.is_err(), "{raise}: {raised:?}");
            assert_eq!(ledger.cap(None).tokens, Some(50_000), "{raise}");
        }
        // One guest's own cap: lower freely, but back to the share's 50k
        // from 10k is more.
        let own = json!({ "guest": "Alex", "max_tokens": 10_000 });
        assert!(set_cap(&share, &ledger, &own).await.is_ok());
        let list = guests::list(&events).await.map_err(anyhow::Error::msg)?;
        let alex = guests::find(&list, "Alex")
            .map_err(anyhow::Error::msg)?
            .clone();
        assert_eq!(ledger.cap(Some(&alex)).tokens, Some(10_000));
        let back = set_cap(&share, &ledger, &json!({ "guest": "Alex" })).await;
        assert!(back.is_err(), "{back:?}");
        assert_eq!(ledger.cap(Some(&alex)).tokens, Some(10_000));

        // The cost limit on its own: raising $1 to $5, or trading it for a
        // token limit, lets guests spend more, and asks.
        let priced = Ledger::new(Cap {
            tokens: None,
            cost_micros: Some(1_000_000),
        });
        priced.set_measures(Measures::TOKENS_AND_COST);
        for raise in [
            json!({ "max_cost_usd": 5.0 }),
            json!({ "max_tokens": 10_000 }),
            json!({}),
        ] {
            let raised = set_cap(&share, &priced, &raise).await;
            assert!(raised.is_err(), "{raise}: {raised:?}");
            assert_eq!(priced.cap(None).cost_micros, Some(1_000_000), "{raise}");
        }
        let lower = set_cap(&share, &priced, &json!({ "max_cost_usd": 0.5 })).await;
        assert!(lower.is_ok(), "{lower:?}");
        assert_eq!(priced.cap(None).cost_micros, Some(500_000));

        // The person is asked, and their yes or no decides.
        let (surface, mut asked, _notes, _live) = live_channel();
        let person = Supervisor::new(vec![surface]);
        let share = Share {
            supervisor: &person,
            ..share
        };
        for (answer, tokens) in [(Answer::Deny, 50_000), (Answer::Once, 80_000)] {
            let raise = json!({ "max_tokens": 80_000 });
            let call = set_cap(&share, &ledger, &raise);
            let reply = async {
                let question = asked.recv().await;
                if let Some(question) = question {
                    assert!(
                        question
                            .text
                            .contains("raise the cap for every guest from 50k tokens"),
                        "{}",
                        question.text
                    );
                    let _ = question.reply.send(answer);
                }
            };
            let (result, ()) = tokio::join!(call, reply);
            assert_eq!(result.is_ok(), answer == Answer::Once, "{result:?}");
            assert_eq!(ledger.cap(None).tokens, Some(tokens));
        }
        Ok(())
    }

    /// `share_guests` (and `/duet guests` in ACP) shows each guest's usage
    /// after its rights (#23).
    #[test]
    fn the_guest_list_shows_usage_after_rights() {
        let alex = GuestStatus {
            guest: Guest {
                id: "g1".into(),
                name: "Alex".into(),
                client: "codex".into(),
                role: Role::Guest,
            },
            joined_secs: 5,
            idle_secs: 1,
        };
        let ledger = ledger(1_000);
        ledger.delivered(Some(&alex.guest), "hi", crate::usage::Form::Typed);
        let rights = Rights::new(Mode::Auto);
        let list = crate::rights::tools::describe_list(&[alex], &rights, Some(&ledger));
        assert!(
            list.contains("; 1 prompt, 0 tokens (0 in, 0 out), cost unknown, cap 1k tokens"),
            "{list}"
        );
    }
}
