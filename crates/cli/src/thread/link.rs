//! An invite link: `duet+thread://<server>/<T>?owner=<root>#<S>`.
//!
//! Whoever has it can join, so it is held as a secret, never logged, and
//! never on a command line.

use anyhow::Context;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use duet_protocol::thread::{Hash, ThreadId, address::ServerName};
use secrecy::SecretString;

use super::secret::Secret;

pub(crate) const SCHEME: &str = "duet+thread://";

#[derive(Debug)]
pub(crate) struct Link {
    pub(crate) server: ServerName,
    pub(crate) thread: ThreadId,
    /// The entry hash of `created`, from which every right follows.
    pub(crate) root: Hash,
    pub(crate) secret: Secret,
}

impl Link {
    pub(crate) fn text(&self) -> SecretString {
        // The port is left out where dialling adds the same one back.
        let name = self.server.to_string();
        let server = match name.strip_suffix(":443") {
            Some(host) if !self.server.is_loopback() => host,
            _ => &name,
        };
        format!(
            "{SCHEME}{server}/{}?owner={}#{}",
            self.thread,
            URL_SAFE_NO_PAD.encode(self.root.0),
            URL_SAFE_NO_PAD.encode(self.secret.expose()),
        )
        .into()
    }

    /// Read a link. Errors never quote it.
    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        Self::parts(text.trim())
            .context("that is not a duet thread invite (they start with duet+thread://)")
    }

    fn parts(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(SCHEME)?;
        let (rest, secret) = rest.split_once('#')?;
        let (address, root) = rest.split_once("?owner=")?;
        let (server, thread) = address.split_once('/')?;
        let bytes =
            |text: &str| -> Option<[u8; 32]> { URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok() };
        Some(Self {
            server: server.parse().ok()?,
            thread: thread.parse().ok()?,
            root: Hash(bytes(root)?),
            secret: Secret::new(&bytes(secret)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;

    fn link(server: &str) -> anyhow::Result<Link> {
        Ok(Link {
            server: server.parse()?,
            thread: ThreadId([0xab; 16]),
            root: Hash([0xfb; 32]),
            secret: Secret::new(&[0xff; 32]),
        })
    }

    #[test]
    fn a_link_reads_back_as_it_was_written() -> anyhow::Result<()> {
        for server in [
            "threads.example",
            "threads.example:8443",
            "127.0.0.1:7979",
            "[::1]:443",
        ] {
            let made = link(server)?;
            let text = made.text();
            let read = Link::parse(&format!(" {}\n", text.expose_secret()))?;
            assert_eq!(read.server, made.server);
            assert_eq!((read.thread, read.root), (made.thread, made.root));
            assert_eq!(read.secret.expose(), made.secret.expose());
        }
        let text = link("threads.example")?.text();
        assert!(
            text.expose_secret().starts_with(
                "duet+thread://threads.example/abababababababababababababababab?owner=-_v7"
            ),
            "base64url without padding"
        );
        Ok(())
    }

    #[test]
    fn a_link_that_does_not_parse_is_never_quoted() -> anyhow::Result<()> {
        let good = link("threads.example")?.text();
        let good = good.expose_secret();
        for bad in [
            good.replace("duet+thread", "https"),
            good.replace("?owner=", "?root="),
            good.replace('#', "&"),
            good.replace("threads.example", "user@threads.example"),
            format!("{good}="),
            good[..good.len() - 1].to_owned(),
        ] {
            let Err(error) = Link::parse(&bad) else {
                anyhow::bail!("parsed: {bad}");
            };
            assert!(!format!("{error:?}").contains("_____"), "{error:?}");
        }
        assert!(!format!("{:?}", link("threads.example")?).contains("255"));
        Ok(())
    }
}
