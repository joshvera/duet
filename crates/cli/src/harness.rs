//! Which agent harness started `duet mcp`, found from the process tree.
//!
//! Harnesses start MCP servers as children, sometimes through a shell or
//! a launcher such as `npx` or `mise`, so ancestors are checked closest
//! first, through shells and launchers only: any other program in between
//! (a test runner, an editor) means `duet mcp` was not started by the
//! harness, and none is found.

use std::path::Path;

/// Ancestors checked above `duet mcp`.
const MAX_DEPTH: usize = 4;

/// Programs a harness may start `duet mcp` through.
const LAUNCHERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "env", "node", "bun", "deno", "npx", "npm", "pnpm",
    "bunx", "mise", "uv", "uvx",
];

fn is_launcher(program: &str) -> bool {
    Path::new(program.trim().trim_start_matches('-'))
        .file_name()
        .is_some_and(|name| LAUNCHERS.contains(&name.to_string_lossy().as_ref()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Harness {
    ClaudeCode,
    Codex,
    Opencode,
}

impl Harness {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Opencode => "opencode",
        }
    }

    /// The harness a program name belongs to, such as `claude` or
    /// `opencode.exe`.
    pub(crate) fn from_program(program: &str) -> Option<Self> {
        let name = Path::new(program.trim())
            .file_name()?
            .to_string_lossy()
            .to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        match name {
            "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }
}

/// A harness process that is an ancestor of this one.
#[derive(Clone, Debug)]
pub(crate) struct Found {
    pub(crate) harness: Harness,
    pub(crate) pid: u32,
    /// Its command line, split on spaces (good enough for flag checks).
    pub(crate) args: Vec<String>,
}

impl Found {
    /// A harness server, such as opencode 2's background service
    /// (`opencode serve --service`): it starts MCP servers for every
    /// client, with the environment of wherever it was started, so its
    /// terminal pane is not the person's.
    pub(crate) fn is_server(&self) -> bool {
        self.harness == Harness::Opencode && self.args.iter().any(|arg| arg == "serve")
    }

    /// Whether its command line says the harness answers MCP questions
    /// itself, without showing them: Codex with approvals turned off
    /// declines every elicitation at once. Its config file can say so too;
    /// `elicit` catches that from how fast the answers come.
    pub(crate) fn answers_questions_itself(&self) -> bool {
        self.harness == Harness::Codex && codex_skips_approvals(&self.args)
    }
}

/// `--dangerously-bypass-approvals-and-sandbox`, `--yolo`, `-a never`, or
/// `-c approval_policy=never` (or granular `mcp_elicitations=false`).
fn codex_skips_approvals(args: &[String]) -> bool {
    let never = |text: &str| text.trim_matches(['"', '\'']) == "never";
    let overrides_off = |pair: &str| {
        let pair: String = pair.chars().filter(|c| !c.is_whitespace()).collect();
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        let value = value.trim_matches(['"', '\'']);
        (key == "approval_policy" && value == "never")
            || (key.ends_with("mcp_elicitations") && value == "false")
    };
    args.iter().enumerate().any(|(i, arg)| {
        let next = args.get(i + 1).map(String::as_str).unwrap_or_default();
        match arg.as_str() {
            "--dangerously-bypass-approvals-and-sandbox" | "--yolo" => true,
            "-a" | "--ask-for-approval" => never(next),
            "-c" | "--config" => overrides_off(next),
            _ => {
                arg.strip_prefix("--ask-for-approval=").is_some_and(never)
                    || arg.strip_prefix("--config=").is_some_and(overrides_off)
            },
        }
    })
}

/// The harness running this process, if one is found.
pub(crate) fn detect() -> Option<Found> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..MAX_DEPTH {
        let process = Process::read(pid)?;
        let harness = Harness::from_program(&process.comm).or_else(|| {
            // Scripts run by an interpreter (`node …/claude`) show the
            // interpreter as their program.
            process
                .args
                .iter()
                .take(2)
                .find_map(|arg| Harness::from_program(arg))
        });
        if let Some(harness) = harness {
            return Some(Found {
                harness,
                pid,
                args: process.args,
            });
        }
        if process.ppid <= 1 || !is_launcher(&process.comm) {
            return None;
        }
        pid = process.ppid;
    }
    None
}

/// The agent that this process runs under, however far up and through any
/// program, for commands that only a person may give. An error means that it
/// could not be found out, which is no better than an agent.
pub(crate) fn agent_above() -> anyhow::Result<Option<&'static str>> {
    let table = Table::read()?;
    table.agent_above(std::process::id())
}

/// Programs that are agents, beyond those duet has adapters for.
const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "pi",
    "agy",
    "gemini",
    "aider",
    "amp",
    "cursor-agent",
    "goose",
    "copilot",
    "droid",
    "crush",
    "qwen",
];

