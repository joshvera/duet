//! A terminal multiplexer pane the agent already runs in: tmux or Herdr.
//!
//! `duet mcp` runs as a child of the agent, so it inherits the pane's
//! environment and can find, read, and type into that pane through the
//! multiplexer's own CLI. [`Beside`] is where the private `duet approve`
//! pane opens: below such a pane, or floating over a Rex window.

use anyhow::{Context, bail};
use duet_protocol::{Key, wire::TermSize};
use serde_json::Value;
use tokio::process::Command;

use crate::rex::Rex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pane {
    Tmux { id: String },
    Herdr { id: String },
}

/// What the pane is running, for the session label.
pub(crate) struct Found {
    pub(crate) pane: Pane,
    pub(crate) label: Option<String>,
}

impl Pane {
    /// The pane this process runs in, if any. Herdr first: Herdr can run
    /// inside tmux, and the innermost multiplexer is the one to share.
    pub(crate) async fn current() -> anyhow::Result<Found> {
        if std::env::var_os("HERDR_PANE_ID").is_some()
            || std::env::var_os("HC_TERMINAL_ID").is_some()
        {
            let out = run("herdr", &["pane", "current"]).await?;
            let json: Value =
                serde_json::from_str(&out).context("unexpected `herdr pane current` output")?;
            let pane = &json["result"]["pane"];
            let id = pane["pane_id"]
                .as_str()
                .context("herdr did not report a pane id")?;
            return Ok(Found {
                pane: Self::Herdr { id: id.to_owned() },
                label: pane["display_agent"].as_str().map(str::to_owned),
            });
        }
        if let Some(id) = std::env::var_os("TMUX_PANE") {
            let id = id.to_string_lossy().into_owned();
            let label = run(
                "tmux",
                &["display", "-p", "-t", &id, "#{pane_current_command}"],
            )
            .await
            .ok()
            .map(|out| out.trim().to_owned());
            return Ok(Found {
                pane: Self::Tmux { id },
                label,
            });
        }
        bail!(
            "this session is not in a tmux or Herdr pane, so duet cannot see its screen. \
             Run the agent with `duet share -- <agent>` instead."
        )
    }

    /// Whether the pane shows process `pid`: it is in the pane's
    /// foreground process group (on the pane's terminal, for tmux). An
    /// inherited pane variable alone proves nothing: a harness started from
    /// a pane's shell (an editor, a background job, a service) keeps it
    /// while the pane shows something else. Any failure is a no.
    pub(crate) async fn shows(&self, pid: u32) -> bool {
        self.shows_with(pid, &System).await
    }

    /// Whether the pane shows the agent `pid`, itself or through the
    /// wrapper that started it in a process group of its own (a chat
    /// adapter, a sandbox): then the wrapper is the pane's foreground job.
    /// Never through a shell: a shell in the foreground shows its prompt,
    /// with the agent at most a background job of it.
    pub(crate) async fn shows_agent(&self, pid: u32) -> bool {
        self.shows_agent_with(pid, &System).await
    }

    async fn shows_with(&self, pid: u32, ask: &impl Ask) -> bool {
        let Ok(ps) = ask
            .run("ps", &["-o", "tty=,pgid=,tpgid=", "-p", &pid.to_string()])
            .await
        else {
            return false;
        };
        let Some(job) = Job::parse(&ps) else {
            return false;
        };
        match self {
            Self::Tmux { id } => ask
                .run("tmux", &["display", "-p", "-t", id, "#{pane_tty}"])
                .await
                .is_ok_and(|tty| job.in_foreground_of(tty.trim())),
            Self::Herdr { id } => ask
                .run("herdr", &["pane", "process-info", "--pane", id])
                .await
                .ok()
                .and_then(|out| serde_json::from_str::<Value>(&out).ok())
                .and_then(|json| {
                    json["result"]["process_info"]["foreground_process_group_id"].as_i64()
                })
                .is_some_and(|group| job.pgid > 0 && job.pgid == group),
        }
    }

    async fn shows_agent_with(&self, pid: u32, ask: &impl Ask) -> bool {
        if self.shows_with(pid, ask).await {
            return true;
        }
        let Some(parent) = ps_field(ask, "ppid=", pid)
            .await
            .and_then(|parent| parent.parse::<u32>().ok())
            .filter(|parent| *parent > 1)
        else {
            return false;
        };
        // The wrapper's own name: the agent's says nothing about whether
        // what started it is a shell at its prompt.
        let Some(name) = ps_field(ask, "comm=", parent).await else {
            return false;
        };
        !is_shell(&name) && self.shows_with(parent, ask).await
    }

