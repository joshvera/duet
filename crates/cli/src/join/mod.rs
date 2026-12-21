//! `duet join`: the guest side, for any join link.
//!
//! - `duet join --mcp <link>` is a stdio MCP server that proxies the
//!   session's guest tools, so a harness that only runs local servers, or
//!   an end-to-end encrypted share that no relay can serve, still works:
//!   `claude mcp add duet -- duet join --mcp <link>`.
//! - `duet join <link>` shows the session live in this terminal, read-only.
//!
//! Links can be `duet+tailnet://…` (direct TCP), `duet+sheprd://…` (end to end, through Sheprd's relays)
//! or a duet relay's `http(s)://…/j/<session>/<token>`.

pub(crate) mod beside;
pub(crate) mod channel;
mod http;
mod proxy;
mod viewer;

use anyhow::bail;
use duet_protocol::is_invisible;
use url::Url;

use crate::e2e::Invite;

/// Where a join link leads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A duet relay's MCP endpoint for the session.
    Http { mcp_url: String },
    /// An end-to-end encrypted share.
    Sheprd(Invite),
}

impl Target {
    pub(crate) fn parse(link: &str) -> anyhow::Result<Self> {
        let link = link.trim();
        if let Ok(invite) = Invite::parse(link) {
            return Ok(Self::Sheprd(invite));
        }
        let Ok(mut url) = Url::parse(link) else {
            bail!(
                "not a duet join link: expected duet+tailnet://…, duet+sheprd://… or http(s)://…/j/…"
            );
        };
        if !matches!(url.scheme(), "http" | "https") {
            bail!("not a duet join link: unknown scheme `{}`", url.scheme());
        }
        let mut segments: Vec<String> = url
            .path_segments()
            .map(|parts| {
                parts
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if segments.last().map(String::as_str) == Some("mcp") {
            segments.pop();
        }
        let shaped = segments.len() >= 3 && segments[segments.len() - 3] == "j";
        if !shaped {
            bail!("not a duet join link: expected a path ending in /j/<session>/<token>");
        }
        segments.push("mcp".into());
        url.set_path(&segments.join("/"));
        url.set_query(None);
        url.set_fragment(None);
        Ok(Self::Http {
            mcp_url: url.to_string(),
        })
    }
}

/// The host's output is untrusted: keep line breaks, and show every other
/// control or invisible character as `?`, so it cannot drive this
/// terminal.
pub(crate) fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '\r')
        .map(|c| match c {
            '\n' => '\n',
            c if c.is_control() || is_invisible(c) => '?',
            c => c,
        })
        .collect()
}

pub(crate) async fn run(link: &str, mcp: bool) -> anyhow::Result<()> {
    let target = Target::parse(link)?;
    if mcp {
        proxy::run(target).await
    } else {
        viewer::run(target).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_output_cannot_drive_the_viewer() {
        let shown = sanitize("ok\x1b[2J\r\nnext\u{9b}31m\u{202e}x\u{7}");
        assert_eq!(shown, "ok?[2J\nnext?31m?x?");
        assert_eq!(sanitize("│ box ✓"), "│ box ✓");
    }

    #[test]
    fn http_links_lead_to_their_mcp_endpoint() -> anyhow::Result<()> {
        let want = Target::Http {
            mcp_url: "https://duet.example/j/abc/def/mcp".into(),
        };
        assert_eq!(Target::parse("https://duet.example/j/abc/def")?, want);
        assert_eq!(
            Target::parse(" https://duet.example/j/abc/def/mcp\n")?,
            want
        );
        assert_eq!(
            Target::parse("http://127.0.0.1:7878/prefix/j/a/b?x=1")?,
            Target::Http {
                mcp_url: "http://127.0.0.1:7878/prefix/j/a/b/mcp".into()
            }
        );
        assert!(Target::parse("https://duet.example/x/a/b").is_err());
        assert!(Target::parse("ftp://duet.example/j/a/b").is_err());
        assert!(Target::parse("hello").is_err());
        Ok(())
    }
}