/// The same, by where a script or a versioned binary of theirs is.
const AGENT_PATHS: &[(&str, &str)] = &[
    ("/claude/versions/", "claude"),
    ("@anthropic-ai/claude-code", "claude"),
    ("@openai/codex", "codex"),
    ("@google/gemini-cli", "gemini"),
    ("pi-coding-agent", "pi"),
];

/// The agent that a program name or path belongs to.
fn agent(program: &str) -> Option<&'static str> {
    let program = program.trim().trim_start_matches('-').to_lowercase();
    let name = Path::new(&program).file_name()?.to_string_lossy();
    let stem = [".exe", ".js", ".mjs", ".cjs", ".py"]
        .iter()
        .find_map(|end| name.strip_suffix(end))
        .unwrap_or(&name);
    AGENTS
        .iter()
        .find(|agent| **agent == stem)
        .copied()
        .or_else(|| {
            AGENT_PATHS
                .iter()
                .find(|(part, _)| program.contains(part))
                .map(|(_, agent)| *agent)
        })
}

/// Where systems keep `ps`.
const PS: [&str; 3] = ["/bin/ps", "/usr/bin/ps", "/run/current-system/sw/bin/ps"];

/// The system's own `ps`, with nothing from this process's environment: the
/// agent it is asked about may have chosen both PATH and the rest.
fn ps() -> anyhow::Result<std::process::Command> {
    let path = PS.iter().find(|path| Path::new(path).is_file());
    let path = path.ok_or_else(|| anyhow::anyhow!("this system has no ps where one belongs"))?;
    let mut command = std::process::Command::new(path);
    command.env_clear();
    Ok(command)
}

/// Every process there is, as one look at the system showed them.
struct Table(std::collections::HashMap<u32, Process>);

impl Table {
    fn read() -> anyhow::Result<Self> {
        let ps = |fields: &str| -> anyhow::Result<String> {
            let output = ps()?.args(["-A", "-ww", "-o", fields]).output()?;
            anyhow::ensure!(output.status.success(), "ps failed");
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let mut table = std::collections::HashMap::new();
        for line in ps("pid=,ppid=,comm=")?.lines() {
            let mut fields = line.split_whitespace();
            let (Some(pid), Some(ppid)) = (fields.next(), fields.next()) else {
                continue;
            };
            let process = Process {
                ppid: ppid.parse()?,
                comm: fields.collect::<Vec<_>>().join(" "),
                args: Vec::new(),
            };
            table.insert(pid.parse()?, process);
        }
        for line in ps("pid=,args=")?.lines() {
            let mut fields = line.split_whitespace();
            let pid = fields.next().and_then(|pid| pid.parse::<u32>().ok());
            if let Some(process) = pid.and_then(|pid| table.get_mut(&pid)) {
                process.args = fields.map(str::to_owned).collect();
            }
        }
        Ok(Self(table))
    }

    fn agent_above(&self, me: u32) -> anyhow::Result<Option<&'static str>> {
        let unfinished = || anyhow::anyhow!("could not find out which programs started this one");
        let mut pid = self.0.get(&me).ok_or_else(unfinished)?.ppid;
        // More steps than processes would be a circle.
        for _ in 0..=self.0.len() {
            if pid == 0 {
                return Ok(None);
            }
            let process = self.0.get(&pid).ok_or_else(unfinished)?;
            // A script shows its interpreter as its program.
            let names = std::iter::once(&process.comm).chain(process.args.iter().take(3));
            if let Some(agent) = names.map(String::as_str).find_map(agent) {
                return Ok(Some(agent));
            }
            pid = process.ppid;
        }
        Err(unfinished())
    }
}

/// The name of the program that started `duet mcp`.
pub(crate) fn parent_name() -> Option<String> {
    let process = Process::read(std::os::unix::process::parent_id())?;
    let name = Path::new(&process.comm)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    (!name.is_empty()).then_some(name)
}

struct Process {
    ppid: u32,
    comm: String,
    args: Vec<String>,
}

