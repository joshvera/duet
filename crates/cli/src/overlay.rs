//! The bar `duet share` draws over the agent's bottom rows: approvals and notes.
//!
//! While a question is open the keyboard belongs to duet, like an agent's own
//! tool approval dialog. Otherwise keys go to the agent, except after the
//! prefix Ctrl-] which reaches duet (`m` cycles the guests' mode).

use std::{
    collections::VecDeque,
    io::Write,
    time::{Duration, Instant},
};

use crate::host::{self, Answer, Question};

/// Ctrl-], the duet prefix key.
pub(crate) const PREFIX: u8 = 0x1d;

const NOTE_FOR: Duration = Duration::from_secs(5);

/// A note is up at least this long before a guest's note waiting replaces
/// it, so a quick second note (a guest's room post, then another) can
/// never hide the first from the person.
const NOTE_AT_LEAST: Duration = Duration::from_secs(2);

/// Guests' notes kept waiting for the bar; past this, the oldest are
/// skipped and the bar says how many.
const PENDING_NOTES: usize = 64;

/// The person's own notes kept waiting while a question or a delivery note
/// holds the bar; they are few, and the newest matter most.
const OWN_NOTES: usize = 8;

/// What a key press meant.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    /// Pass these bytes to the agent.
    Forward(Vec<u8>),
    CycleMode,
    ShowLink,
    Nothing,
}

/// Keys pressed this soon after a question appears are ignored, so a
/// keystroke meant for the agent cannot answer a question that popped up
/// under it.
const ARM_AFTER: Duration = Duration::from_millis(600);

const OPTIONS: &str = "y once | n deny | r end share";

pub(crate) struct Overlay {
    questions: VecDeque<Question>,
    /// When the front question was first shown.
    shown_at: Option<Instant>,
    note: Option<Note>,
    /// The note up is a delivery note ("delivering for ..."): it stays for
    /// its whole time, and other notes wait behind it.
    sticky: bool,
    /// The person's own notes waiting for the bar, oldest first: they go
    /// before any guest's note.
    own: VecDeque<String>,
    /// Notes guests or the relay caused, waiting for the bar, oldest first.
    guests: VecDeque<String>,
    node_joins: VecDeque<String>,
    /// Guests' notes skipped because too many waited, not yet told.
    skipped: usize,
    prefix: bool,
    /// What stdin's reads left behind, to tell keys from terminal replies.
    input: input::Input,
    /// The agent's screen as the host terminal shows it, to repaint the
    /// rows under the bar when it shrinks or goes away.
    screen: vt100::Parser,
    /// Rows the bar covered when last drawn.
    drawn: u16,
}

impl Overlay {
    pub(crate) fn new(rows: u16, cols: u16) -> Self {
        Self {
            questions: VecDeque::new(),
            shown_at: None,
            note: None,
            sticky: false,
            own: VecDeque::new(),
            guests: VecDeque::new(),
            node_joins: VecDeque::new(),
            skipped: 0,
            prefix: false,
            input: input::Input::default(),
            screen: parser(rows, cols),
            drawn: 0,
        }
    }

    pub(crate) fn resize(&mut self, rows: u16, cols: u16) {
        self.screen = parser(rows, cols);
        self.drawn = 0;
    }

    /// Agent output on its way to the host terminal.
    pub(crate) fn output(&mut self, out: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
        self.screen.process(bytes);
        out.write_all(bytes)?;
        if self.visible() {
            self.draw(out)?;
        }
        out.flush()
    }

    pub(crate) fn ask(&mut self, out: &mut impl Write, question: Question) -> std::io::Result<()> {
        if self.questions.is_empty() {
            self.shown_at = Some(Instant::now());
        }
        self.questions.push_back(question);
        self.draw(out)
    }

    /// A note from the surface: a delivery note to confirm, a guest's
    /// note to queue, or one of the person's to show at once.
    pub(crate) fn take(&mut self, out: &mut impl Write, note: host::Note) -> std::io::Result<()> {
        match note.shown {
            Some(shown) => {
                let _ = shown.send(self.show_whole(out, note.text)?);
                Ok(())
            },
            None if note.node_join => {
                if self.node_joins.len() >= PENDING_NOTES {
                    self.node_joins.pop_front();
                    self.skipped += 1;
                }
                self.node_joins.push_back(note.text);
                self.tick(out)
            },
            None if note.from_guest => self.guest_note(out, note.text),
            None => self.note(out, note.text),
        }
    }

