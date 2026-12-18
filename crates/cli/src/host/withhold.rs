//! Keep invite secrets from other guests and reviewers. On a share
//! with reviewers, the guest link is a credential the reviewers must not
//! hold, yet the agent or the person may still put it in what the share
//! shows: in the conversation, or on the screen. So every run of
//! [`RUN`] or more of its token's characters in a row is withheld,
//! wherever it shows: whole or cut short (a message still being written),
//! broken over lines, indented, or in a terminal's output split into
//! chunks and mixed with escape sequences. What may still show is fewer
//! than [`RUN`] characters at the start of a run cut across two chunks of
//! output: too little of a 128-bit token to guess the rest.

use super::{Conn, Link};
use secrecy::{ExposeSecret, SecretString};
use std::collections::VecDeque;

/// Each token needs its own streaming matcher. Keep revoked credentials
/// here too, independently of the lifetime of the private file.
#[derive(Default)]
pub(super) struct Links {
    first: Screen,
    others: Vec<(SecretString, Screen)>,
}

impl Links {
    pub(super) fn add(&mut self, link: SecretString) {
        self.others.push((link, Screen::default()));
    }

    pub(super) fn withhold(&mut self, first: &str, bytes: &mut [u8]) {
        self.first.withhold(first, bytes);
        for (link, screen) in &mut self.others {
            screen.withhold(link.expose_secret(), bytes);
        }
    }
}

impl Link {
    pub(super) fn mask_links(&self) -> bool {
        self.review_link.is_some() || matches!(self.conn, Conn::Local { .. })
    }

    pub(super) fn mask_text(&self, mut text: String) -> String {
        if self.mask_links() {
            text = conversation(text, &self.join_link);
            for (link, _) in &self.screen.others {
                text = conversation(text, link.expose_secret());
            }
        }
        text
    }
}

/// Fewest characters of the token in a row that are withheld. A shorter
/// run says too little of the token to matter, and a longer one is almost
/// never in other text by chance (one place in 2^32 for a hex token).
const RUN: usize = 8;

/// What stands in for the guests' link, or a part of it, in a
/// conversation reviewers read.
pub(super) const WITHHELD: &str = "[guest link withheld]";

/// What stands in, on the screen, for each character withheld: one for
/// one, so the screen's layout does not move.
const MASK: u8 = b'*';

/// The guests' token, from their join link, when it is long enough to be
/// one (`/j/<session>/<token>`).
fn token(join_link: &str) -> Option<&str> {
    join_link
        .rsplit(['/', '#'])
        .next()
        .filter(|token| token.len() >= 16)
}

/// Finds runs of the token's characters: for each character fed, the
/// longest stretch of the token that ends there. Characters it does not
/// count (spaces, line breaks, punctuation, box drawing) are skipped
/// rather than ending a run, so a token broken over lines or indented
/// still matches.
struct Matcher {
    token: Vec<u8>,
    /// For each place in the token, the length of the longest stretch of
    /// it ending at that place and at the last character fed.
    row: Vec<usize>,
}

impl Matcher {
    fn new(token: &str) -> Self {
        Self {
            token: token.to_ascii_lowercase().into_bytes(),
            row: vec![0; token.len()],
        }
    }

    /// Whether `byte` is one a token could hold, and so is matched.
    fn counts(&self, byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || self.token.contains(&byte)
    }

    /// Feed a counted character: the longest run of the token that ends
    /// with it.
    fn push(&mut self, byte: u8) -> usize {
        let byte = byte.to_ascii_lowercase();
        let mut longest = 0;
        // From the end, so `row[at - 1]` is still the last character's.
        for at in (0..self.token.len()).rev() {
            let run = match (self.token[at] == byte, at) {
                (false, _) => 0,
                (true, 0) => 1,
                (true, _) => self.row[at - 1] + 1,
            };
            self.row[at] = run;
            longest = longest.max(run);
        }
        longest
    }
}

