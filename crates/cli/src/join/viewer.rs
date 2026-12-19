//! `duet join <link>`: watch a shared session live, read-only. The viewer
//! is an MCP guest like any other: it reads the screen or the conversation
//! with the session's own tools and redraws when it changes.

use std::{
    collections::VecDeque,
    io::{IsTerminal, Write},
    time::Duration,
};

use anyhow::Context;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use duet_protocol::injection::untrusted_body;
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{Target, channel::Channel, sanitize};

const POLL: Duration = Duration::from_millis(500);

/// What the session shares, from `session_info`.
struct Info {
    label: String,
    mode: String,
    tool: String,
    /// The host records the session.
    recorded: bool,
}

pub(crate) async fn run(target: Target) -> anyhow::Result<()> {
    let mut channel = Channel::open(target).await?;
    channel
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": duet_relay::PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "duet-join", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await?;
    channel.notify("notifications/initialized").await?;
    let info = session_info(&mut channel).await?;
    if !std::io::stdout().is_terminal() {
        // Piped: one snapshot.
        let text = read(&mut channel, 3, &info).await?;
        println!("{}", sanitize(&text));
        channel.leave().await;
        return Ok(());
    }
    let screen = Screen::enter()?;
    let mut viewer = Viewer::default();
    let mut id = 3;
    let ended = loop {
        id += 1;
        let text = match read(&mut channel, id, &info).await {
            Ok(text) => text,
            Err(error) => break format!("{error:#}"),
        };
        // A split can resize while the host is idle.
        let (cols, rows) = terminal::size()
            .ok()
            .filter(|&(cols, rows)| cols > 0 && rows > 0)
            .unwrap_or((80, 24));
        viewer.draw(&mut std::io::stdout(), &info, text, cols, rows)?;
        tokio::select! {
            () = tokio::time::sleep(POLL) => {},
            _ = tokio::signal::ctrl_c() => break "you left".to_owned(),
        }
    };
    drop(screen);
    channel.leave().await;
    eprintln!(
        "duet: stopped watching `{}`: {}",
        info.label,
        sanitize(&ended)
    );
    Ok(())
}

async fn session_info(channel: &mut Channel) -> anyhow::Result<Info> {
    let result = channel
        .call(2, "tools/call", json!({ "name": "session_info" }))
        .await?;
    let info: Value = serde_json::from_str(text(&result)?)
        .context("the session's description is not what duet sends")?;
    Ok(Info::from_session_info(&info))
}

impl Info {
    fn from_session_info(info: &Value) -> Self {
        let field = |name: &str| info[name].as_str().unwrap_or_default().to_owned();
        Self {
            label: sanitize(&field("shared")),
            mode: sanitize(&field("mode")),
            recorded: info["recorded"] == true,
            tool: match field("read_with").as_str() {
                "read_conversation" => "read_conversation".into(),
                _ => "read_screen".into(),
            },
        }
    }

    /// The line above what the viewer shows.
    fn header(&self) -> String {
        format!(
            " duet: watching `{}` ({}), read-only{}. Ctrl-C to leave.",
            self.label,
            self.mode,
            if self.recorded {
                ", recorded by the host"
            } else {
                ""
            },
        )
    }
}

/// The session's screen or conversation now.
async fn read(channel: &mut Channel, id: u64, info: &Info) -> anyhow::Result<String> {
    let result = channel
        .call(id, "tools/call", json!({ "name": info.tool }))
        .await?;
    let body = text(&result)?;
    if result["isError"] == true {
        anyhow::bail!("{}", sanitize(body));
    }
    Ok(content(body).to_owned())
}

/// What a person sees of a read: a screen starts with its size and cursor,
/// then `---`, then the content as an untrusted-data block (plain from
/// older relays). The block is for agents; a person sees what is inside.
fn content(body: &str) -> &str {
    let content = body
        .split_once("\n---\n")
        .map_or(body, |(_, screen)| screen);
    untrusted_body(content).unwrap_or(content)
}

fn text(result: &Value) -> anyhow::Result<&str> {
    result["content"][0]["text"]
        .as_str()
        .context("the session answered without text")
}

/// The alternate screen, left on drop even on error.
struct Screen;