    pub(crate) async fn size(&self) -> anyhow::Result<TermSize> {
        match self {
            Self::Tmux { id } => {
                let out = run(
                    "tmux",
                    &["display", "-p", "-t", id, "#{pane_width} #{pane_height}"],
                )
                .await?;
                let mut parts = out.split_whitespace().map(str::parse::<u16>);
                match (parts.next(), parts.next()) {
                    (Some(Ok(cols)), Some(Ok(rows))) => Ok(TermSize { cols, rows }),
                    _ => bail!("unexpected tmux size `{}`", out.trim()),
                }
            },
            Self::Herdr { id } => {
                let out = run("herdr", &["pane", "layout", "--pane", id]).await?;
                let json: Value = serde_json::from_str(&out)?;
                let panes = json["result"]["layout"]["panes"]
                    .as_array()
                    .context("no panes in layout")?;
                let rect = panes
                    .iter()
                    .find(|pane| pane["pane_id"] == id.as_str())
                    .map(|pane| &pane["rect"])
                    .context("pane missing from its layout")?;
                let dim = |key: &str| rect[key].as_u64().and_then(|n| u16::try_from(n).ok());
                match (dim("width"), dim("height")) {
                    (Some(cols), Some(rows)) => Ok(TermSize { cols, rows }),
                    _ => bail!("unexpected herdr pane size"),
                }
            },
        }
    }

    /// The visible screen, with colors, as a full redraw for the relay.
    pub(crate) async fn screen(&self) -> anyhow::Result<Vec<u8>> {
        let text = match self {
            Self::Tmux { id } => run("tmux", &["capture-pane", "-p", "-e", "-t", id]).await?,
            Self::Herdr { id } => {
                run(
                    "herdr",
                    &[
                        "pane", "read", id, "--source", "visible", "--format", "ansi",
                    ],
                )
                .await?
            },
        };
        Ok(redraw(&text))
    }

    pub(crate) async fn send_text(&self, text: &str) -> anyhow::Result<()> {
        match self {
            Self::Tmux { id } => {
                for args in tmux_text(id, text) {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    run("tmux", &args).await?;
                }
                return Ok(());
            },
            // `--` so a prompt starting with `-` is text, not an option.
            Self::Herdr { id } => run("herdr", &["pane", "send-text", id, "--", text]).await,
        }
        .map(drop)
    }

    pub(crate) async fn send_keys(&self, keys: &[Key]) -> anyhow::Result<()> {
        for key in keys {
            if let Key::Char(c) = key {
                self.send_text(&c.to_string()).await?;
                continue;
            }
            match self {
                Self::Tmux { id } => run("tmux", &["send-keys", "-t", id, tmux_key(*key)]).await?,
                Self::Herdr { id } => {
                    run("herdr", &["pane", "send-keys", id, herdr_key(*key)]).await?
                },
            };
        }
        Ok(())
    }

    /// Open `command` in a small pane below this one, without focusing it.
    pub(crate) async fn split_below(&self, command: &[String]) -> anyhow::Result<()> {
        let line = command
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        match self {
            Self::Tmux { id } => {
                run(
                    "tmux",
                    &["split-window", "-d", "-v", "-l", "8", "-t", id, &line],
                )
                .await?;
            },
            Self::Herdr { id } => {
                let out = run(
                    "herdr",
                    &["pane", "split", id, "--direction", "down", "--no-focus"],
                )
                .await?;
                let json: Value = serde_json::from_str(&out)?;
                let new =
                    find_pane_id(&json["result"]).context("herdr did not report the new pane")?;
                run("herdr", &["pane", "run", &new, &line]).await?;
            },
        }
        Ok(())
    }
}

/// Where the private `duet approve` pane opens, off the shared terminal:
/// below the person's tmux or Herdr pane, or else floating over their Rex
/// window.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Beside {
    Pane(Pane),
    Rex(Rex),
}

impl Beside {
    /// The person's pane when there is one, else the Rex block this
    /// process runs in.
    pub(crate) fn find(person: Option<&Found>) -> Option<Self> {
        person
            .map(|found| Self::Pane(found.pane.clone()))
            .or_else(|| Rex::current().map(Self::Rex))
    }

    /// Where the pane opens, for the person: `below` or floating.
    pub(crate) fn place(&self) -> &'static str {
        match self {
            Self::Pane(_) => "below",
            Self::Rex(_) => "floating over the Rex window",
        }
    }

    /// Open `command` there, without focusing it.
    pub(crate) async fn open(&self, command: &[String]) -> anyhow::Result<()> {
        match self {
            Self::Pane(pane) => pane.split_below(command).await,
            Self::Rex(rex) => rex.float(command).await,
        }
    }
}

