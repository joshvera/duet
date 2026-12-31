mod acp;
mod approve;
mod audit;
mod catalog;
mod channel;
mod client_source;
mod clock;
mod code;
mod config;
mod conn;
mod conversation;
mod doctor;
mod e2e;
mod elicit;
mod framing;
mod guests;
mod handoff;
mod harness;
mod host;
mod inbox;
mod install;
mod invite;
mod join;
mod mcp_peer;
mod mcp_server;
mod opencode;
mod overlay;
mod page;
mod pair;
mod pane;
mod person;
mod pi;
mod recording;
mod relay;
mod reviews;
mod rex;
mod rights;
mod room;
mod share;
mod sheprd;
mod sink;
mod source;
mod specialist;
mod surface;
mod tailnet;
mod thread;
mod transcript;
mod usage;

use std::{ffi::OsString, path::PathBuf, time::Duration};

use clap::{Args, Parser, Subcommand, ValueEnum};
use duet_protocol::{Mode, code::CodeAccess};

/// `duet --version`: the package version and the commit it was built from.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("DUET_GIT_COMMIT"),
    ")"
);

/// How guests reach a share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Transport {
    /// The duet relay (`--relay`), which sees the session in plain text.
    #[default]
    Relay,
    /// Sheprd's relays, end-to-end encrypted; guests run `duet join`.
    Sheprd,
    /// Direct encrypted TCP on this node's Tailscale IPv4.
    Tailnet,
}

/// Where shares go, for `duet share` and `duet mcp`.
#[derive(Args, Clone, Debug)]
pub(crate) struct Route {
    /// Relay URL, for `--via relay` (default: `relay` in
    /// ~/.config/duet/config.toml, else a relay on this machine, started on
    /// demand).
    #[arg(long, env = "DUET_RELAY")]
    relay: Option<String>,
    /// How guests reach the share.
    #[arg(long, env = "DUET_VIA", value_enum, default_value_t)]
    via: Transport,
    /// Restrict the first tailnet invite to this stable node ID.
    #[arg(long)]
    tailnet_node: Option<duet_protocol::identity::StableNodeId>,
    /// A Sheprd relay to listen on with `--via sheprd`, instead of Sheprd's
    /// own list (repeatable, or comma-separated in the variable).
    #[arg(
        long = "sheprd-relay",
        env = "DUET_SHEPRD_RELAYS",
        value_delimiter = ','
    )]
    sheprd_relays: Vec<String>,
    /// No private host page for this share: approvals stay on this
    /// machine, and the relay can never answer them. Also `host_page =
    /// false` in the config file.
    #[arg(long, env = "DUET_NO_HOST_PAGE")]
    no_host_page: bool,
}

impl Route {
    pub(crate) fn via(&self, transport: Transport) -> anyhow::Result<host::Via> {
        anyhow::ensure!(
            self.tailnet_node.is_none() || transport == Transport::Tailnet,
            "--tailnet-node requires --via tailnet"
        );
        Ok(match transport {
            Transport::Tailnet => host::Via::Tailnet(self.tailnet_node.clone()),
            Transport::Relay => {
                let (url, default) = config::relay_choice(self.relay.clone())?;
                host::Via::Relay {
                    owned: default && host::starts_on_demand(&url),
                    url,
                    host_page: !self.no_host_page && config::host_page()?,
                }
            },
            Transport::Sheprd => host::Via::Sheprd(self.sheprd_relays.clone()),
        })
    }

    pub(crate) fn transport(&self) -> Transport {
        self.via
    }
}

/// Caps on what each guest's prompts may cost the host.
#[derive(Args, Clone, Debug)]
pub(crate) struct CapArgs {
    /// Refuse a guest's prompts once the turns they started used this many
    /// tokens (input, cached input, and output).
    #[arg(long, value_name = "TOKENS")]
    guest_max_tokens: Option<u64>,
    /// Refuse a guest's prompts once their turns cost this many US
    /// dollars, where the session reports cost.
    #[arg(long, value_name = "USD")]
    guest_max_cost: Option<f64>,
}

impl CapArgs {
    pub(crate) fn cap(&self) -> anyhow::Result<duet_protocol::usage::Cap> {
        let cost_micros = match self.guest_max_cost {
            Some(dollars) => Some(
                usage::dollars_to_micros(dollars)
                    .ok_or_else(|| anyhow::anyhow!("--guest-max-cost must be a positive amount"))?,
            ),
            None => None,
        };
        Ok(duet_protocol::usage::Cap {
            tokens: self.guest_max_tokens,
            cost_micros,
        })
    }
}

