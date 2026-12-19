//! `duet install`: register `duet mcp` in every agent harness found, so any
//! session can share itself. pi has no MCP elicitation, so it gets an
//! extension that runs `duet mcp` itself (`pi`).
//!
//! The share tool is never pre-approved: each harness keeps asking the user
//! before an agent shares its session.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    catalog::{self, DuetCommand},
    pi,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Harness {
    Claude,
    Codex,
    Gemini,
    Opencode,
    Pi,
}

pub(crate) const ALL: [Harness; 5] = [
    Harness::Claude,
    Harness::Codex,
    Harness::Gemini,
    Harness::Opencode,
    Harness::Pi,
];

impl Harness {
    /// How the user types duet's command in this harness.
    pub(crate) fn duet_command(self) -> DuetCommand {
        match self {
            Self::Codex => DuetCommand::Skill,
            Self::Claude | Self::Gemini | Self::Opencode | Self::Pi => DuetCommand::Slash,
        }
    }

    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
        }
    }

    /// The registration command, for harnesses that have one.
    fn command(self, exe: &str, relay: Option<&str>) -> Option<Vec<String>> {
        let env: Vec<String> = relay
            .map(|relay| format!("DUET_RELAY={relay}"))
            .into_iter()
            .collect();
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let mut args = match self {
            Self::Claude => s(&["claude", "mcp", "add", "--scope", "user"]),
            Self::Codex => s(&["codex", "mcp", "add"]),
            Self::Gemini => s(&["gemini", "mcp", "add", "--scope", "user"]),
            Self::Opencode | Self::Pi => return None,
        };
        // Env options go after the name and before `--`: Claude's and
        // Gemini's `-e` take several values and would swallow the name.
        args.push("duet".into());
        for pair in &env {
            args.push(if self == Self::Codex { "--env" } else { "-e" }.into());
            args.push(pair.clone());
        }
        args.extend(["--".into(), exe.to_owned(), "mcp".into()]);
        Some(args)
    }
}

pub(crate) fn run(only: &[Harness], relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let chosen: Vec<Harness> = if only.is_empty() {
        ALL.to_vec()
    } else {
        only.to_vec()
    };
    let mut done = 0;
    for harness in chosen {
        if find_in_path(harness.program()).is_none() {
            println!("skip {}: not installed", harness.program());
            continue;
        }
        let result = match (harness, harness.command(&exe, relay)) {
            (Harness::Codex, Some(args)) => run_command(&args, dry_run)
                .and_then(|()| codex_env_vars(dry_run))
                .and_then(|()| write_slash_command(harness, dry_run)),
            (_, Some(args)) => {
                run_command(&args, dry_run).and_then(|()| write_slash_command(harness, dry_run))
            },
            // The extension registers `/duet` itself.
            (Harness::Pi, None) => pi_extension(&exe, relay, dry_run),
            (_, None) => {
                opencode(&exe, relay, dry_run).and_then(|()| write_slash_command(harness, dry_run))
            },
        };
        match result {
            Ok(()) => {
                done += 1;
                println!("ok   {}", harness.program());
                if let Some(note) = launch_note(harness) {
                    println!("{note}");
                }
            },
            Err(error) => println!("fail {}: {error:#}", harness.program()),
        }
    }
    if done > 0 && !dry_run {
        println!(
            "\nRestart running agents, then type `/duet share` (in Codex, `$duet share`) or just \
             ask: \"share this session\". In a running pi, `/reload` loads the extension."
        );
    }
    Ok(())
}

/// What a harness needs at launch that install cannot set for it.
fn launch_note(harness: Harness) -> Option<&'static str> {
    match harness {
        Harness::Claude => Some(CLAUDE_CHANNEL_NOTE),
        Harness::Codex | Harness::Gemini | Harness::Opencode | Harness::Pi => None,
    }
}

const CLAUDE_CHANNEL_NOTE: &str = "  \
note: guest prompts you approve reach Claude Code directly only through duet's channel, a
  research preview (Claude Code 2.1.80 or later). It is a launch flag, not a setting
  install can make, so start Claude Code with it when you want that:
    claude --dangerously-load-development-channels server:duet
  Claude Code asks you to confirm it at startup. Without it, approved prompts wait in
  duet's inbox until your agent reads them (`/duet inbox`). Either way you approve every
  guest prompt first, in Claude Code's own dialog.";