/// The `tmux` commands that type `text` into pane `id` as it is. tmux takes
/// a `;` that ends an argument for the end of its command, even with `-l`
/// (`a;` would type `a`, `x\;` would type `x;`), so trailing semicolons go
/// by their byte (`-H 3b`).
fn tmux_text(id: &str, text: &str) -> Vec<Vec<String>> {
    let body = text.trim_end_matches(';');
    let args = |rest: &[&str]| {
        ["send-keys", "-t", id]
            .iter()
            .chain(rest)
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>()
    };
    let mut commands = Vec::new();
    if !body.is_empty() {
        commands.push(args(&["-l", "--", body]));
    }
    commands.extend((body.len()..text.len()).map(|_| args(&["-H", "3b"])));
    commands
}

/// How the pane checks ask the system: programs run, their output read.
trait Ask {
    async fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<String>;
}

/// The real system.
struct System;

impl Ask for System {
    async fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<String> {
        run(program, args).await
    }
}

/// One `ps -o <field> -p <pid>` value, trimmed; `None` when `ps` fails or
/// says nothing.
async fn ps_field(ask: &impl Ask, field: &str, pid: u32) -> Option<String> {
    let out = ask
        .run("ps", &["-o", field, "-p", &pid.to_string()])
        .await
        .ok()?;
    let value = out.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Whether `comm` (`-zsh`, `/bin/bash`) names a shell.
fn is_shell(comm: &str) -> bool {
    let name = comm
        .rsplit('/')
        .next()
        .unwrap_or(comm)
        .trim_start_matches('-');
    matches!(
        name,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "xonsh"
            | "login"
    )
}

/// A process's terminal and process groups, as `ps -o tty=,pgid=,tpgid=`
/// prints them.
#[derive(Debug, PartialEq, Eq)]
struct Job {
    /// `ttys003` or `pts/3`; `??` or `?` with no terminal.
    tty: String,
    pgid: i64,
    /// The foreground process group of its terminal.
    tpgid: i64,
}

impl Job {
    fn parse(ps: &str) -> Option<Self> {
        let mut fields = ps.split_whitespace();
        let job = Self {
            tty: fields.next()?.to_owned(),
            pgid: fields.next()?.parse().ok()?,
            tpgid: fields.next()?.parse().ok()?,
        };
        fields.next().is_none().then_some(job)
    }

    /// Whether `tty` (`/dev/ttys003`) is its controlling terminal and its
    /// process group is that terminal's foreground one.
    fn in_foreground_of(&self, tty: &str) -> bool {
        tty.strip_prefix("/dev/") == Some(self.tty.as_str())
            && self.pgid > 0
            && self.pgid == self.tpgid
    }
}

/// The first `pane_id` in a Herdr result that is not nested under `layout`.
fn find_pane_id(result: &Value) -> Option<String> {
    result
        .get("pane")
        .and_then(|pane| pane["pane_id"].as_str())
        .or_else(|| result["pane_id"].as_str())
        .map(str::to_owned)
}

fn tmux_key(key: Key) -> &'static str {
    match key {
        Key::Enter => "Enter",
        Key::Escape => "Escape",
        Key::Tab => "Tab",
        Key::Backspace => "BSpace",
        Key::Up => "Up",
        Key::Down => "Down",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::CtrlC => "C-c",
        Key::CtrlD => "C-d",
        Key::Char(_) => "",
    }
}

fn herdr_key(key: Key) -> &'static str {
    match key {
        Key::Enter => "enter",
        Key::Escape => "esc",
        Key::Tab => "tab",
        Key::Backspace => "backspace",
        Key::Up => "up",
        Key::Down => "down",
        Key::Left => "left",
        Key::Right => "right",
        Key::CtrlC => "ctrl+c",
        Key::CtrlD => "ctrl+d",
        Key::Char(_) => "",
    }
}