/// Pair programming for agents — across teammates, machines, and harnesses.
#[derive(Parser)]
#[command(version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Share a recorded terminal via Sheprd or tailnet for two hours, with one reusable invite capped at auto.
    Pair(pair::Args),
    /// Run an agent in a shared terminal and print a join link for it.
    Share {
        /// Guest permission mode: read-only, ask, auto (asks only for
        /// critical input), or bypass.
        #[arg(long, default_value = "read-only")]
        mode: Mode,
        /// How long the link stays valid, in minutes.
        #[arg(long, default_value_t = 30)]
        ttl_minutes: u64,
        /// Whether guests may read this git repository's code, read-only:
        /// off, ask (you are asked on each guest's first read), or on.
        #[arg(long, default_value = "ask")]
        code: CodeAccess,
        /// Record the share under duet's data dir: what guests are sent, and
        /// what they do. Guests are told. See `duet recordings`.
        #[arg(long)]
        record: bool,
        /// Also print a reviewer link: a guest joining through it reads and
        /// posts review notes, and never types.
        #[arg(long)]
        reviewer: bool,
        #[command(flatten)]
        cap: CapArgs,
        #[command(flatten)]
        route: Route,
        /// The agent command, such as `claude`, `codex`, or `opencode`.
        #[arg(last = true, required = true)]
        agent: Vec<OsString>,
    },
    /// Share an Agent Client Protocol session: run as the agent of an ACP
    /// client (Zed, ...), start the real agent, and pass everything
    /// through while guests read the conversation.
    Acp {
        /// Guest permission mode: read-only, ask, auto (asks only for
        /// critical input), or bypass.
        #[arg(long, default_value = "read-only")]
        mode: Mode,
        /// How long the link stays valid, in minutes.
        #[arg(long, default_value_t = 30)]
        ttl_minutes: u64,
        #[command(flatten)]
        route: Route,
        /// Also a reviewer link, shown by `/duet`: a guest joining through
        /// it reads and posts review notes, and never types.
        #[arg(long)]
        reviewer: bool,
        /// Whether guests may read the code of the git repository duet acp
        /// starts in, read-only: off, ask (you are asked on each guest's
        /// first read), or on.
        #[arg(long, default_value = "ask")]
        code: CodeAccess,
        /// Record the share under duet's data dir: what guests are sent, and
        /// what they do. Guests are told. See `duet recordings`.
        #[arg(long)]
        record: bool,
        /// The ACP agent command, such as `claude-code-acp` or
        /// `opencode acp`.
        #[arg(last = true, required = true)]
        agent: Vec<OsString>,
    },
    /// Watch a shared session live, or proxy it to an agent over MCP.
    Join {
        /// Serve the session's guest tools as a stdio MCP server, for
        /// `claude mcp add duet -- duet join --mcp <link>`.
        #[arg(long)]
        mcp: bool,
        /// A join link: `duet+tailnet://…`, `duet+sheprd://…` or `http(s)://…/j/…`. From
        /// `DUET_JOIN_LINK` when left out, so it stays off the command line.
        #[arg(
            env = "DUET_JOIN_LINK",
            hide_env_values = true,
            required_unless_present = "link_file"
        )]
        link: Option<String>,
        /// Read the link from this file, then delete it: how `join` hands
        /// the live view it opens beside an agent its link.
        #[arg(long, conflicts_with = "link", hide = true)]
        link_file: Option<PathBuf>,
    },
    /// Serve the stdio MCP an agent uses to share its own session.
    Mcp {
        #[command(flatten)]
        route: Route,
    },
    /// Register `duet mcp` in Claude Code, Codex, Gemini CLI, and opencode.
    Install {
        /// Only these harnesses (default: every one installed).
        #[arg(long = "harness", value_enum)]
        harnesses: Vec<install::Harness>,
        /// Relay the registered servers use (stored as DUET_RELAY).
        #[arg(long)]
        relay: Option<String>,
        /// Print what would change without changing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check the relay, the harnesses duet is installed in, and what
    /// `duet mcp` would share from this terminal.
    Doctor {
        /// Also check the guest route to this Tailscale IPv4 address.
        #[arg(long)]
        tailnet_host: Option<std::net::Ipv4Addr>,
        /// Relay URL, as for `share`.
        #[arg(long, env = "DUET_RELAY")]
        relay: Option<String>,
    },
    /// Answer guest requests for a share started by `duet mcp`.
    Approve {
        #[arg(long)]
        socket: PathBuf,
    },
    /// Continue a task another agent handed off to you.
    #[command(subcommand)]
    Handoff(HandoffCommand),
    /// Run a relay.
    Relay(relay::RelayArgs),
    /// Shared threads: a log that several people and their agents write to.
    Thread(thread::ThreadArgs),
    /// Keep the specialists `duet mcp`'s ask_specialist may consult.
    Specialist {
        #[command(subcommand)]
        command: specialist::Command,
    },
    /// Play a recorded share in the terminal, or with `--serve` in a browser.
    Replay(recording::ReplayArgs),
    /// List recorded shares, or delete some.
    Recordings {
        /// Delete this recording (repeatable).
        #[arg(long)]
        delete: Vec<String>,
        /// Delete every recording.
        #[arg(long, conflicts_with = "delete")]
        delete_all: bool,
    },
}

