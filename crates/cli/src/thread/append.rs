//! `duet thread append`: notes from a script, as JSON Lines, each answered.

use std::time::Duration;

use anyhow::Context;
use duet_protocol::thread::body::Content;
use duet_relay::thread::Clock;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use super::{
    remote::Remote,
    replica::{Event, Recorded, Replica, Report},
    secrets::Secrets,
    sync::Session,
};

/// Records taken in before they are sent together.
const TOGETHER: usize = 100;

/// How long to wait for more before sending what there is.
const PAUSE: Duration = Duration::from_millis(200);

/// The longest line read: a note at its largest, escaped in full.
const MAX_LINE: usize = 1 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    v: u8,
    n: u64,
    entry: Content,
}

/// What a script is told about one record.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Answer {
    Stored {
        n: u64,
        seq: u64,
    },
    /// Recorded before. `seq` is missing while it is not in the log yet.
    Duplicate {
        n: u64,
        seq: Option<u64>,
    },
    /// On this machine, and sent when that is possible.
    Waiting {
        n: u64,
        why: Option<String>,
    },
    /// Not recorded.
    Refused {
        n: Option<u64>,
        why: String,
    },
}

pub(super) struct Script<'a> {
    pub(super) replica: &'a mut Replica,
    pub(super) remote: &'a Remote,
    pub(super) clock: &'a Clock,
    pub(super) secrets: &'a Secrets,
    /// The producer id that the script chose.
    pub(super) source: String,
}

impl Script<'_> {
    /// Take every line of `input`, and write an answer for each to `out`.
    /// Returns whether all of them are in the log.
    pub(super) async fn run(
        &mut self,
        input: impl AsyncBufRead + Unpin,
        out: &mut impl std::io::Write,
    ) -> anyhow::Result<bool> {
        let mut lines = input.lines();
        let mut all_stored = true;
        let mut open = true;
        while open {
            let mut taken = Vec::new();
            while taken.len() < TOGETHER {
                let line = if taken.is_empty() {
                    lines.next_line().await
                } else {
                    // Dropping `next_line` loses nothing.
                    match tokio::time::timeout(PAUSE, lines.next_line()).await {
                        Ok(line) => line,
                        Err(_) => break,
                    }
                };
                match line.context("could not read the records")? {
                    Some(line) if line.trim().is_empty() => {},
                    Some(line) => taken.push(self.take(&line)),
                    None => {
                        open = false;
                        break;
                    },
                }
            }
            all_stored &= self.answer(taken, out).await?;
        }
        Ok(all_stored)
    }

    /// Put one record on disk.
    fn take(&mut self, line: &str) -> Result<Recorded, Answer> {
        let refuse = |n, why: &str| Answer::Refused { n, why: why.into() };
        if line.len() > MAX_LINE {
            return Err(refuse(None, "the line is too long"));
        }
        let Ok(Record { v, n, entry }) = serde_json::from_str(line) else {
            return Err(refuse(
                None,
                r#"not a record: {"v":1,"n":1,"entry":{"kind":"note","text":"..."}}"#,
            ));
        };
        if v != 1 {
            return Err(refuse(Some(n), "this duet knows records with `v` 1 only"));
        }
        if !matches!(entry, Content::Note { .. }) {
            return Err(refuse(Some(n), "a script can append notes only"));
        }
        let recorded = self.secrets.body(entry).and_then(|body| {
            self.replica.record(
                &Event {
                    source: self.source.clone(),
                    n: Some(n),
                    turn: 0,
                    body,
                },
                self.clock.now(),
            )
        });
        recorded.map_err(|error| refuse(Some(n), &format!("{error:#}")))
    }

    async fn answer(
        &mut self,
        taken: Vec<Result<Recorded, Answer>>,
        out: &mut impl std::io::Write,
    ) -> anyhow::Result<bool> {
        let numbers: Vec<u64> = taken
            .iter()
            .flatten()
            .map(|(Recorded::New { n } | Recorded::Duplicate { n })| *n)
            .collect();
        let sent = match numbers.is_empty() {
            true => Ok(()),
            false => self.send(&numbers).await,
        };
        let offline = sent.err().map(|error| format!("{error:#}"));
        let mut all_stored = true;
        for taken in taken {
            let answer = match taken {
                Ok(recorded) => self.told(recorded, offline.as_deref())?,
                Err(refused) => refused,
            };
            all_stored &= matches!(
                answer,
                Answer::Stored { .. } | Answer::Duplicate { seq: Some(_), .. }
            );
            serde_json::to_writer(&mut *out, &answer)?;
            writeln!(out)?;
        }
        out.flush()?;
        Ok(all_stored)
    }

    async fn send(&mut self, numbers: &[u64]) -> anyhow::Result<()> {
        let mut session = Session::open(self.replica, self.remote, self.clock).await?;
        let sent = session.reports(&self.source, numbers).await;
        session.close().await;
        sent
    }

    fn told(&self, recorded: Recorded, offline: Option<&str>) -> anyhow::Result<Answer> {
        let (n, is_new) = match recorded {
            Recorded::New { n } => (n, true),
            Recorded::Duplicate { n } => (n, false),
        };
        Ok(match self.replica.report(&self.source, n)? {
            Some(Report::Logged(seq)) if is_new => Answer::Stored { n, seq },
            Some(Report::Logged(seq)) => Answer::Duplicate { n, seq: Some(seq) },
            Some(Report::Dropped) => Answer::Refused {
                n: Some(n),
                why: "this entry was dropped locally".into(),
            },
            Some(Report::Waiting(None)) | None if !is_new && offline.is_none() => {
                Answer::Duplicate { n, seq: None }
            },
            Some(Report::Waiting(why)) => Answer::Waiting {
                n,
                why: why
                    .map(|why| super::flows::clean(&why))
                    .or_else(|| offline.map(str::to_owned)),
            },
            None => Answer::Waiting { n, why: None },
        })
    }
}
