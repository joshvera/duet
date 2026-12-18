//! The join link of an end-to-end encrypted share:
//!
//! ```text
//! duet+sheprd://join/<route>/<fingerprint>?relay=<endpoint>&relay=…#<secret>
//! ```
//!
//! - `route`: where the host listens on every relay (43 base64url
//!   characters, the SHA-256 of the share's P-256 relay key).
//! - `fingerprint`: the host's tunnel identity, which the guest checks the
//!   identity the host sends against before the handshake.
//! - `relay`: the relays the host listens on, tried in order.
//! - `secret`: 32 random bytes, base64url. Whoever holds it can join: the
//!   relay's dial key and the guest's tunnel key both derive from it.

use p256::elliptic_curve::subtle::ConstantTimeEq;
use secrecy::{ExposeSecret, SecretString};
use std::{fmt, net::SocketAddrV4};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sheprd_relay::{Endpoint, RouteId};

const DIRECT: &str = "duet+tailnet://join/";
const PREFIX: &str = "duet+sheprd://join/";
/// The most relays one link names.
pub(crate) const MAX_RELAYS: usize = 8;

/// One invite's secret. Its `Debug` never shows it.
#[derive(Clone)]
pub(crate) struct Secret(SecretString);

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.0
            .expose_secret()
            .as_bytes()
            .ct_eq(other.0.expose_secret().as_bytes())
            .into()
    }
}
impl Eq for Secret {}

impl From<[u8; 32]> for Secret {
    fn from(bytes: [u8; 32]) -> Self {
        Self(SecretString::from(URL_SAFE_NO_PAD.encode(bytes)))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

impl Secret {
    pub(super) fn bytes(&self) -> Result<[u8; 32], LinkError> {
        bytes32(self.0.expose_secret()).ok_or(LinkError::Secret)
    }

    pub(crate) fn random() -> anyhow::Result<Self> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes)
            .map_err(|error| anyhow::anyhow!("no randomness for the share secret: {error}"))?;
        Ok(Self::from(bytes))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Destination {
    Relays(Vec<Endpoint>),
    Tailnet(SocketAddrV4),
}

/// What a guest needs to reach an end-to-end encrypted share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invite {
    pub(crate) destination: Destination,
    pub(crate) route: RouteId,
    pub(crate) fingerprint: [u8; 32],
    pub(crate) secret: Secret,
}

/// Why a link is not a `duet+sheprd://` link.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LinkError {
    #[error("not a duet+sheprd:// link")]
    Scheme,
    #[error("the link is missing a part or has one too many")]
    Shape,
    #[error("the link's route is malformed")]
    Route,
    #[error("the link's host fingerprint is malformed")]
    Fingerprint,
    #[error("the link's secret is malformed")]
    Secret,
    #[error("the link names no relay, or more than {MAX_RELAYS}")]
    Relays,
    #[error("the link names a relay that is not one: {0}")]
    Relay(String),
}