    /// A note from the person's side or duet: a mode change, the link, the
    /// share ending. It shows at once, unless a question or a delivery note
    /// holds the bar, and then right after: never behind guests' notes.
    pub(crate) fn note(&mut self, out: &mut impl Write, text: String) -> std::io::Result<()> {
        if !self.questions.is_empty() || self.delivery_note_up() {
            if self.own.len() == OWN_NOTES {
                self.own.pop_front();
            }
            self.own.push_back(text);
            return Ok(());
        }
        self.put_up(Note::new(text, false), false);
        self.draw(out)
    }

    /// A note guests or the relay caused: a room post, a join, an audit
    /// line. It waits its turn, behind the person's notes, a question, a
    /// delivery note, the note up until it had [`NOTE_AT_LEAST`], and the
    /// guests' notes before it, so each one gets its time on the bar.
    pub(crate) fn guest_note(&mut self, out: &mut impl Write, text: String) -> std::io::Result<()> {
        if !self.questions.is_empty()
            || self.delivery_note_up()
            || self.note_is_new()
            || !self.own.is_empty()
            || !self.node_joins.is_empty()
            || !self.guests.is_empty()
        {
            self.wait(text);
            return Ok(());
        }
        self.put_up(Note::new(text, true), false);
        self.draw(out)
    }

    fn wait(&mut self, text: String) {
        if self.guests.len() >= PENDING_NOTES {
            self.guests.pop_front();
            self.skipped += 1;
        }
        self.guests.push_back(text);
    }

    /// Put `note` up. A guest's note it replaces before its time shows
    /// again next; so does one of the person's when `keep_own` (a delivery
    /// note replaces it), though not when a newer one of theirs does.
    fn put_up(&mut self, note: Note, keep_own: bool) {
        if self.note_is_new()
            && let Some(old) = self.note.take()
        {
            if old.node_join {
                self.node_joins.push_front(old.text);
            } else if old.from_guest {
                self.guests.push_front(old.text);
            } else if keep_own {
                self.own.push_front(old.text);
            }
        }
        self.note = Some(note);
        self.sticky = false;
    }

    /// The note up is still within its [`NOTE_AT_LEAST`].
    fn note_is_new(&self) -> bool {
        self.note.as_ref().is_some_and(|note| {
            let now = Instant::now();
            now < note.until && now < note.shown + NOTE_AT_LEAST
        })
    }

    /// Show that guest input is being delivered, and whether it was shown
    /// whole. It is not while a question or another delivery note holds
    /// the bar, or when the window is too small: the host then asks.
    pub(crate) fn show_whole(
        &mut self,
        out: &mut impl Write,
        text: String,
    ) -> std::io::Result<bool> {
        if !self.questions.is_empty() || self.delivery_note_up() {
            return Ok(false);
        }
        let (rows, cols) = self.size();
        let room = usize::from(rows.saturating_sub(1)).max(1);
        if wrap(&format!("duet > {text}"), usize::from(cols)).len() > room {
            return Ok(false);
        }
        // A plain note it replaces before its time shows again after it.
        self.put_up(Note::new(text, false), true);
        self.sticky = true;
        self.draw(out)?;
        Ok(true)
    }

    fn delivery_note_up(&self) -> bool {
        self.sticky
            && self
                .note
                .as_ref()
                .is_some_and(|note| Instant::now() < note.until)
    }

    /// Drop an expired note, and show the next one waiting: the person's
    /// own first, at once, then guests' notes, each once the note up had
    /// its time (a delivery note its whole time, any other
    /// [`NOTE_AT_LEAST`]). A question hides plain notes, so their time
    /// waits for it to go.
    pub(crate) fn tick(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        // A question answered elsewhere (the host page) is withdrawn.
        // When the one on show goes, the next is armed afresh, even with
        // the same text: a key meant for the first must not answer it.
        let front_gone = self
            .questions
            .front()
            .is_some_and(|question| question.reply.is_closed());
        let before = self.questions.len();
        self.questions
            .retain(|question| !question.reply.is_closed());
        if self.questions.len() != before {
            if front_gone {
                self.shown_at = (!self.questions.is_empty()).then(Instant::now);
            }
            if self.questions.is_empty() {
                self.question_gone();
            }
            self.draw(out)?;
        }
        let now = Instant::now();
        let expired = self.note.as_ref().is_some_and(|note| now >= note.until);
        if !self.questions.is_empty() {
            // A delivery note shows beside a question and runs out as usual.
            if self.sticky && expired {
                self.note = None;
                self.sticky = false;
                self.draw(out)?;
            }
            return Ok(());
        }
        if self.delivery_note_up() {
            return Ok(());
        }
        if let Some(text) = self.own.pop_front() {
            self.put_up(Note::new(text, false), false);
            return self.draw(out);
        }
        let Some(note) = &self.note else {
            return self.next(out);
        };
        let had_its_time = now >= note.shown + NOTE_AT_LEAST;
        if expired || (had_its_time && (!self.guests.is_empty() || !self.node_joins.is_empty())) {
            self.note = None;
            self.sticky = false;
            self.next(out)?;
            if self.note.is_none() {
                self.draw(out)?;
            }
        }
        Ok(())
    }

