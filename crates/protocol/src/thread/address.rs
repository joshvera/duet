//! The address of a thread server, as people dial it and as a member's proof
//! of identity names it, so that no other server can reuse that proof.

use std::{net::IpAddr, str::FromStr};

use serde::{Deserialize, Serialize, de::Error as _};

/// The longest host a name may have.
const MAX_HOST: usize = 253;

/// `host:port`, the host in lowercase and the port always written.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ServerName {
    host: String,
    port: u16,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("not a server address: expected HOST or HOST:PORT")]
pub struct BadServerName;

impl ServerName {
    /// Whether this names the machine it is dialled from, the only place
    /// that plain `http` is allowed to.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        let host = self.host.trim_start_matches('[').trim_end_matches(']');
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// `https://host:port`, or `http://` on loopback.
    #[must_use]
    pub fn http_base(&self) -> String {
        let scheme = if self.is_loopback() { "http" } else { "https" };
        format!("{scheme}://{self}")
    }

    /// The same for a WebSocket.
    #[must_use]
    pub fn ws_base(&self) -> String {
        let scheme = if self.is_loopback() { "ws" } else { "wss" };
        format!("{scheme}://{self}")
    }
}

impl std::fmt::Display for ServerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl FromStr for ServerName {
    type Err = BadServerName;

    fn from_str(text: &str) -> Result<Self, BadServerName> {
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (address, after) = rest.split_once(']').ok_or(BadServerName)?;
            // Written one way only, or two spellings would be two names.
            let address: std::net::Ipv6Addr = address.parse().map_err(|_| BadServerName)?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':').ok_or(BadServerName)?),
            };
            (format!("[{address}]"), port)
        } else {
            let (host, port) = match text.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (text, None),
            };
            let plain = !host.is_empty()
                && host.len() <= MAX_HOST
                && !host.starts_with(['-', '.'])
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
            if !plain {
                return Err(BadServerName);
            }
            (host.to_ascii_lowercase(), port)
        };
        let port = match port {
            // `u16::from_str` takes a sign, which would be a second spelling.
            Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => {
                Some(port.parse().map_err(|_| BadServerName)?)
            },
            Some(_) => return Err(BadServerName),
            None => None,
        };
        let mut name = Self { host, port: 443 };
        name.port = port.unwrap_or(if name.is_loopback() { 80 } else { 443 });
        if name.port == 0 {
            return Err(BadServerName);
        }
        Ok(name)
    }
}

impl Serialize for ServerName {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ServerName {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        String::deserialize(from)?.parse().map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_has_one_name_however_it_is_written() -> Result<(), BadServerName> {
        for (text, name, base) in [
            (
                "Threads.Example",
                "threads.example:443",
                "https://threads.example:443",
            ),
            (
                "threads.example:8443",
                "threads.example:8443",
                "https://threads.example:8443",
            ),
            ("127.0.0.1:7979", "127.0.0.1:7979", "http://127.0.0.1:7979"),
            ("localhost", "localhost:80", "http://localhost:80"),
            ("[0:0:0:0:0:0:0:1]:7979", "[::1]:7979", "http://[::1]:7979"),
            (
                "[2001:db8::1]",
                "[2001:db8::1]:443",
                "https://[2001:db8::1]:443",
            ),
        ] {
            let parsed: ServerName = text.parse()?;
            assert_eq!(parsed.to_string(), name, "{text}");
            assert_eq!(parsed.http_base(), base, "{text}");
        }
        Ok(())
    }

    #[test]
    fn nothing_but_a_host_and_port_is_a_server_name() {
        for text in [
            "",
            ":443",
            "a b",
            "a/b",
            "user@host",
            "host:",
            "host:+80",
            "host:0",
            "host:65536",
            "host:1:2",
            "::1",
            "[::1",
            "[::1]80",
            "[host]:80",
            "h\u{f6}st",
            "https://host",
            "host?x",
            "host#x",
        ] {
            assert_eq!(text.parse::<ServerName>(), Err(BadServerName), "{text}");
        }
    }
}
