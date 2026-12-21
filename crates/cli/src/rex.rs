//! Rex: where `duet join` opens its live view beside the agent when the
//! agent runs in a Rex terminal block.
//!
//! Rex sets `REX_BLOCK` in each of its blocks and `REX_BIN_DIR` to the
//! folder that holds its CLI, which is often not on `PATH`. duet never
//! reads a Rex block's screen, so Rex is never a source to share: it is
//! only somewhere to open a pane.

use std::path::{Path, PathBuf};

use crate::pane::run;

/// The Rex CLI inside the Mac app, for a block without `REX_BIN_DIR`.
const MAC_BIN: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rex {
    /// The block this process runs in, which also names its session.
    block: String,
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
        let bin = set("REX_BIN_DIR")
            .map(|dir| Path::new(&dir).join("rex"))
            .filter(|bin| exists(bin))
            .or_else(|| exists(Path::new(MAC_BIN)).then(|| PathBuf::from(MAC_BIN)))
            .unwrap_or_else(|| PathBuf::from("rex"));
        Some(Self { block, bin })
    }

    /// Run `command` in a new block to the right of this one, without
    /// focusing it, as tmux and Herdr open theirs.
    pub(crate) async fn split_right(&self, label: &str, command: &[String]) -> anyhow::Result<()> {
        let args = self.split_args(label, command);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(&self.bin.to_string_lossy(), &args).await.map(drop)
    }

    fn split_args(&self, label: &str, command: &[String]) -> Vec<String> {
        // `--shell=none` starts the command as an argument list, so
        // nothing in it needs quoting.
        let mut args: Vec<String> = [
            // Never start a Rex server that is not running already.
            "--autostart=false",
            "split",
            "-b",
            &self.block,
            "--split=right",
            "--focus=false",
            "--shell=none",
            "--label",
            label,
            "--",
        ]
        .map(str::to_owned)
        .to_vec();
        args.extend(command.iter().cloned());
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(rex(&[("REX_BLOCK", "")], &[MAC_BIN]), None);
        assert_eq!(
            rex(&[("REX_BLOCK", "b1")], &[]).map(|rex| rex.block),
            Some("b1".to_owned())
        );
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
    fn the_view_opens_right_unfocused_with_its_command_as_arguments() {
        let rex = Rex {
            block: "block:b1".into(),
            bin: "rex".into(),
        };
        let command = ["/a b/duet", "join", "--link-file", "/tmp/it's"].map(str::to_owned);
        let args = rex.split_args("duet view", &command);
        let (options, run) = args.split_at(args.len() - command.len());
        assert_eq!(run, command);
        assert_eq!(
            options.first().map(String::as_str),
            Some("--autostart=false")
        );
        assert_eq!(options.last().map(String::as_str), Some("--"));
        for wanted in [
            "split",
            "block:b1",
            "--split=right",
            "--focus=false",
            "--shell=none",
        ] {
            assert!(
                options.iter().any(|arg| arg == wanted),
                "{wanted}: {args:?}"
            );
        }
    }
}