impl Screen {
    fn enter() -> std::io::Result<Self> {
        execute!(std::io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(Self)
    }
}

#[derive(Default)]
struct Viewer {
    shown: Option<(String, u16, u16)>,
}

impl Viewer {
    fn draw(
        &mut self,
        out: &mut impl Write,
        info: &Info,
        text: String,
        cols: u16,
        rows: u16,
    ) -> std::io::Result<()> {
        let frame = (text, cols, rows);
        if self.shown.as_ref() == Some(&frame) {
            return Ok(());
        }
        let clean = sanitize(&frame.0);
        let (cols, rows) = (usize::from(cols), usize::from(rows));
        let room = rows.saturating_sub(1);
        // Keep only the tail, counting display rows after wrapping.
        let mut lines = VecDeque::new();
        if room > 0 {
            for line in clean.lines() {
                let mut rest = line;
                loop {
                    let (row, tail) = split_row(rest, cols);
                    if lines.len() == room {
                        lines.pop_front();
                    }
                    lines.push_back(row);
                    if tail.is_empty() {
                        break;
                    }
                    rest = tail;
                }
            }
        }
        let header = info.header();
        queue!(
            out,
            MoveTo(0, 0),
            Clear(ClearType::All),
            SetAttribute(Attribute::Reverse),
            Print(split_row(header.lines().next().unwrap_or_default(), cols).0),
            SetAttribute(Attribute::Reset),
        )?;
        for (row, line) in lines.into_iter().enumerate() {
            let row = u16::try_from(row + 1).unwrap_or(u16::MAX);
            queue!(out, MoveTo(0, row), Print(line))?;
        }
        out.flush()?;
        self.shown = Some(frame);
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), Show, LeaveAlternateScreen);
    }
}

/// Split on a grapheme boundary so combining marks stay with their base.
fn split_row(line: &str, cols: usize) -> (&str, &str) {
    let mut width = 0;
    for (index, cluster) in line.grapheme_indices(true) {
        width += cluster.width();
        if width > cols {
            // A wide character cannot fit in a one-column pane. Consume it
            // and show a placeholder so the next row still makes progress.
            if index == 0 {
                return ("?", &line[cluster.len()..]);
            }
            return line.split_at(index);
        }
    }
    (line, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(tool: &str, text: &str, cols: u16, rows: u16) -> anyhow::Result<String> {
        let info = Info::from_session_info(&json!({"read_with": tool}));
        let mut bytes = Vec::new();
        Viewer::default().draw(&mut bytes, &info, text.to_owned(), cols, rows)?;
        rendered_body(&bytes, cols, rows)
    }

    fn rendered_body(bytes: &[u8], cols: u16, rows: u16) -> anyhow::Result<String> {
        let mut parser = vt100::Parser::new(rows.try_into()?, cols.try_into()?, 0);
        parser.process(bytes);
        Ok(parser
            .screen()
            .contents()
            .lines()
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[test]
    fn narrow_screen_keeps_the_end_of_a_long_line() -> anyhow::Result<()> {
        assert_eq!(body("read_screen", "abcdef", 3, 3)?, "abc\ndef");
        Ok(())
    }

    #[test]
    fn idle_session_reflows_on_width_and_height_changes() -> anyhow::Result<()> {
        let info = Info::from_session_info(&json!({}));
        let mut viewer = Viewer::default();
        for (cols, rows, expected) in [(6, 3, "abcdef"), (3, 3, "abc\ndef"), (3, 2, "def")] {
            let mut bytes = Vec::new();
            viewer.draw(&mut bytes, &info, "abcdef".into(), cols, rows)?;
            assert_eq!(rendered_body(&bytes, cols, rows)?, expected);
        }
        Ok(())
    }

    #[test]
    fn wraps_before_selecting_the_latest_rows() -> anyhow::Result<()> {
        for tool in ["read_screen", "read_conversation"] {
            assert_eq!(body(tool, "old\nabcdefg", 3, 3)?, "def\ng");
            assert_eq!(body(tool, "abc\n\ndef", 3, 4)?, "abc\n\ndef");
            assert_eq!(body(tool, "abc", 3, 1)?, "");
        }
        Ok(())
    }

    #[test]
    fn wrapping_respects_display_width() -> anyhow::Result<()> {
        assert_eq!(
            body("read_screen", "ab界e\u{301}f", 3, 4)?,
            "ab\n界e\u{301}\nf"
        );
        assert_eq!(body("read_screen", "界x", 1, 3)?, "?\nx");
        Ok(())
    }

    #[test]
    fn the_header_says_when_the_host_records() {
        let info = |recorded| {
            Info::from_session_info(&json!({
                "shared": "claude", "mode": "ask", "recorded": recorded,
            }))
        };
        assert!(info(true).header().contains(", recorded by the host"));
        assert!(!info(false).header().contains("recorded"));
        // A relay that predates recording sends no field at all.
        let old = Info::from_session_info(&json!({ "shared": "claude", "mode": "ask" }));
        assert!(!old.header().contains("recorded"));
    }

    #[test]
    fn people_see_inside_the_untrusted_block() {
        let screen = duet_protocol::injection::untrusted_block("screen", "$ ls\nREADME.md");
        let body = format!("80x24, cursor 0,1\n---\n{screen}");
        assert_eq!(content(&body), "$ ls\nREADME.md");
        let conversation = duet_protocol::injection::untrusted_block("conversation", "hi");
        assert_eq!(content(&conversation), "hi");
        // Older relays send it plain.
        assert_eq!(content("80x24\n---\n$ ls"), "$ ls");
        assert_eq!(content("plain"), "plain");
    }
}