/// Clear, home, then the captured lines with terminal line endings.
fn redraw(text: &str) -> Vec<u8> {
    let body = text.trim_end_matches('\n').replace('\n', "\r\n");
    format!("\x1b[0m\x1b[H\x1b[2J{body}").into_bytes()
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

pub(crate) async fn run(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_clears_and_uses_crlf() {
        assert_eq!(redraw("a\nb\n\n"), b"\x1b[0m\x1b[H\x1b[2Ja\r\nb".to_vec());
    }

    /// Only the foreground job of the pane's own terminal is shown there.
    #[test]
    fn a_pane_shows_only_the_foreground_job_of_its_terminal() {
        let job = |ps: &str| Job::parse(ps);
        let shown = job(" ttys003  4242  4242\n");
        assert!(shown.is_some_and(|job| job.in_foreground_of("/dev/ttys003")));
        let linux = job("pts/3 4242 4242");
        assert!(linux.is_some_and(|job| job.in_foreground_of("/dev/pts/3")));
        // Another terminal: the harness runs in another pane or window.
        let elsewhere = job("ttys007 4242 4242");
        assert!(elsewhere.is_some_and(|job| !job.in_foreground_of("/dev/ttys003")));
        // A background job of the pane's shell, or an editor started there.
        let background = job("ttys003 4242 5000");
        assert!(background.is_some_and(|job| !job.in_foreground_of("/dev/ttys003")));
        // No terminal at all: a service, or a client started detached.
        for detached in ["?? 4242 0", "? 4242 -1"] {
            let detached = job(detached);
            assert!(detached.is_some_and(|job| !job.in_foreground_of("/dev/ttys003")));
        }
        assert_eq!(job(""), None);
        assert_eq!(job("ttys003 x 1"), None);
    }

    /// Checked against tmux 3.7c: `a;`, `;`, `b\;` and `end;;` arrive
    /// whole this way, and lose a `;` or a `\` with `-l` alone.
    #[test]
    fn trailing_semicolons_reach_tmux_by_their_byte() {
        let line = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            tmux_text("%1", "a; b"),
            [line(&["send-keys", "-t", "%1", "-l", "--", "a; b"])]
        );
        assert_eq!(
            tmux_text("%1", "b\\;;"),
            [
                line(&["send-keys", "-t", "%1", "-l", "--", "b\\"]),
                line(&["send-keys", "-t", "%1", "-H", "3b"]),
                line(&["send-keys", "-t", "%1", "-H", "3b"]),
            ]
        );
        assert_eq!(
            tmux_text("%1", ";"),
            [line(&["send-keys", "-t", "%1", "-H", "3b"])]
        );
    }

    #[test]
    fn shells_are_never_taken_for_a_wrapper() {
        for shell in ["-zsh", "/bin/bash", "fish", "login"] {
            assert!(is_shell(shell), "{shell}");
        }
        for wrapper in ["sheprd-acp", "/usr/local/bin/node", "bwrap"] {
            assert!(!is_shell(wrapper), "{wrapper}");
        }
    }

    /// Answers from a table of `program args…` lines; anything else fails,
    /// as a missing program would.
    struct Table(Vec<(String, String)>);

    impl Ask for Table {
        async fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<String> {
            let line = std::iter::once(program)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            self.0
                .iter()
                .find(|(asked, _)| *asked == line)
                .map(|(_, out)| out.clone())
                .with_context(|| format!("no answer for `{line}`"))
        }
    }

    /// Process 400 (the agent, named `agent`) on `ttys042`, in its own
    /// group, started by process 300 named `parent`, which is the
    /// foreground job of that terminal. The tmux pane `%1` is on
    /// `ttys042`; Herdr's pane `p1` has 300 in the foreground.
    fn tree(agent: &str, parent: &str) -> Table {
        let line = |asked: &str, out: &str| (asked.to_owned(), out.to_owned());
        Table(vec![
            line("ps -o tty=,pgid=,tpgid= -p 400", "ttys042 400 300"),
            line("ps -o ppid= -p 400", "  300"),
            line("ps -o comm= -p 400", agent),
            line("ps -o tty=,pgid=,tpgid= -p 300", "ttys042 300 300"),
            line("ps -o comm= -p 300", parent),
            line("tmux display -p -t %1 #{pane_tty}", "/dev/ttys042"),
            line(
                "herdr pane process-info --pane p1",
                r#"{"result":{"process_info":{"foreground_process_group_id":300}}}"#,
            ),
        ])
    }

    /// A harness run as a background job of the pane's shell, with the
    /// shell at its prompt, is not what the pane shows, whatever the
    /// harness itself is called; a wrapper in the foreground that started
    /// it is.
    #[tokio::test]
    async fn a_background_job_of_the_panes_shell_is_not_shown() {
        let panes = [
            Pane::Tmux { id: "%1".into() },
            Pane::Herdr { id: "p1".into() },
        ];
        for pane in &panes {
            for shell in ["-zsh", "/bin/bash", "fish"] {
                for agent in ["codex", "node", "zsh"] {
                    assert!(
                        !pane.shows_agent_with(400, &tree(agent, shell)).await,
                        "{pane:?}: {agent} under {shell}"
                    );
                }
            }
            for wrapper in ["sheprd-acp", "/usr/bin/bwrap"] {
                assert!(
                    pane.shows_agent_with(400, &tree("claude", wrapper)).await,
                    "{pane:?}: claude under {wrapper}"
                );
            }
            // A parent `ps` cannot name is no wrapper.
            let mut unnamed = tree("claude", "sheprd-acp");
            unnamed.0.retain(|(asked, _)| asked != "ps -o comm= -p 300");
            assert!(!pane.shows_agent_with(400, &unnamed).await, "{pane:?}");
        }
    }

    #[test]
    fn shell_quoting_is_safe() {
        assert_eq!(shell_quote("/usr/bin/duet"), "/usr/bin/duet");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }
}