/// Where a harness keeps the user's slash commands, and the file for `/duet`.
pub(crate) fn slash_command(harness: Harness) -> anyhow::Result<(PathBuf, String)> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let env_dir = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let markdown = |hint: bool| {
        let hint = if hint {
            "argument-hint: share [read-only|ask|auto|bypass] [minutes] [code:off|ask] [--record] | join <invite> | leave | status | stop | inbox | guests | kick <name> | lock | audit | room [text] | handoff [guest] [note] | withdraw\n"
        } else {
            ""
        };
        format!(
            "---\ndescription: {}\n{hint}---\n\n{}",
            catalog::COMMAND_DESCRIPTION,
            catalog::command_body(DuetCommand::Slash, "$ARGUMENTS")
        )
    };
    Ok(match harness {
        Harness::Claude => (
            env_dir("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".claude"))
                .join("commands/duet.md"),
            markdown(true),
        ),
        // Codex 0.171 dropped custom prompts (`/prompts:duet`) for skills,
        // typed `$duet`; older versions get the prompt too (`codex_prompt`).
        Harness::Codex => (codex_home()?.join("skills/duet/SKILL.md"), codex_skill()),
        Harness::Opencode => (
            opencode_config()?.with_file_name("command").join("duet.md"),
            markdown(false),
        ),
        // The extension is the command; this is the file `duet doctor` checks.
        Harness::Pi => (pi::extension_path()?, String::new()),
        Harness::Gemini => (
            home.join(".gemini/commands/duet.toml"),
            format!(
                "description = \"{}\"\nprompt = \"\"\"\n{}\"\"\"\n",
                catalog::COMMAND_DESCRIPTION,
                catalog::command_body(DuetCommand::Slash, "{{args}}")
            ),
        ),
    })
}

/// The `$duet` skill of current Codex versions.
fn codex_skill() -> String {
    format!(
        "---\nname: duet\ndescription: \"{}. Use when the user types $duet or asks to share this \
         session.\"\n---\n\nThe user's words after `$duet` are the command. Handle {}",
        catalog::COMMAND_DESCRIPTION,
        catalog::command_body(DuetCommand::Skill, "<command>")
    )
}

/// `/prompts:duet`, for Codex versions before skills.
fn codex_prompt() -> anyhow::Result<(PathBuf, String)> {
    Ok((
        codex_home()?.join("prompts/duet.md"),
        format!(
            "---\ndescription: {}\nargument-hint: share [read-only|ask|auto|bypass] [minutes] [code:off|ask] [--record] | \
             join <invite> | leave | status | stop | inbox | guests | kick <name> | lock | audit | room [text] | handoff \
             [guest] [note] | withdraw\n---\n\n{}",
            catalog::COMMAND_DESCRIPTION,
            catalog::command_body(DuetCommand::Slash, "$ARGUMENTS")
        ),
    ))
}

fn write_slash_command(harness: Harness, dry_run: bool) -> anyhow::Result<()> {
    let mut files = vec![slash_command(harness)?];
    if harness == Harness::Codex {
        files.push(codex_prompt()?);
    }
    for (path, content) in files {
        println!("  write {}", path.display());
        if dry_run {
            continue;
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, content)?;
    }
    Ok(())
}

fn pi_extension(exe: &str, relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let path = pi::extension_path()?;
    println!("  write {}", path.display());
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, pi::extension(exe, relay)?)?;
    Ok(())
}

fn run_command(args: &[String], dry_run: bool) -> anyhow::Result<()> {
    println!("  $ {}", args.join(" "));
    if dry_run {
        return Ok(());
    }
    let Some((program, rest)) = args.split_first() else {
        bail!("empty command");
    };
    let status = std::process::Command::new(program).args(rest).status()?;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

/// What `duet mcp` reads to find the pane (tmux, Herdr, Rex) or Sheprd chat it
/// runs in, and Codex's own directory. Codex starts MCP servers with a
/// minimal environment and passes on only the variables a server names.
const CODEX_ENV_VARS: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SOCKET_PATH",
    "HC_TERMINAL_ID",
    "REX_BLOCK",
    "REX_SESSION",
    "REX_BIN_DIR",
    "SHEPRD_CHAT_ENDPOINT",
    "CODEX_HOME",
    "XDG_RUNTIME_DIR",
];