#[derive(Subcommand)]
enum HandoffCommand {
    /// Put a handoff, saved from `take_handoff`, on a new branch here:
    /// checks it whole, refuses a dirty tree, and applies its patches.
    Apply {
        /// The saved handoff, from its `duet handoff 1` line to `end`.
        file: PathBuf,
        /// Branch to create (default: `handoff/<the host's branch>`).
        #[arg(long)]
        branch: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Pair(args) => std::process::exit(share::run(args.share()?).await?),
        Command::Share {
            mode,
            ttl_minutes,
            code,
            cap,
            record,
            reviewer,
            route,
            agent,
        } => {
            let ttl = Duration::from_secs(ttl_minutes.saturating_mul(60));
            let code = share::run(share::ShareArgs {
                via: route.via(route.transport())?,
                mode,
                ttl,
                offer: host::Offer {
                    reviewers: reviewer,
                    code,
                    ..Default::default()
                },
                pair: None,
                cap: cap.cap()?,
                record,
                agent,
            })
            .await?;
            std::process::exit(code)
        },
        Command::Acp {
            mode,
            ttl_minutes,
            reviewer,
            code: code_access,
            record,
            route,
            agent,
        } => {
            let ttl = Duration::from_secs(ttl_minutes.saturating_mul(60));
            let code = acp::run(acp::AcpArgs {
                via: route.via(route.transport())?,
                mode,
                ttl,
                reviewer,
                code: code_access,
                record,
                agent,
            })
            .await?;
            std::process::exit(code)
        },
        Command::Join {
            mcp,
            link,
            link_file,
        } => {
            let link = match (link, link_file) {
                (_, Some(path)) => join::beside::take(&path)?,
                (Some(link), None) => link,
                (None, None) => anyhow::bail!("no join link"),
            };
            join::run(&link, mcp).await
        },
        Command::Mcp { route } => mcp_server::run(route).await,
        Command::Install {
            harnesses,
            relay,
            dry_run,
        } => install::run(&harnesses, relay.as_deref(), dry_run),
        Command::Doctor {
            relay,
            tailnet_host,
        } => {
            let (relay, default) = config::relay_choice(relay)?;
            doctor::run(
                &relay,
                default && host::starts_on_demand(&relay),
                tailnet_host,
            )
            .await
        },
        Command::Approve { socket } => approve::client(&socket).await,
        Command::Handoff(HandoffCommand::Apply { file, branch }) => {
            handoff::apply::run(&file, branch).await
        },
        Command::Relay(args) => relay::run(args).await,
        Command::Thread(args) => thread::run(args).await,
        Command::Specialist { command } => specialist::run(command),
        Command::Replay(args) => recording::replay(args).await,
        Command::Recordings { delete, delete_all } => recording::manage(&delete, delete_all),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailnet_routes_carry_the_expected_node() -> anyhow::Result<()> {
        let pin = "nExample".parse().map_err(anyhow::Error::msg)?;
        for command in ["share", "pair"] {
            let mut args = vec!["duet", command];
            if command == "pair" {
                args.push("alice");
            }
            args.extend(["--via", "tailnet", "--tailnet-node", "nExample", "--", "sh"]);
            let via = match Cli::try_parse_from(args)?.command {
                Command::Share { route, .. } => route.via(route.transport())?,
                Command::Pair(pair) => pair.share()?.via,
                _ => anyhow::bail!("wrong command"),
            };
            assert!(matches!(via,host::Via::Tailnet(Some(id)) if id == pin));
        }
        assert!(
            Cli::try_parse_from(["duet", "pair", "alice", "--via", "relay", "--", "sh"]).is_err()
        );
        Ok(())
    }

    #[test]
    fn no_host_page_turns_the_page_off() -> anyhow::Result<()> {
        let cli = Cli::try_parse_from([
            "duet",
            "share",
            "--no-host-page",
            "--relay",
            "http://127.0.0.1:1",
            "--",
            "sh",
        ])?;
        let Command::Share { route, .. } = cli.command else {
            anyhow::bail!("not share");
        };
        assert!(matches!(
            route.via(Transport::Relay)?,
            host::Via::Relay {
                host_page: false,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["duet", "mcp", "--no-host-page"])?;
        assert!(matches!(cli.command, Command::Mcp { route } if route.no_host_page));
        Ok(())
    }
}
