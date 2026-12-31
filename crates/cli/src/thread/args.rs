//! The command line of `duet thread`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use duet_protocol::thread::{MemberId, ThreadId, address::ServerName};
use duet_relay::thread::TokenName;

#[derive(Args, Debug)]
pub(crate) struct ThreadArgs {
    #[command(subcommand)]
    pub(super) command: ThreadCommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum ThreadCommand {
    /// Run a thread server. It stores ciphertext, and can read none of it.
    Serve(ServeArgs),
    /// Make a token that lets someone create threads on this server, or
    /// replace the one they have.
    Token {
        /// Whom it is for.
        name: TokenName,
        /// The server's data directory.
        #[arg(long)]
        data: PathBuf,
    },
    /// Start a new, empty thread.
    Create {
        /// The thread server, such as `https://threads.example`.
        #[arg(long, env = "DUET_THREAD_SERVER", value_parser = server)]
        server: ServerName,
        /// A private file with the server's creation token, instead of
        /// DUET_THREAD_SERVER_TOKEN.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// What to call it (default: this directory's name).
        #[arg(long)]
        name: Option<String>,
        /// Its whole life in days, busy or not.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=30))]
        ttl_days: u64,
    },
    /// Invite one person (owner). Writes the link to a private file.
    Invite {
        thread: ThreadId,
        /// What everyone sees them called.
        name: String,
    },
    /// Join a thread. Asks for the link, without showing it.
    Join,
    /// Add notes, as JSON Lines on stdin:
    /// `{"v":1,"n":7,"entry":{"kind":"note","text":"..."}}`.
    Append {
        thread: ThreadId,
        /// A name of the script's own, kept from run to run. `n` counts up
        /// from 1 for each.
        #[arg(long, value_parser = producer)]
        producer: String,
    },
    /// Print entries.
    Read {
        thread: ThreadId,
        /// Only entries after this one.
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Stop before more than this many bytes.
        #[arg(long)]
        max_bytes: Option<usize>,
    },
    /// Follow a thread as it grows.
    Watch {
        thread: ThreadId,
        /// One JSON object for each entry.
        #[arg(long)]
        json: bool,
    },
    /// Show this machine's threads, or one of them.
    Status {
        thread: Option<ThreadId>,
        /// Print the log hash at this entry, to compare with a teammate's:
        /// all of it, over another channel, above all after a removal.
        #[arg(long, requires = "thread")]
        at: Option<u64>,
    },
    /// End the current turn without prompting.
    Stop { thread: ThreadId },
    /// Stop sharing and following on this machine. The copy stays.
    Leave {
        thread: ThreadId,
        /// Come back after leaving.
        #[arg(long)]
        undo: bool,
    },
    /// Drop a member, or cancel an invite, and change the key (owner).
    Remove {
        thread: ThreadId,
        #[arg(required_unless_present = "give_up")]
        member: Option<MemberId>,
        /// Give up a removal or key change that is not in the log yet.
        #[arg(long, conflicts_with = "member")]
        give_up: bool,
    },
    /// Erase an entry everywhere: your own, or any as the owner.
    Redact { thread: ThreadId, seq: u64 },
    /// Drop a stopped local entry and its already sealed followers.
    Drop { thread: ThreadId, item: i64 },
    /// End the thread for good: no more entries or members (owner).
    Close { thread: ThreadId },
    /// Delete this machine's copy with its keys, or the server's copy.
    Delete {
        thread: ThreadId,
        /// The server's copy instead (owner).
        #[arg(long)]
        server: bool,
    },
}

#[derive(Args, Debug)]
pub(super) struct ServeArgs {
    #[arg(long, default_value = "127.0.0.1:7979")]
    pub(super) listen: String,
    /// The address people dial, as HOST or HOST:PORT (repeatable). Requests
    /// for any other name are refused.
    #[arg(long = "name", required = true)]
    pub(super) names: Vec<ServerName>,
    /// Where the threads are kept.
    #[arg(long)]
    pub(super) data: PathBuf,
    /// Header a trusted reverse proxy sets to the client address. Only set
    /// it when clients cannot reach the server except through that proxy.
    #[arg(long)]
    pub(super) client_ip_header: Option<String>,
}

/// A server as a URL or by its name alone.
pub(super) fn server(text: &str) -> Result<ServerName, String> {
    let (scheme, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, text),
    };
    let name: ServerName = rest
        .strip_suffix('/')
        .unwrap_or(rest)
        .parse()
        .map_err(|error| format!("{error}"))?;
    let right = if name.is_loopback() { "http" } else { "https" };
    match scheme {
        Some(scheme) if scheme != right => Err(format!(
            "a thread server is reached over {right} here, not {scheme}"
        )),
        _ => Ok(name),
    }
}

fn producer(text: &str) -> Result<String, String> {
    let plain = (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b));
    if plain {
        Ok(text.into())
    } else {
        Err("1 to 64 letters, digits and any of -_.:/".into())
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a test that cannot go on has failed")]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_https_except_on_this_machine() {
        let name = |text| server(text).map(|name| name.to_string());
        assert_eq!(
            name("https://threads.example/").unwrap(),
            "threads.example:443"
        );
        assert_eq!(
            name("threads.example:8443").unwrap(),
            "threads.example:8443"
        );
        assert_eq!(name("http://127.0.0.1:7979").unwrap(), "127.0.0.1:7979");
        for bad in [
            "http://threads.example",
            "https://127.0.0.1:7979",
            "ftp://threads.example",
            "https://me@threads.example",
            "https://threads.example/x",
        ] {
            assert!(server(bad).is_err(), "{bad}");
        }
    }
}
