//! `duet doctor`: what works here, and what to fix.
//!
//! Read-only: it never opens a session, starts a relay, or changes a
//! harness's configuration.

use std::path::PathBuf;

use anyhow::Context;
use serde_json::Value;

use crate::{
    VERSION,
    host::{self, Probe},
    install::{self, Harness},
    pane::Pane,
    source::{self, Found},
};

/// `owned`: `relay` is the default one, which a share uses only once it
/// proves it is the user's own.
pub(crate) async fn run(
    relay: &str,
    owned: bool,
    tailnet_host: Option<std::net::Ipv4Addr>,
) -> anyhow::Result<()> {
    println!("duet {VERSION}\n");
    println!("relay  {relay}: {}", relay_status(relay, owned).await);
    crate::tailnet::report(tailnet_host).await;
    println!("\nharnesses (`duet install` registers duet in them)");
    for harness in install::ALL {
        println!("  {:<9} {}", harness.program(), harness_status(harness));
    }
    println!("\n`duet mcp` here would share: {}", source_status().await);
    println!("`duet share -- <agent>` always shares the terminal it starts.");
    Ok(())
}

async fn relay_status(relay: &str, owned: bool) -> String {
    match host::probe(relay, owned).await {
        Ok(Probe::Reachable) if owned => "your own relay, reachable".into(),
        Ok(Probe::Reachable) => "reachable".into(),
        Ok(Probe::NotYours(why)) => format!(
            "something answers there but it is NOT your own duet relay ({why}); `duet share` \
             and `duet mcp` will refuse it: stop it, and they start their own"
        ),
        Err(_) if host::starts_on_demand(relay) => {
            "not running; `duet share` and `duet mcp` start one here when needed".into()
        },
        Err(error) => format!(
            "UNREACHABLE ({error:#}); pick another with --relay, DUET_RELAY, or ~/.config/duet/config.toml"
        ),
    }
}

fn harness_status(harness: Harness) -> String {
    if install::find_in_path(harness.program()).is_none() {
        return "not installed".into();
    }
    let mcp = match registration(harness) {
        Ok(true) => "yes",
        Ok(false) => "NO",
        Err(_) => "unknown (config unreadable)",
    };
    let command = match install::slash_command(harness) {
        Ok((path, _)) if path.is_file() => "yes",
        Ok(_) => "NO",
        Err(_) => "unknown",
    };
    let hint = if mcp == "NO" || command == "NO" {
        "  -> run `duet install`"
    } else {
        ""
    };
    format!(
        "mcp: {mcp}, {} command: {command}{hint}",
        harness.duet_command().name()
    )
}

/// Whether the harness's user config registers a `duet` MCP server.
fn registration(harness: Harness) -> anyhow::Result<bool> {
    let path = config_path(harness)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| path.display().to_string()),
    };
    Ok(registers_duet(harness, &text))
}

fn config_path(harness: Harness) -> anyhow::Result<PathBuf> {
    let home = || -> anyhow::Result<PathBuf> {
        Ok(PathBuf::from(
            std::env::var_os("HOME").context("HOME is not set")?,
        ))
    };
    let env_dir = |name: &str| std::env::var_os(name).map(PathBuf::from);
    Ok(match harness {
        Harness::Claude => match env_dir("CLAUDE_CONFIG_DIR") {
            Some(dir) => dir.join(".claude.json"),
            None => home()?.join(".claude.json"),
        },
        Harness::Codex => match env_dir("CODEX_HOME") {
            Some(dir) => dir.join("config.toml"),
            None => home()?.join(".codex/config.toml"),
        },
        Harness::Gemini => home()?.join(".gemini/settings.json"),
        Harness::Opencode => install::opencode_config()?,
        Harness::Pi => crate::pi::extension_path()?,
    })
}

/// `text` is the harness's config file, as [`config_path`] finds it.
fn registers_duet(harness: Harness, text: &str) -> bool {
    let json = || serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
    match harness {
        Harness::Claude | Harness::Gemini => json()["mcpServers"]["duet"].is_object(),
        Harness::Opencode => json()["mcp"]["duet"].is_object(),
        Harness::Pi => text.contains(crate::pi::MARKER),
        Harness::Codex => text.lines().any(|line| {
            matches!(
                line.trim(),
                "[mcp_servers.duet]" | "[mcp_servers.\"duet\"]" | "[mcp_servers.'duet']"
            )
        }),
    }
}

async fn source_status() -> String {
    match source::find().await {
        Found::Sheprd(_) => "this Sheprd chat's conversation".into(),
        Found::Pane(found) => match found.pane {
            Pane::Tmux { id } => format!("this tmux pane's screen ({id})"),
            Pane::Herdr { id } => format!("this Herdr pane's screen ({id})"),
        },
        Found::Harness(found) => source::harness_plan(&found),
        Found::Inbox => inbox_status(
            std::env::var_os("TMUX_PANE").is_some(),
            std::env::var_os("HERDR_PANE_ID").is_some()
                || std::env::var_os("HC_TERMINAL_ID").is_some(),
        ),
    }
}

/// The inbox fallback, with a hint when a multiplexer was there but did not
/// answer.
fn inbox_status(in_tmux: bool, in_herdr: bool) -> String {
    let base = "an inbox: guests see what the agent posts, and their messages wait in \
                share_inbox (no tmux, Herdr, or Sheprd chat found)";
    let hint = match (in_herdr, in_tmux) {
        (true, _) => {
            "; Herdr's pane variables are set, but `herdr pane current` failed or that pane \
             does not show the agent"
        },
        (false, true) => {
            "; TMUX_PANE is set, but tmux did not answer or that pane does not show the agent"
        },
        (false, false) => "",
    };
    format!("{base}{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_duet_in_each_harness_config() {
        let servers = r#"{"mcpServers": {"duet": {"command": "/bin/duet", "args": ["mcp"]}}}"#;
        assert!(registers_duet(Harness::Claude, servers));
        assert!(registers_duet(Harness::Gemini, servers));
        assert!(!registers_duet(Harness::Opencode, servers));
        let opencode = r#"{"mcp": {"duet": {"type": "local", "command": ["/bin/duet", "mcp"]}}}"#;
        assert!(registers_duet(Harness::Opencode, opencode));
        let codex = "model = \"x\"\n\n[mcp_servers.duet]\ncommand = \"/bin/duet\"\n";
        assert!(registers_duet(Harness::Codex, codex));
    }

    #[test]
    fn other_servers_and_bad_configs_do_not_count() {
        let other = r#"{"mcpServers": {"duetx": {}}, "duet": {}}"#;
        assert!(!registers_duet(Harness::Claude, other));
        assert!(!registers_duet(Harness::Claude, "not json"));
        assert!(!registers_duet(
            Harness::Codex,
            "[mcp_servers.duetx]\n# [mcp_servers.duet]"
        ));
    }

    #[test]
    fn inbox_status_says_why_a_pane_was_missed() {
        assert!(!inbox_status(false, false).contains(';'));
        assert!(inbox_status(true, false).contains("TMUX_PANE"));
        assert!(inbox_status(true, true).contains("Herdr"));
    }
}
