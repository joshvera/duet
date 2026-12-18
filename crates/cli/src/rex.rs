//! Rex: where duet's private `duet approve` pane floats when the agent runs
//! in a Rex terminal block.
//!
//! Rex sets `REX_BLOCK` in each of its blocks, `REX_SESSION` in newer
//! builds, and `REX_BIN_DIR` to the folder that holds its CLI, which is
//! often not on `PATH`. duet does not read a Rex block's screen, so Rex is
//! never a source to share. It is only where the approval pane opens: a
//! floating layer over the person's window, so the invite and guest input
//! stay off the shared terminal.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::pane::run;

/// The block flavor of a Rex terminal that runs a command.
const TERMINAL: &str = "com.superlogical.terminal.shell";

/// The Rex CLI inside the Mac app, for a block without `REX_BIN_DIR`.
const MAC_BIN: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// Where the pane floats, as parts of the window (x, y, width, height):
/// the lower right, clear of the agent's prompt at the lower left.
const BOUNDS: [f64; 4] = [0.5, 0.55, 0.48, 0.42];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rex {
    /// The session to attach to: `REX_SESSION`, else the block, which
    /// `rex api call -s` resolves to the session that holds it.
    session: String,
    bin: PathBuf,
}

impl Rex {
    /// The Rex block this process runs in, if any.
    pub(crate) fn current() -> Option<Self> {
        Self::from_env(|name| std::env::var(name).ok(), Path::is_file)
    }

    fn from_env(
        var: impl Fn(&str) -> Option<String>,
        exists: impl Fn(&Path) -> bool,
    ) -> Option<Self> {
        let set = |name: &str| var(name).filter(|value| !value.is_empty());
        let block = set("REX_BLOCK")?;
        let session = set("REX_SESSION").unwrap_or(block);
        let bin = set("REX_BIN_DIR")
            .map(|dir| Path::new(&dir).join("rex"))
            .filter(|bin| exists(bin))
            .or_else(|| exists(Path::new(MAC_BIN)).then(|| PathBuf::from(MAC_BIN)))
            .unwrap_or_else(|| PathBuf::from("rex"));
        Some(Self { session, bin })
    }

    /// Run `command` in a new floating layer over the session's active
    /// window, without focusing it, as tmux and Herdr open theirs.
    pub(crate) async fn float(&self, command: &[String]) -> anyhow::Result<()> {
        let args = self.float_args(command);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(&self.bin.to_string_lossy(), &args).await.map(drop)
    }

    fn float_args(&self, command: &[String]) -> Vec<String> {
        // The command is an argument list: Rex starts it without a shell,
        // so nothing in it needs quoting.
        let request = json!({
            "bounds": BOUNDS,
            "focus": false,
            "layout": {
                "block": {
                    "flavor": TERMINAL,
                    "label": "duet approve",
                    "options": { "command": command },
                },
            },
        });
        [
            // Never start a Rex server that is not running already.
            "--autostart=false",
            "api",
            "call",
            "-s",
            &self.session,
            "session.new_layer",
            &request.to_string(),
        ]
        .map(str::to_owned)
        .to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn rex(vars: &[(&str, &str)], bins: &[&str]) -> Option<Rex> {
        Rex::from_env(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            },
            |path| bins.iter().any(|bin| Path::new(bin) == path),
        )
    }

    #[test]
    fn only_a_rex_block_is_rex() {
        assert_eq!(rex(&[], &[MAC_BIN]), None);
        assert_eq!(rex(&[("REX_BLOCK", "")], &[]), None);
        assert_eq!(rex(&[("REX_SESSION", "s1")], &[]), None);
    }

    #[test]
    fn the_session_falls_back_to_the_block() {
        let found = rex(&[("REX_BLOCK", "b1")], &[]);
        assert_eq!(found.map(|rex| rex.session), Some("b1".to_owned()));
        let found = rex(&[("REX_BLOCK", "b1"), ("REX_SESSION", "s1")], &[]);
        assert_eq!(found.map(|rex| rex.session), Some("s1".to_owned()));
    }

    #[test]
    fn the_cli_is_found_off_path() {
        let bin = |vars: &[(&str, &str)], bins: &[&str]| rex(vars, bins).map(|rex| rex.bin);
        let block = ("REX_BLOCK", "b1");
        let dir = ("REX_BIN_DIR", "/opt/rex/bin");
        assert_eq!(
            bin(&[block, dir], &["/opt/rex/bin/rex", MAC_BIN]),
            Some(PathBuf::from("/opt/rex/bin/rex"))
        );
        // A `REX_BIN_DIR` without the CLI in it is passed over.
        assert_eq!(bin(&[block, dir], &[MAC_BIN]), Some(PathBuf::from(MAC_BIN)));
        assert_eq!(bin(&[block], &[]), Some(PathBuf::from("rex")));
    }

    #[test]
    fn the_pane_floats_unfocused_with_its_command_as_arguments() -> anyhow::Result<()> {
        let rex = Rex {
            session: "s1".into(),
            bin: "rex".into(),
        };
        let command = ["/a b/duet", "approve", "--socket", "/tmp/it's"].map(str::to_owned);
        let args = rex.float_args(&command);
        assert_eq!(
            args[..6],
            [
                "--autostart=false",
                "api",
                "call",
                "-s",
                "s1",
                "session.new_layer"
            ]
        );
        let request: Value = serde_json::from_str(&args[6])?;
        assert_eq!(request["focus"], false);
        assert_eq!(request["bounds"], json!(BOUNDS));
        let block = &request["layout"]["block"];
        assert_eq!(block["flavor"], TERMINAL);
        assert_eq!(block["options"]["command"], json!(command));
        Ok(())
    }

    #[test]
    fn the_pane_fits_in_the_window() {
        let [x, y, width, height] = BOUNDS;
        assert!(x >= 0.0 && y >= 0.0 && x + width <= 1.0 && y + height <= 1.0);
    }
}
