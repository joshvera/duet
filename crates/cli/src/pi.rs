//! The pi extension `duet install --harness pi` writes: pi has no MCP
//! elicitation, so the extension (`assets/pi/duet.ts`) runs `duet mcp` and is
//! its client, with this binary's path and the relay filled in.

use std::path::PathBuf;

use anyhow::Context;

const SOURCE: &str = include_str!("../assets/pi/duet.ts");

/// What `duet doctor` looks for in an installed extension.
pub(crate) const MARKER: &str = "duet-pi-extension";

const EXE_LINE: &str = "const INSTALLED_EXE: string | undefined = undefined;";
const RELAY_LINE: &str = "const INSTALLED_RELAY: string | undefined = undefined;";

/// pi's agent directory: `PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
pub(crate) fn agent_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".pi/agent"))
}

/// Where the extension goes: pi loads every `extensions/*.ts` there.
pub(crate) fn extension_path() -> anyhow::Result<PathBuf> {
    Ok(agent_dir()?.join("extensions/duet.ts"))
}

/// The extension, running `exe` and, when given, sharing through `relay`.
/// Values are written as JSON strings, which are valid TypeScript strings.
pub(crate) fn extension(exe: &str, relay: Option<&str>) -> anyhow::Result<String> {
    let literal = |value: &str| serde_json::to_string(value);
    let mut text = SOURCE.replacen(
        EXE_LINE,
        &format!(
            "const INSTALLED_EXE: string | undefined = {};",
            literal(exe)?
        ),
        1,
    );
    if let Some(relay) = relay {
        text = text.replacen(
            RELAY_LINE,
            &format!(
                "const INSTALLED_RELAY: string | undefined = {};",
                literal(relay)?
            ),
            1,
        );
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_has_each_placeholder_once() {
        for needle in [EXE_LINE, RELAY_LINE, MARKER] {
            assert_eq!(SOURCE.matches(needle).count(), 1, "{needle}");
        }
    }

    /// An agent's share never opens the code without the person (`on`
    /// means `ask` there), so pi neither offers nor parses `code:on`.
    #[test]
    fn the_usage_offers_only_the_code_options_it_parses() {
        assert!(!SOURCE.contains("code:on"));
        assert!(SOURCE.contains("[code:off|code:ask]"));
    }

    #[test]
    fn install_fills_in_the_binary_and_relay_as_string_literals() -> anyhow::Result<()> {
        let text = extension("/opt/my \"duet\"/duet", Some("https://relay.example"))?;
        assert!(
            text.contains(r#"const INSTALLED_EXE: string | undefined = "/opt/my \"duet\"/duet";"#)
        );
        assert!(
            text.contains(
                r#"const INSTALLED_RELAY: string | undefined = "https://relay.example";"#
            )
        );
        let text = extension("/bin/duet", None)?;
        assert!(text.contains(RELAY_LINE), "no relay leaves the placeholder");
        assert!(text.contains(MARKER));
        Ok(())
    }

    /// `script` run as TypeScript by node, from stdin (no file to plant
    /// or swap); `None` when node is missing or cannot strip types.
    fn node_ts(script: &str) -> anyhow::Result<Option<std::process::Output>> {
        use std::io::Write as _;
        let run = |script: &str| -> std::io::Result<std::process::Output> {
            let mut child = std::process::Command::new("node")
                .arg("--input-type=module-typescript")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("no stdin"))?
                .write_all(script.as_bytes())?;
            child.wait_with_output()
        };
        // Old node (before 22.18 or 23.6) or type stripping turned off.
        let probe = run("const ok: number = 1; console.log(ok);");
        if !probe.is_ok_and(|probe| probe.status.success() && probe.stdout == b"1\n") {
            eprintln!("node cannot run TypeScript here: skipped");
            return Ok(None);
        }
        Ok(Some(run(script)?))
    }

    #[test]
    fn pi_withdraw_calls_the_handoff_withdrawal_tool() -> anyhow::Result<()> {
        let words = SOURCE.find("const MODES").context("no commands")?;
        let end = SOURCE.find("function limits(").context("no limits")?;
        let parse = SOURCE.find("function parse(").context("no parser")?;
        let register = SOURCE.find("pi.registerCommand(").context("no command")?;
        let script = format!(
            "{}\n{}\nconsole.log(JSON.stringify([parse('withdraw'), COMMANDS.includes('withdraw'), USAGE.includes('| withdraw')]));",
            &SOURCE[words..end],
            &SOURCE[parse..register]
        );
        if let Some(output) = node_ts(&script)? {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(
                result,
                serde_json::json!([{"name":"share_handoff_withdraw","args":{}},true,true])
            );
        }
        Ok(())
    }

    /// The extension's `guestPrompt`, run under node on what
    /// `framing::block` makes: pi shows the guest's name and text, never the
    /// frame. Skipped where node cannot run TypeScript.
    #[test]
    fn the_extension_reads_framed_guest_prompts() -> anyhow::Result<()> {
        let start = SOURCE.find("const GUEST_OPEN").context("no GUEST_OPEN")?;
        let end = SOURCE.find("const MODES").context("no MODES")?;
        let parser = &SOURCE[start..end];
        let framed = crate::framing::block("guest Bob (codex, g2)", "run the tests\n\nthen push");
        let script = format!(
            "{parser}\nconsole.log(JSON.stringify([guestPrompt({framed}), guestPrompt(\"hi\")]));\n",
            framed = serde_json::to_string(&framed)?,
        );
        let Some(output) = node_ts(&script)? else {
            return Ok(());
        };
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            parsed,
            serde_json::json!([
                { "name": "Bob (codex, g2)", "text": "run the tests\n\nthen push" },
                null
            ])
        );
        Ok(())
    }
}