impl Process {
    fn read(pid: u32) -> Option<Self> {
        let pid = pid.to_string();
        let ps = |field: &str| {
            let output = ps().ok()?.args(["-o", field, "-p", &pid]).output().ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        Some(Self {
            ppid: ps("ppid=")?.parse().ok()?,
            comm: ps("comm=")?,
            args: ps("args=")?.split_whitespace().map(str::to_owned).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_name_their_harness() {
        let cases = [
            ("/Users/me/.local/bin/claude", Some(Harness::ClaudeCode)),
            ("codex", Some(Harness::Codex)),
            (
                "/x/node_modules/@opencode/cli/bin/opencode.exe",
                Some(Harness::Opencode),
            ),
            ("/bin/zsh", None),
            ("claude-helper", None),
        ];
        for (program, expected) in cases {
            assert_eq!(Harness::from_program(program), expected, "{program}");
        }
    }

    #[test]
    fn only_shells_and_launchers_are_walked_through() {
        for program in ["/bin/zsh", "-zsh", "node", "/opt/homebrew/bin/npx"] {
            assert!(is_launcher(program), "{program}");
        }
        for program in ["cargo", "e2e-1234abcd", "nvim", "duet"] {
            assert!(!is_launcher(program), "{program}");
        }
    }

    #[test]
    fn opencode_servers_are_not_the_persons_terminal() {
        let found = |harness, args: &[&str]| Found {
            harness,
            pid: 1,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        };
        assert!(
            found(
                Harness::Opencode,
                &["/x/opencode.exe", "serve", "--service"]
            )
            .is_server()
        );
        assert!(!found(Harness::Opencode, &["opencode", "/repo"]).is_server());
        assert!(!found(Harness::Codex, &["codex", "serve"]).is_server());
    }

    #[test]
    fn codex_without_approvals_answers_questions_itself() {
        let found = |line: &str, harness| Found {
            harness,
            pid: 1,
            args: line.split_whitespace().map(str::to_owned).collect(),
        };
        for line in [
            "codex --dangerously-bypass-approvals-and-sandbox",
            "codex --yolo resume",
            "codex -a never",
            "codex --ask-for-approval=never",
            "codex -c approval_policy=\"never\"",
            "codex --config=approval_policy=never",
            "codex -c approval_policy.granular.mcp_elicitations=false",
        ] {
            assert!(
                found(line, Harness::Codex).answers_questions_itself(),
                "{line}"
            );
        }
        for line in [
            "codex",
            "codex -a on-request --approve-for-me",
            "codex -c model=never",
            "codex resume never",
            "codex -c approval_policy.granular.mcp_elicitations=true",
        ] {
            assert!(
                !found(line, Harness::Codex).answers_questions_itself(),
                "{line}"
            );
        }
        let claude = found(
            "claude --dangerously-bypass-approvals-and-sandbox",
            Harness::ClaudeCode,
        );
        assert!(!claude.answers_questions_itself());
    }

    #[test]
    fn reads_this_process_tree() {
        assert!(Process::read(std::process::id()).is_some_and(|p| p.ppid > 0));
    }

    fn table(processes: &[(u32, u32, &str)]) -> Table {
        let process = |(pid, ppid, args): &(u32, u32, &str)| {
            let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
            let comm = args[0].clone();
            let ppid = *ppid;
            (*pid, Process { ppid, comm, args })
        };
        Table(processes.iter().map(process).collect())
    }

    #[test]
    fn an_agent_is_found_however_far_up_and_through_any_program() -> anyhow::Result<()> {
        for (program, agent) in [
            ("claude", "claude"),
            ("/opt/x/codex exec hi", "codex"),
            ("node /x/@openai/codex/bin/run.js", "codex"),
            ("/me/.local/share/claude/versions/2.1.0", "claude"),
            ("python3 -m /x/aider.py", "aider"),
        ] {
            let deep = table(&[
                (1, 0, "launchd"),
                (10, 1, program),
                (11, 10, "zsh"),
                (12, 11, "make all"),
                (13, 12, "script -q"),
                (14, 13, "vim"),
                (15, 14, "bash"),
                (16, 15, "expect"),
                (17, 16, "duet thread invite"),
            ]);
            assert_eq!(deep.agent_above(17)?, Some(agent), "{program}");
        }
        let person = table(&[
            (1, 0, "launchd"),
            (10, 1, "Terminal"),
            (11, 10, "-zsh"),
            (12, 11, "duet thread invite codex"),
        ]);
        assert_eq!(person.agent_above(12)?, None, "its own words do not count");
        Ok(())
    }

    #[test]
    fn a_walk_that_cannot_finish_is_an_error() {
        let cut = table(&[(11, 10, "zsh"), (12, 11, "duet")]);
        assert!(cut.agent_above(12).is_err(), "an ancestor is missing");
        let circle = table(&[(10, 11, "zsh"), (11, 10, "zsh"), (12, 11, "duet")]);
        assert!(circle.agent_above(12).is_err());
        assert!(circle.agent_above(99).is_err(), "not even itself");
    }

    #[test]
    fn this_machine_can_be_walked() -> anyhow::Result<()> {
        agent_above().map(|_| ())
    }
}