/// `text` without the guests' join link: the whole link, and every run of
/// its token's characters, become [`WITHHELD`].
pub(super) fn conversation(text: String, join_link: &str) -> String {
    let Some(token) = token(join_link) else {
        return text;
    };
    let text = if text.contains(join_link) {
        text.replace(join_link, WITHHELD)
    } else {
        text
    };
    let mut matcher = Matcher::new(token);
    // Where each counted character is, and whether it is withheld.
    let mut counted: Vec<(usize, bool)> = Vec::new();
    for (at, c) in text.char_indices() {
        let Ok(byte) = u8::try_from(c) else { continue };
        if !matcher.counts(byte) {
            continue;
        }
        let run = matcher.push(byte);
        counted.push((at, false));
        if run >= RUN {
            let from = counted.len() - run;
            counted[from..]
                .iter_mut()
                .for_each(|(_, held)| *held = true);
        }
    }
    if !counted.iter().any(|&(_, held)| held) {
        return text;
    }
    // Each stretch of withheld characters, with what lies between them,
    // becomes one mark.
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut stretch: Option<(usize, usize)> = None;
    for (index, &(at, held)) in counted.iter().enumerate() {
        if held {
            let start = stretch.map_or(at, |(start, _)| start);
            stretch = Some((start, at + 1));
        }
        let ends = held && counted.get(index + 1).is_none_or(|&(_, next)| !next);
        if ends && let Some((start, end)) = stretch.take() {
            out.push_str(&text[copied..start]);
            out.push_str(WITHHELD);
            copied = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Where the screen's byte stream is: in text, or inside an escape
/// sequence whose bytes are not text (and must not be changed).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    Text,
    /// After ESC.
    Start,
    /// After ESC and intermediate bytes (`ESC ( B`).
    Intermediate,
    /// A control sequence (`ESC [ ... m`): numbers, never text.
    Control,
    /// A string (`ESC ] ...`, OSC, DCS, ...) until BEL or `ESC \`. Its
    /// text is matched: a terminal title or a hyperlink's target can hold
    /// the link.
    String,
    /// ESC inside a string.
    StringEnd,
}

impl Escape {
    /// The state after `byte`, and whether `byte` is text to match.
    fn next(self, byte: u8) -> (Self, bool) {
        const ESC: u8 = 0x1b;
        // CAN and SUB end any sequence.
        if matches!(byte, 0x18 | 0x1a) {
            return (Self::Text, false);
        }
        match self {
            Self::Text if byte == ESC => (Self::Start, false),
            Self::Text => (Self::Text, true),
            Self::StringEnd if byte == b'\\' => (Self::Text, false),
            Self::Start | Self::StringEnd => match byte {
                b'[' => (Self::Control, false),
                b']' | b'P' | b'X' | b'^' | b'_' => (Self::String, false),
                ESC => (Self::Start, false),
                0x20..=0x2f => (Self::Intermediate, false),
                _ => (Self::Text, false),
            },
            Self::Intermediate => match byte {
                0x20..=0x2f => (Self::Intermediate, false),
                ESC => (Self::Start, false),
                _ => (Self::Text, false),
            },
            Self::Control => match byte {
                0x40..=0x7e => (Self::Text, false),
                ESC => (Self::Start, false),
                _ => (Self::Control, false),
            },
            Self::String => match byte {
                0x07 => (Self::Text, false),
                ESC => (Self::StringEnd, false),
                _ => (Self::String, true),
            },
        }
    }
}

/// The screen's byte stream with the guests' token withheld, across the
/// chunks it comes in.
#[derive(Default)]
pub(super) struct Screen {
    matcher: Option<Matcher>,
    escape: Escape,
    /// Where the last counted bytes are in the chunk being read.
    recent: VecDeque<usize>,
}

impl Screen {
    /// Mask, in `bytes`, every byte of a run of the token from
    /// `join_link` this chunk holds; runs begun in earlier chunks are
    /// masked from here on.
    pub(super) fn withhold(&mut self, join_link: &str, bytes: &mut [u8]) {
        let Some(token) = token(join_link) else {
            return;
        };
        let matcher = self.matcher.get_or_insert_with(|| Matcher::new(token));
        self.recent.clear();
        for at in 0..bytes.len() {
            let byte = bytes[at];
            let (escape, text) = self.escape.next(byte);
            self.escape = escape;
            if !text || !matcher.counts(byte) {
                continue;
            }
            let run = matcher.push(byte);
            if self.recent.len() == matcher.token.len() {
                self.recent.pop_front();
            }
            self.recent.push_back(at);
            if run >= RUN {
                let skip = self.recent.len().saturating_sub(run);
                self.recent
                    .iter()
                    .skip(skip)
                    .for_each(|&held| bytes[held] = MASK);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const LINK: &str = "http://r.example/j/s1/0123456789abcdef0123456789abcdef";

    fn shown(text: &str) -> String {
        conversation(text.to_owned(), LINK)
    }

    /// Whether `seen` holds enough of the token to matter: a run of
    /// [`RUN`] of its characters in a row.
    fn leaks(seen: &str) -> bool {
        let seen: String = seen.chars().filter(char::is_ascii_alphanumeric).collect();
        (0..=TOKEN.len() - RUN).any(|at| seen.contains(&TOKEN[at..at + RUN]))
    }

    #[test]
    fn the_conversation_never_holds_a_run_of_the_token() {
        let cases = [
            format!("Join: {LINK}"),
            format!("MCP: {LINK}/mcp"),
            // A message still being written: one character short.
            format!("Join: {}", &LINK[..LINK.len() - 1]),
            // Broken over lines, and indented, as a harness wraps it.
            format!(
                "Join: http://r.example/j/s1/{}\n    {}",
                &TOKEN[..13],
                &TOKEN[13..]
            ),
            format!(
                "token in pairs: {}",
                TOKEN
                    .as_bytes()
                    .chunks(2)
                    .map(|pair| String::from_utf8_lossy(pair))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            format!("UPPER: {}", TOKEN.to_ascii_uppercase()),
        ];
        for text in cases {
            let out = shown(&text);
            assert!(!leaks(&out), "{text:?} -> {out:?}");
            assert!(out.contains(WITHHELD), "{out}");
        }
    }

    #[test]
    fn other_text_is_left_alone() {
        let text = "commit 9f3e1d2c77 and 0123456 (seven) are fine; ünïcode too";
        assert_eq!(shown(text), text);
        // A short run at the end of a message still being written stays:
        // it says too little.
        let text = format!("Join: http://r.example/j/s1/{}", &TOKEN[..RUN - 1]);
        assert_eq!(shown(&text), text);
        assert_eq!(conversation(LINK.into(), "no-token"), LINK, "no link known");
    }

    fn screen(chunks: &[&[u8]]) -> Vec<u8> {
        let mut screen = Screen::default();
        let mut out = Vec::new();
        for chunk in chunks {
            let mut chunk = chunk.to_vec();
            screen.withhold(LINK, &mut chunk);
            out.extend(chunk);
        }
        out
    }

    #[test]
    fn the_screen_never_shows_a_run_of_the_token() {
        let whole = format!("Join my session: {LINK}\r\n");
        let out = screen(&[whole.as_bytes()]);
        assert_eq!(out.len(), whole.len(), "the layout stays");
        assert!(!leaks(&String::from_utf8_lossy(&out)));
        // Colored, cursor moved mid-token, and in a title.
        let styled = format!(
            "\x1b[1;34m{}\x1b[0m\x1b[12;40H\x1b(B{}\x1b]0;{TOKEN}\x07",
            &TOKEN[..10],
            &TOKEN[10..]
        );
        let out = screen(&[styled.as_bytes()]);
        let text = String::from_utf8_lossy(&out);
        assert!(!leaks(&text), "{text:?}");
        assert!(
            text.contains("\x1b[1;34m") && text.contains("\x1b[12;40H"),
            "{text:?}"
        );
        assert!(
            text.contains("\x1b(B"),
            "escape sequences stay whole: {text:?}"
        );
        // Split across chunks: only the first chunk's short start shows.
        let (first, rest) = whole.as_bytes().split_at(whole.len() - 30);
        let out = screen(&[first, rest]);
        let text = String::from_utf8_lossy(&out);
        assert!(!leaks(&text), "{text:?}");
        // One byte at a time, as a person typing it: fewer than RUN show.
        let bytes: Vec<&[u8]> = whole.as_bytes().chunks(1).collect();
        let text = String::from_utf8_lossy(&screen(&bytes)).into_owned();
        assert!(!leaks(&text), "{text:?}");
    }

    #[test]
    fn the_screen_is_otherwise_untouched() {
        let text = "\x1b[31mcommit 9f3e1d2c77\x1b[0m done\r\n".as_bytes();
        assert_eq!(screen(&[text]), text);
    }
}