    /// With the bar free, show the next guest's note waiting, or how many
    /// were skipped.
    fn next(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if let Some(text) = self.node_joins.pop_front() {
            self.note = Some(Note {
                node_join: true,
                ..Note::new(text, true)
            });
            return self.draw(out);
        }
        let text = if self.skipped > 0 {
            let skipped = std::mem::take(&mut self.skipped);
            format!("{skipped} guest notes skipped: too many at once")
        } else if let Some(next) = self.guests.pop_front() {
            next
        } else {
            return Ok(());
        };
        self.note = Some(Note::new(text, true));
        self.draw(out)
    }

    /// The last question went: a plain note it hid gets its whole time.
    fn question_gone(&mut self) {
        if self.sticky {
            return;
        }
        if let Some(note) = &mut self.note {
            note.shown = Instant::now();
            note.until = note.shown + NOTE_FOR;
        }
    }

    pub(crate) fn key(&mut self, out: &mut impl Write, bytes: &[u8]) -> std::io::Result<KeyAction> {
        // Only a read of its own, not the tail of a terminal reply, is a key.
        let key = self.input.read(bytes, Instant::now());
        if !self.questions.is_empty() {
            let armed = key
                && self
                    .shown_at
                    .is_some_and(|shown| shown.elapsed() >= ARM_AFTER);
            let answer = match bytes.first() {
                Some(b'y' | b'Y') => Some(Answer::Once),
                Some(b'n' | b'N') => Some(Answer::Deny),
                Some(b'r' | b'R') => Some(Answer::Revoke),
                // A lone Escape, not the start of an arrow key sequence.
                Some(0x1b) if bytes.len() == 1 => Some(Answer::Deny),
                _ => None,
            };
            if let (true, Some(answer)) = (armed, answer)
                && let Some(question) = self.questions.pop_front()
            {
                let _ = question.reply.send(answer);
                self.shown_at = (!self.questions.is_empty()).then(Instant::now);
                if self.questions.is_empty() {
                    self.question_gone();
                }
                self.draw(out)?;
            }
            return Ok(KeyAction::Nothing);
        }
        if std::mem::take(&mut self.prefix) {
            return Ok(match bytes.first() {
                Some(b'm') => KeyAction::CycleMode,
                Some(b'l') => KeyAction::ShowLink,
                Some(&PREFIX) => KeyAction::Forward(vec![PREFIX]),
                _ => KeyAction::Nothing,
            });
        }
        match bytes.split_first() {
            Some((&PREFIX, [])) => {
                self.prefix = true;
                self.note(
                    out,
                    "duet: m cycle guest mode | l show link | Ctrl-] send Ctrl-]".into(),
                )?;
                Ok(KeyAction::Nothing)
            },
            Some((&PREFIX, rest)) => {
                self.prefix = true;
                self.key(out, rest)
            },
            _ => Ok(KeyAction::Forward(bytes.to_vec())),
        }
    }

    fn visible(&self) -> bool {
        !self.questions.is_empty() || self.note.is_some()
    }

    fn text(&self) -> Option<String> {
        if let Some(question) = self.questions.front() {
            let more = match self.questions.len() {
                1 => String::new(),
                n => format!(" (+{} more)", n - 1),
            };
            return Some(format!("duet > {}{more} | {OPTIONS}", question.text));
        }
        self.note
            .as_ref()
            .map(|note| format!("duet > {}", note.text))
    }

    fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.screen.screen().size();
        (rows.get(), cols.get())
    }

    /// The bar's lines. A question is always shown whole: if the window is
    /// too small for it, say so instead of cutting it.
    fn lines(&self, rows: u16, cols: u16) -> Vec<String> {
        let Some(text) = self.text() else {
            return Vec::new();
        };
        let mut lines = wrap(&text, usize::from(cols));
        let room = usize::from(rows.saturating_sub(1)).max(1);
        // A question never hides a delivery note still up: both show, the
        // note first, when there is room for both whole.
        if !self.questions.is_empty()
            && self.delivery_note_up()
            && let Some(note) = &self.note
        {
            let mut both = wrap(&format!("duet > {}", note.text), usize::from(cols));
            both.extend(lines.iter().cloned());
            if both.len() <= room {
                lines = both;
            }
        }
        if lines.len() <= room {
            return lines;
        }
        if self.questions.is_empty() {
            return lines.into_iter().take(room).collect();
        }
        wrap(
            &format!("duet > a guest request does not fit; enlarge the window | {OPTIONS}"),
            usize::from(cols),
        )
        .into_iter()
        .take(room)
        .collect()
    }

    /// Draw the bar on the bottom rows, keeping the agent's cursor, and
    /// repaint any rows it no longer covers.
    fn draw(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let (rows, cols) = self.size();
        let lines = self.lines(rows, cols);
        let height = u16::try_from(lines.len()).unwrap_or(rows);
        // No autowrap while drawing, so a line can never spill onto the next,
        // and no origin mode, so the rows below are the screen's own whatever
        // scroll region the agent set. `ESC 8` gives the agent its origin
        // mode back with its cursor.
        out.write_all(b"\x1b7\x1b[?6l\x1b[?7l")?;
        let screen_rows: Vec<String> = self.screen.screen().rows_formatted(0, cols).collect();
        for row in rows.saturating_sub(self.drawn)..rows.saturating_sub(height) {
            let original = screen_rows.get(usize::from(row)).map_or("", String::as_str);
            write!(out, "\x1b[{};1H\x1b[0m\x1b[2K{original}\x1b[0m", row + 1)?;
        }
        let top = rows.saturating_sub(height);
        for (i, line) in (0_u16..).zip(&lines) {
            write!(
                out,
                "\x1b[{};1H\x1b[0m\x1b[2K\x1b[7m{line}\x1b[0m",
                top + i + 1
            )?;
        }
        out.write_all(b"\x1b[?7h\x1b8")?;
        self.drawn = height;
        out.flush()
    }

    /// Pretend the note up went up `ago`.
    #[cfg(test)]
    fn age_note(&mut self, ago: Duration) {
        if let Some(note) = &mut self.note {
            note.shown = note.shown.checked_sub(ago).unwrap_or(note.shown);
            note.until = note.until.checked_sub(ago).unwrap_or(note.until);
        }
    }

    #[cfg(test)]
    fn arm_now(&mut self) {
        self.shown_at = Instant::now().checked_sub(ARM_AFTER);
    }
}

/// A note on the bar: its text, when it went up, until when it stays, and
/// whether guests or the relay caused it.
struct Note {
    text: String,
    shown: Instant,
    until: Instant,
    from_guest: bool,
    node_join: bool,
}

impl Note {
    fn new(text: String, from_guest: bool) -> Self {
        let shown = Instant::now();
        Self {
            text,
            shown,
            until: shown + NOTE_FOR,
            from_guest,
            node_join: false,
        }
    }
}

/// Split `text` into lines of at most `width` characters. Bar text is
/// printable ASCII (guest text goes through `host::escaped`), so one
/// character is one column.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(width.max(1))
        .map(|chunk| chunk.iter().collect())
        .collect()
}

fn parser(rows: u16, cols: u16) -> vt100::Parser {
    let nonzero = |n| std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN);
    vt100::Parser::new(nonzero(rows), nonzero(cols), 0)
}