fn bytes32(text: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

impl Invite {
    pub(crate) fn parse(text: &str) -> Result<Self, LinkError> {
        let text = text.trim();
        let direct = text.strip_prefix(DIRECT);
        let rest = direct
            .or_else(|| text.strip_prefix(PREFIX))
            .ok_or(LinkError::Scheme)?;
        let (rest, secret) = rest.split_once('#').ok_or(LinkError::Shape)?;
        let (path, query) = rest.split_once('?').ok_or(LinkError::Shape)?;
        let (route, fingerprint) = path.split_once('/').ok_or(LinkError::Shape)?;
        let route = RouteId::parse(route).ok_or(LinkError::Route)?;
        let fingerprint = bytes32(fingerprint).ok_or(LinkError::Fingerprint)?;
        let secret = Secret::from(bytes32(secret).ok_or(LinkError::Secret)?);
        if direct.is_some() {
            let address: SocketAddrV4 = query
                .strip_prefix("tcp=")
                .ok_or(LinkError::Shape)?
                .parse()
                .map_err(|_| LinkError::Shape)?;
            if address.port() == 0 {
                return Err(LinkError::Shape);
            }
            return Ok(Self {
                destination: Destination::Tailnet(address),
                route,
                fingerprint,
                secret,
            });
        }
        let relays = query
            .split('&')
            .map(|pair| {
                let value = pair.strip_prefix("relay=").ok_or(LinkError::Shape)?;
                let value = unescape(value).ok_or_else(|| LinkError::Relay(value.to_owned()))?;
                Endpoint::parse(&value).map_err(|_| LinkError::Relay(value))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if relays.is_empty() || relays.len() > MAX_RELAYS {
            return Err(LinkError::Relays);
        }
        Ok(Self {
            destination: Destination::Relays(relays),
            route,
            fingerprint,
            secret,
        })
    }
}

impl fmt::Display for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (prefix, query) = match &self.destination {
            Destination::Tailnet(addr) => (DIRECT, format!("tcp={addr}")),
            Destination::Relays(relays) => (
                PREFIX,
                relays
                    .iter()
                    .map(|relay| format!("relay={}", escape(&relay.to_string())))
                    .collect::<Vec<_>>()
                    .join("&"),
            ),
        };
        write!(
            f,
            "{prefix}{}/{}?{query}#{}",
            self.route,
            URL_SAFE_NO_PAD.encode(self.fingerprint),
            self.secret.0.expose_secret(),
        )
    }
}

/// Percent-encodes what would end a query value early.
fn escape(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '%' | '&' | '#' | '?' | '=' | ' ' => format!("%{:02X}", u32::from(c)),
            c => c.to_string(),
        })
        .collect()
}

fn unescape(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite() -> Result<Invite, sheprd_relay::endpoint::Error> {
        Ok(Invite {
            destination: Destination::Relays(vec![
                Endpoint::parse("https://sfo3.relay.sheprd.org")?,
                Endpoint::parse("http://127.0.0.1:8443/pre fix")?,
            ]),
            route: RouteId::from_bytes([7; 32]),
            fingerprint: [8; 32],
            secret: Secret::from([9; 32]),
        })
    }

    #[test]
    fn links_round_trip() -> anyhow::Result<()> {
        let invite = invite()?;
        let text = invite.to_string();
        assert!(text.starts_with("duet+sheprd://join/"), "{text}");
        assert!(!text.contains(' '), "{text}");
        assert_eq!(Invite::parse(&text)?, invite);
        Ok(())
    }

    #[test]
    fn direct_links_accept_only_a_single_ipv4_socket() -> anyhow::Result<()> {
        let mut invite = invite()?;
        invite.destination = Destination::Tailnet("100.64.1.2:9876".parse()?);
        let link = invite.to_string();
        assert_eq!(Invite::parse(&link)?, invite);
        for bad in [
            "example.com:80",
            "[::1]:123",
            "100.64.1.2:0",
            "100.64.1.2:43&relay=x",
        ] {
            assert!(Invite::parse(&link.replace("100.64.1.2:9876", bad)).is_err());
        }
        Ok(())
    }

    #[test]
    fn debug_hides_the_secret() -> anyhow::Result<()> {
        let shown = format!("{:?}", invite()?);
        assert!(shown.contains("REDACTED"), "{shown}");
        assert!(!shown.contains("[9, 9"), "{shown}");
        Ok(())
    }

    #[test]
    fn bad_links_are_refused() -> anyhow::Result<()> {
        let good = invite()?.to_string();
        assert_eq!(
            Invite::parse("http://r/j/a/b"),
            Err(LinkError::Scheme),
            "http links are not sheprd links"
        );
        let (head, _) = good.split_once('#').ok_or(LinkError::Shape)?;
        assert_eq!(Invite::parse(head), Err(LinkError::Shape));
        assert_eq!(
            Invite::parse(&format!("{head}#short")),
            Err(LinkError::Secret)
        );
        let no_relay = good.replace("relay=", "other=");
        assert_eq!(Invite::parse(&no_relay), Err(LinkError::Shape));
        let plain = good.replace("https://sfo3.relay.sheprd.org", "http://relay.example");
        assert!(matches!(Invite::parse(&plain), Err(LinkError::Relay(_))));
        Ok(())
    }
}