/// `codex mcp add` has no option for `env_vars`: add the line to the
/// `[mcp_servers.duet]` table it just wrote, leaving the rest of the file
/// as it is.
fn codex_env_vars(dry_run: bool) -> anyhow::Result<()> {
    let path = codex_home()?.join("config.toml");
    println!("  write env_vars for duet in {}", path.display());
    if dry_run {
        return Ok(());
    }
    let config =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let updated = with_env_vars(&config)
        .with_context(|| format!("no [mcp_servers.duet] table in {}", path.display()))?;
    std::fs::write(&path, updated)?;
    Ok(())
}

/// `config` with `env_vars` set in its `[mcp_servers.duet]` table, or
/// `None` without that table.
fn with_env_vars(config: &str) -> Option<String> {
    let header = |line: &str| line.trim_start().starts_with('[');
    let lines: Vec<&str> = config.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.trim() == "[mcp_servers.duet]")?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| header(line))
        .map_or(lines.len(), |offset| start + 1 + offset);
    let names: Vec<String> = CODEX_ENV_VARS
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect();
    let env_vars = format!("env_vars = [{}]", names.join(", "));
    let mut out: Vec<&str> = lines[..=start].to_vec();
    out.push(&env_vars);
    out.extend(
        lines[start + 1..end]
            .iter()
            .filter(|line| !line.trim_start().starts_with("env_vars"))
            .copied(),
    );
    out.extend_from_slice(&lines[end..]);
    Some(out.join("\n") + "\n")
}

fn codex_home() -> anyhow::Result<PathBuf> {
    match std::env::var_os("CODEX_HOME") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => {
            Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".codex"))
        },
    }
}

/// opencode has no `mcp add`; merge an entry into its global config.
fn opencode(exe: &str, relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let path = opencode_config()?;
    let mut entry = json!({ "type": "local", "command": [exe, "mcp"], "enabled": true });
    if let Some(relay) = relay {
        entry["environment"] = json!({ "DUET_RELAY": relay });
    }
    let mut config: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not plain JSON; add this under \"mcp\" yourself: \"duet\": {entry}",
                path.display()
            )
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            json!({ "$schema": "https://opencode.ai/config.json" })
        },
        Err(error) => return Err(error.into()),
    };
    let Some(root) = config.as_object_mut() else {
        bail!("{} is not a JSON object", path.display());
    };
    let mcp = root.entry("mcp").or_insert_with(|| json!({}));
    let Some(mcp) = mcp.as_object_mut() else {
        bail!("\"mcp\" in {} is not an object", path.display());
    };
    mcp.insert("duet".into(), entry);
    println!("  write {}", path.display());
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&config)? + "\n")?;
    Ok(())
}

pub(crate) fn opencode_config() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("opencode").join("opencode.json"))
}