mod input;
#[cfg(test)]
mod terminal;

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    fn question(
        overlay: &mut Overlay,
        out: &mut Vec<u8>,
    ) -> std::io::Result<oneshot::Receiver<Answer>> {
        let (reply, answer) = oneshot::channel();
        overlay.ask(
            out,
            Question {
                text: "guest wants to press keys '1'".into(),
                reply,
            },
        )?;
        Ok(answer)
    }

    #[test]
    fn questions_take_the_keyboard_until_answered() -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let mut answer = question(&mut overlay, &mut out)?;
        assert!(String::from_utf8_lossy(&out).contains("y once"));
        // Too soon: a keystroke meant for the agent must not approve.
        assert_eq!(overlay.key(&mut out, b"y")?, KeyAction::Nothing);
        assert!(answer.try_recv().is_err());
        overlay.arm_now();
        assert_eq!(overlay.key(&mut out, b"x")?, KeyAction::Nothing);
        assert!(answer.try_recv().is_err());
        assert_eq!(overlay.key(&mut out, b"y")?, KeyAction::Nothing);
        assert_eq!(answer.try_recv()?, Answer::Once);
        assert_eq!(
            overlay.key(&mut out, b"x")?,
            KeyAction::Forward(b"x".to_vec())
        );
        Ok(())
    }

    #[test]
    fn a_question_answered_elsewhere_leaves_the_bar() -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let answer = question(&mut overlay, &mut out)?;
        overlay.tick(&mut out)?;
        assert_eq!(
            overlay.key(&mut out, b"x")?,
            KeyAction::Nothing,
            "still asked"
        );
        drop(answer);
        overlay.tick(&mut out)?;
        assert_eq!(
            overlay.key(&mut out, b"x")?,
            KeyAction::Forward(b"x".to_vec()),
            "the keyboard is the agent's again"
        );
        Ok(())
    }

    #[test]
    fn a_withdrawn_question_rearms_for_an_identical_next_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let first = question(&mut overlay, &mut out)?;
        let mut second = question(&mut overlay, &mut out)?;
        overlay.arm_now();
        // Answered on the host page, as the person reaches for `y`.
        drop(first);
        overlay.tick(&mut out)?;
        overlay.key(&mut out, b"y")?;
        assert!(
            second.try_recv().is_err(),
            "a key meant for the withdrawn question answered the next one"
        );
        overlay.arm_now();
        overlay.key(&mut out, b"y")?;
        assert_eq!(second.try_recv()?, Answer::Once);
        Ok(())
    }

    #[test]
    fn arrow_keys_do_not_deny() -> Result<(), Box<dyn std::error::Error>> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let mut answer = question(&mut overlay, &mut out)?;
        overlay.arm_now();
        overlay.key(&mut out, b"\x1b[A")?;
        assert!(answer.try_recv().is_err());
        overlay.key(&mut out, b"\x1b")?;
        assert_eq!(answer.try_recv()?, Answer::Deny);
        Ok(())
    }

    #[test]
    fn long_questions_wrap_instead_of_being_cut() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 40);
        let mut out = Vec::new();
        let (reply, _answer) = oneshot::channel();
        let text = format!(
            "guest wants to send prompt \"{}; rm -rf ~\"",
            "a".repeat(100)
        );
        overlay.ask(&mut out, Question { text, reply })?;
        let lines = overlay.lines(24, 40);
        assert!(lines.len() > 3);
        assert!(lines.concat().contains("; rm -rf ~"));
        // Too small to show it whole: say so rather than cut it.
        let tiny = overlay.lines(3, 40);
        assert!(tiny.concat().contains("does not fit"), "{tiny:?}");
        Ok(())
    }

    #[test]
    fn delivery_notes_are_shown_whole_or_refused() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        assert!(overlay.show_whole(&mut out, "delivering for guest: send prompt \"hi\"".into())?);
        // Another note waits instead of replacing it.
        overlay.note(&mut out, "guest Bob says: look here".into())?;
        assert!(
            overlay
                .text()
                .is_some_and(|text| text.contains("delivering"))
        );
        // A second delivery while it is up is not shown: the host asks.
        assert!(!overlay.show_whole(&mut out, "delivering for guest: more".into())?);
        // A question shows below it rather than hiding it.
        let _answer = question(&mut overlay, &mut out)?;
        let lines = overlay.lines(24, 80).concat();
        assert!(
            lines.contains("delivering") && lines.contains("y once"),
            "{lines}"
        );
        // Too small to show whole: refused, never cut.
        let mut tiny = Overlay::new(2, 20);
        assert!(!tiny.show_whole(
            &mut out,
            "delivering for guest: send prompt \"hello there\"".into()
        )?);
        // While a question holds the bar, nothing new counts as shown.
        let mut asking = Overlay::new(24, 80);
        let _answer = question(&mut asking, &mut out)?;
        assert!(!asking.show_whole(&mut out, "delivering for guest: x".into())?);
        Ok(())
    }

    /// Every line the bar shows from now until it is empty.
    fn shown_until_empty(overlay: &mut Overlay, out: &mut Vec<u8>) -> std::io::Result<Vec<String>> {
        let mut shown: Vec<String> = Vec::new();
        for _ in 0..100 {
            let Some(text) = overlay.text() else {
                return Ok(shown);
            };
            if shown.last() != Some(&text) {
                shown.push(text);
            }
            overlay.age_note(NOTE_AT_LEAST);
            overlay.tick(out)?;
        }
        Ok(shown)
    }

    #[test]
    fn quick_notes_each_get_their_time_on_the_bar() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        overlay.guest_note(
            &mut out,
            "room: guest Bo (codex, g2): the real message".into(),
        )?;
        overlay.guest_note(&mut out, "room: guest Bo (codex, g2): never mind".into())?;
        // The second waits: the first is up, not replaced.
        assert!(overlay.text().is_some_and(|text| text.contains("real")));
        overlay.tick(&mut out)?;
        assert!(overlay.text().is_some_and(|text| text.contains("real")));
        assert_eq!(
            shown_until_empty(&mut overlay, &mut out)?,
            [
                "duet > room: guest Bo (codex, g2): the real message",
                "duet > room: guest Bo (codex, g2): never mind",
            ]
        );
        // A note alone stays its whole time.
        overlay.guest_note(&mut out, "alone".into())?;
        overlay.age_note(NOTE_AT_LEAST);
        overlay.tick(&mut out)?;
        assert!(overlay.text().is_some_and(|text| text.contains("alone")));
        // A delivery note shows at once; the note it replaced comes back.
        let mut overlay = Overlay::new(24, 80);
        overlay.guest_note(&mut out, "room: first".into())?;
        assert!(overlay.show_whole(&mut out, "delivering for guest: x".into())?);
        assert_eq!(
            shown_until_empty(&mut overlay, &mut out)?,
            ["duet > delivering for guest: x", "duet > room: first"]
        );
        Ok(())
    }

    #[test]
    fn guest_traffic_cannot_evict_a_private_join() -> anyhow::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let (local, _questions, mut notes, _live) = crate::surface::tests::live_channel();
        assert!(local.private_guest_note("g2 joined from private-laptop"));
        overlay.note(&mut out, "busy".into())?;
        overlay.take(&mut out, notes.try_recv()?)?;
        for _ in 0..=PENDING_NOTES {
            overlay.guest_note(&mut out, "public".into())?;
        }
        let shown = shown_until_empty(&mut overlay, &mut out)?;
        assert!(shown.iter().any(|line| line.contains("private-laptop")));
        Ok(())
    }

    #[test]
    fn too_many_guest_notes_at_once_are_counted() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        for n in 0..=PENDING_NOTES + 3 {
            overlay.guest_note(&mut out, format!("note {n}"))?;
        }
        let shown = shown_until_empty(&mut overlay, &mut out)?;
        assert_eq!(shown.first().map(String::as_str), Some("duet > note 0"));
        assert_eq!(shown[1], "duet > 3 guest notes skipped: too many at once");
        assert_eq!(shown.len(), 2 + PENDING_NOTES, "{shown:?}");
        assert_eq!(
            shown.last().map(String::as_str),
            Some(format!("duet > note {}", PENDING_NOTES + 3).as_str())
        );
        Ok(())
    }

    #[test]
    fn guests_notes_never_hold_back_the_persons_own() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        for n in 0..20 {
            overlay.guest_note(&mut out, format!("room: spam {n}"))?;
        }
        overlay.note(&mut out, "guests are now in mode auto".into())?;
        assert!(
            overlay
                .text()
                .is_some_and(|text| text.contains("mode auto"))
        );
        // A flood after it does not replace it before its time, nor skip it.
        for n in 0..8 {
            overlay.guest_note(&mut out, format!("room: more {n}"))?;
        }
        overlay.tick(&mut out)?;
        assert!(
            overlay
                .text()
                .is_some_and(|text| text.contains("mode auto"))
        );
        // The guest's note it cut short shows again after it.
        let shown = shown_until_empty(&mut overlay, &mut out)?;
        assert_eq!(shown[1], "duet > room: spam 0", "{shown:?}");
        assert_eq!(shown.len(), 1 + 20 + 8, "{shown:?}");
        // Past the queue's limit, the person's note is still never skipped.
        for n in 0..PENDING_NOTES + 20 {
            overlay.guest_note(&mut out, format!("room: spam {n}"))?;
        }
        overlay.note(&mut out, "guests are now in mode bypass".into())?;
        assert!(
            overlay
                .text()
                .is_some_and(|text| text.contains("mode bypass"))
        );
        Ok(())
    }

    #[test]
    fn notes_wait_out_a_question_rather_than_run_out_under_it() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        let _answer = question(&mut overlay, &mut out)?;
        overlay.guest_note(
            &mut out,
            "room: guest Bo (codex, g2): the real message".into(),
        )?;
        overlay.guest_note(&mut out, "room: guest Bo (codex, g2): never mind".into())?;
        overlay.note(&mut out, "guests are now in mode ask".into())?;
        for _ in 0..5 {
            overlay.age_note(NOTE_FOR);
            overlay.tick(&mut out)?;
            assert!(overlay.text().is_some_and(|text| text.contains("y once")));
        }
        overlay.arm_now();
        overlay.key(&mut out, b"n")?;
        overlay.tick(&mut out)?;
        assert_eq!(
            shown_until_empty(&mut overlay, &mut out)?,
            [
                "duet > guests are now in mode ask",
                "duet > room: guest Bo (codex, g2): the real message",
                "duet > room: guest Bo (codex, g2): never mind",
            ]
        );
        // A note already up when a question comes gets its time after it.
        let mut overlay = Overlay::new(24, 80);
        overlay.guest_note(&mut out, "room: up first".into())?;
        let _answer = question(&mut overlay, &mut out)?;
        overlay.age_note(NOTE_FOR);
        overlay.tick(&mut out)?;
        overlay.arm_now();
        overlay.key(&mut out, b"n")?;
        overlay.tick(&mut out)?;
        assert_eq!(overlay.text().as_deref(), Some("duet > room: up first"));
        Ok(())
    }

    #[test]
    fn notes_from_the_surface_go_where_they_belong() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        overlay.take(&mut out, host::Note::from_guest("room: first".into()))?;
        overlay.take(&mut out, host::Note::from_guest("room: second".into()))?;
        // A guest's note waits; the person's shows at once.
        assert_eq!(overlay.text().as_deref(), Some("duet > room: first"));
        overlay.take(
            &mut out,
            host::Note::plain("guests are now in mode ask".into()),
        )?;
        assert_eq!(
            overlay.text().as_deref(),
            Some("duet > guests are now in mode ask")
        );
        let (reply, shown) = oneshot::channel();
        overlay.take(
            &mut out,
            host::Note {
                shown: Some(reply),
                ..host::Note::plain("delivering for guest: x".into())
            },
        )?;
        assert_eq!(shown.blocking_recv().ok(), Some(true));
        assert_eq!(
            shown_until_empty(&mut overlay, &mut out)?,
            [
                "duet > delivering for guest: x",
                "duet > guests are now in mode ask",
                "duet > room: first",
                "duet > room: second",
            ]
        );
        Ok(())
    }

    #[test]
    fn a_question_answered_on_the_host_page_frees_the_notes_it_hid() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        overlay.guest_note(&mut out, "room: up first".into())?;
        let answer = question(&mut overlay, &mut out)?;
        overlay.guest_note(&mut out, "room: then this".into())?;
        overlay.age_note(NOTE_FOR);
        overlay.tick(&mut out)?;
        assert!(overlay.text().is_some_and(|text| text.contains("y once")));
        // Answered elsewhere: the bar drops the question at the next tick.
        drop(answer);
        overlay.tick(&mut out)?;
        assert_eq!(
            shown_until_empty(&mut overlay, &mut out)?,
            ["duet > room: up first", "duet > room: then this"]
        );
        Ok(())
    }

    #[test]
    fn prefix_reaches_duet() -> std::io::Result<()> {
        let mut overlay = Overlay::new(24, 80);
        let mut out = Vec::new();
        assert_eq!(overlay.key(&mut out, &[PREFIX])?, KeyAction::Nothing);
        assert_eq!(overlay.key(&mut out, b"m")?, KeyAction::CycleMode);
        assert_eq!(overlay.key(&mut out, &[PREFIX, b'l'])?, KeyAction::ShowLink);
        assert_eq!(
            overlay.key(&mut out, &[PREFIX, PREFIX])?,
            KeyAction::Forward(vec![PREFIX])
        );
        Ok(())
    }
}