pub(crate) fn find_in_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_commands_use_each_harness_placeholder() -> anyhow::Result<()> {
        let (claude, text) = slash_command(Harness::Claude)?;
        assert!(claude.ends_with("commands/duet.md"));
        assert!(text.starts_with("---\ndescription: "));
        assert!(text.contains("`/duet $ARGUMENTS`, with"));
        let (gemini, text) = slash_command(Harness::Gemini)?;
        assert!(gemini.ends_with(".gemini/commands/duet.toml"));
        assert!(text.contains("`/duet {{args}}`, with"));
        assert!(text.contains("prompt = \"\"\"\n"));
        let (codex, text) = slash_command(Harness::Codex)?;
        assert!(
            codex.ends_with("skills/duet/SKILL.md"),
            "{}",
            codex.display()
        );
        assert!(
            text.starts_with("---\nname: duet\ndescription: \""),
            "{text}"
        );
        assert!(text.contains("Handle `$duet <command>`, with"), "{text}");
        assert!(!text.contains("/duet"), "{text}");
        // What `duet doctor` names for each harness.
        assert_eq!(Harness::Codex.duet_command().name(), "$duet");
        for harness in ALL.into_iter().filter(|harness| *harness != Harness::Codex) {
            assert_eq!(harness.duet_command().name(), "/duet", "{harness:?}");
        }
        let (prompt, text) = codex_prompt()?;
        assert!(prompt.ends_with("prompts/duet.md"));
        assert!(text.contains("`/duet $ARGUMENTS`, with"));
        let (opencode, _) = slash_command(Harness::Opencode)?;
        assert!(
            opencode.ends_with("opencode/command/duet.md"),
            "{}",
            opencode.display()
        );
        Ok(())
    }

    #[test]
    fn codex_gets_the_variables_that_find_its_pane() {
        // As `codex mcp add duet --env DUET_RELAY=x -- /bin/duet mcp` writes it.
        let config = "# mine\nmodel = \"x\"\n\n[mcp_servers.duet]\ncommand = \"/bin/duet\"\n\
                      args = [\"mcp\"]\n\n[mcp_servers.duet.env]\nDUET_RELAY = \"x\"\n";
        let updated = with_env_vars(config).unwrap_or_default();
        let parsed: toml::Table = toml::from_str(&updated).unwrap_or_default();
        let duet = &parsed["mcp_servers"]["duet"];
        let names: Vec<&str> = duet["env_vars"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str())
            .collect();
        assert_eq!(names, CODEX_ENV_VARS);
        assert_eq!(duet["command"].as_str(), Some("/bin/duet"));
        assert_eq!(duet["env"]["DUET_RELAY"].as_str(), Some("x"));
        assert!(updated.starts_with("# mine\nmodel = \"x\"\n"), "{updated}");
        // Installing again replaces the line rather than adding another.
        let again = with_env_vars(&updated).unwrap_or_default();
        assert_eq!(again, updated);
        assert_eq!(
            with_env_vars("[mcp_servers.other]\ncommand = \"o\"\n"),
            None
        );
    }

    #[test]
    fn commands_register_a_stdio_server() {
        let claude = Harness::Claude
            .command("/bin/duet", None)
            .unwrap_or_default();
        assert_eq!(
            claude.join(" "),
            "claude mcp add --scope user duet -- /bin/duet mcp"
        );
        let codex = Harness::Codex
            .command("/bin/duet", Some("https://r"))
            .unwrap_or_default();
        assert_eq!(
            codex.join(" "),
            "codex mcp add duet --env DUET_RELAY=https://r -- /bin/duet mcp"
        );
        let gemini = Harness::Gemini
            .command("/bin/duet", None)
            .unwrap_or_default();
        assert_eq!(
            gemini.join(" "),
            "gemini mcp add --scope user duet -- /bin/duet mcp"
        );
        assert!(Harness::Opencode.command("/bin/duet", None).is_none());
        assert!(Harness::Pi.command("/bin/duet", None).is_none());
    }

    #[test]
    fn pi_gets_an_extension_in_its_agent_dir() -> anyhow::Result<()> {
        let (path, _) = slash_command(Harness::Pi)?;
        assert!(path.ends_with("extensions/duet.ts"), "{}", path.display());
        assert_eq!(path, pi::extension_path()?);
        Ok(())
    }

    #[test]
    fn only_claude_is_told_about_its_channel_flag() {
        let note = launch_note(Harness::Claude).unwrap_or_default();
        let flag = format!(
            "claude --dangerously-load-development-channels server:{}",
            crate::channel::SERVER_NAME
        );
        assert!(note.contains(&flag), "{note}");
        assert!(note.contains("/duet inbox"));
        let registered = Harness::Claude
            .command("/bin/duet", None)
            .unwrap_or_default();
        assert!(registered.contains(&crate::channel::SERVER_NAME.to_owned()));
        for other in [
            Harness::Codex,
            Harness::Gemini,
            Harness::Opencode,
            Harness::Pi,
        ] {
            assert!(launch_note(other).is_none());
        }
    }
}
