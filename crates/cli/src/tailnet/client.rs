#[cfg(any(target_os = "linux", test))]
use std::path::PathBuf;
use std::{net::SocketAddr, process::Stdio, time::Duration};

use reqwest::{Client, StatusCode, redirect};
use secrecy::{ExposeSecret, SecretString};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::tailnet::identity::{Invalid, Node, Status};

const LIMIT: usize = 2 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(3);
const HOST: &str = "local-tailscaled.sock";

#[derive(thiserror::Error, Debug)]
pub(super) enum Error {
    #[error("command unavailable or failed")]
    Command,
    #[error("probe timed out")]
    Timeout,
    #[error("response too large")]
    Size,
    #[cfg(not(target_os = "linux"))]
    #[error("DUET_TAILSCALE_SOCKET is supported only on Linux")]
    UnsupportedSocket,
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[error("unsupported platform")]
    Platform,
    #[cfg(any(target_os = "linux", test))]
    #[error("missing or inaccessible tailscaled socket")]
    Missing,
    #[cfg(any(target_os = "linux", test))]
    #[error("not a socket")]
    Socket,
    #[cfg(any(target_os = "linux", test))]
    #[error("socket owner must be root")]
    SocketOwner,
    #[cfg(target_os = "macos")]
    #[error(transparent)]
    Gui(#[from] crate::tailnet::mac::Refusal),
    #[error("LocalAPI request failed")]
    Request,
    #[error("LocalAPI returned {0}")]
    Http(StatusCode),
    #[error(transparent)]
    Invalid(#[from] Invalid),
}

pub(super) async fn output(program: &str, args: &[&str]) -> Result<Vec<u8>, Error> {
    if !std::path::Path::new(program).is_absolute() {
        return Err(Error::Command);
    }
    timeout(DEADLINE, async {
        let mut child = Command::new(program)
            .env_clear()
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Error::Command)?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or(Error::Command)?
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| Error::Command)?;
        if bytes.len() > LIMIT {
            return Err(Error::Size);
        }
        if !child.wait().await.map_err(|_| Error::Command)?.success() {
            return Err(Error::Command);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| Error::Timeout)?
}

enum Query {
    Status,
    Whois(SocketAddr),
    Prefs,
}

pub(super) enum Transport {
    #[cfg(any(target_os = "linux", test))]
    Unix(PathBuf),
    #[cfg(any(target_os = "macos", test))]
    Gui(u16, SecretString),
}

#[cfg(any(target_os = "linux", test))]
fn trusted_socket(is_socket: bool, owner: u32) -> Result<(), Error> {
    if !is_socket {
        return Err(Error::Socket);
    }
    if owner != 0 {
        return Err(Error::SocketOwner);
    }
    Ok(())
}

impl Transport {
    pub(super) async fn discover() -> Result<Self, Error> {
        let path = std::env::var_os("DUET_TAILSCALE_SOCKET");
        #[cfg(target_os = "linux")]
        return Ok(Self::Unix(
            path.map(PathBuf::from)
                .unwrap_or_else(|| "/var/run/tailscale/tailscaled.sock".into()),
        ));
        #[cfg(not(target_os = "linux"))]
        if path.is_some() {
            return Err(Error::UnsupportedSocket);
        }
        #[cfg(target_os = "macos")]
        return crate::tailnet::mac::discover().await;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Err(Error::Platform)
    }

    pub(super) fn label(&self) -> &'static str {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Unix(_) if std::env::var_os("DUET_TAILSCALE_SOCKET").is_some() => {
                "DUET_TAILSCALE_SOCKET override"
            },
            #[cfg(any(target_os = "linux", test))]
            Self::Unix(_) => "Linux Unix socket",
            #[cfg(any(target_os = "macos", test))]
            Self::Gui(..) => "macOS macsys loopback",
        }
    }

    pub(super) async fn status(&self) -> Result<Status, Error> {
        Ok(Status::parse(&self.get(Query::Status).await?)?)
    }

    pub(super) async fn whois(&self, status: &Status, addr: SocketAddr) -> Result<Node, Error> {
        Ok(status.whois(addr, &self.get(Query::Whois(addr)).await?)?)
    }

    pub(super) async fn prefs(&self) -> Result<Vec<u8>, Error> {
        self.get(Query::Prefs).await
    }

    // v1.106.6/client/local/local.go uses a fixed Host even over TCP.
    fn request(&self, query: Query) -> Result<reqwest::RequestBuilder, Error> {
        let (method, address) = match query {
            Query::Status => ("status", None),
            Query::Whois(addr) => ("whois", Some(addr.to_string())),
            Query::Prefs => ("prefs", None),
        };
        let builder = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(DEADLINE);
        let (builder, host, token): (_, _, Option<&SecretString>) = match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Unix(path) => (builder.unix_socket(path.clone()), HOST.to_owned(), None),
            #[cfg(any(target_os = "macos", test))]
            Self::Gui(port, secret) => (builder, format!("127.0.0.1:{port}"), Some(secret)),
        };
        let client = builder.build().map_err(|_| Error::Request)?;
        let mut request = client
            .get(format!("http://{host}/localapi/v0/{method}"))
            .header("Host", HOST);
        if let Some(ip) = address {
            request = request.query(&[("addr", ip)])
        }
        if let Some(secret) = token {
            request = request.basic_auth("", Some(secret.expose_secret()))
        }
        Ok(request)
    }

    async fn get(&self, query: Query) -> Result<Vec<u8>, Error> {
        let request = match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Unix(path) => {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let meta = tokio::fs::symlink_metadata(path)
                    .await
                    .map_err(|_| Error::Missing)?;
                trusted_socket(meta.file_type().is_socket(), meta.uid())?;
                self.request(query)?
            },
            #[cfg(target_os = "macos")]
            Self::Gui(port, _) => match crate::tailnet::mac::discover().await? {
                ref gui @ Self::Gui(now, _) if now == *port => gui.request(query)?,
                _ => return Err(crate::tailnet::mac::Refusal::Changed.into()),
            },
            #[cfg(all(test, not(target_os = "macos")))]
            Self::Gui(..) => return Err(Error::Request),
        };
        let mut response = request.send().await.map_err(|_| Error::Request)?;
        if response.status() != StatusCode::OK {
            return Err(Error::Http(response.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Request)? {
            if chunk.len() > LIMIT - bytes.len() {
                return Err(Error::Size);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gui_auth_is_confined_to_loopback_and_unix_has_no_token() -> anyhow::Result<()> {
        let gui = Transport::Gui(1234, SecretString::from("test-proof"));
        let request = gui
            .request(Query::Whois("100.64.1.2:22".parse()?))?
            .build()?;
        assert_eq!(
            request.url().as_str(),
            "http://127.0.0.1:1234/localapi/v0/whois?addr=100.64.1.2%3A22"
        );
        assert_eq!(request.headers()["host"], HOST);
        assert_eq!(request.headers()["authorization"], "Basic OnRlc3QtcHJvb2Y=");
        assert!(request.headers()["authorization"].is_sensitive());
        let unix = Transport::Unix("/test.sock".into());
        let request = unix.request(Query::Status)?.build()?;
        assert_eq!(
            request.url().as_str(),
            "http://local-tailscaled.sock/localapi/v0/status"
        );
        assert_eq!(request.headers()["host"], HOST);
        assert!(!request.headers().contains_key("authorization"));
        Ok(())
    }

    #[tokio::test]
    async fn only_root_owned_sockets_are_eligible() -> anyhow::Result<()> {
        trusted_socket(true, 0)?;
        assert!(matches!(trusted_socket(true, 501), Err(Error::SocketOwner)));
        assert!(matches!(trusted_socket(false, 0), Err(Error::Socket)));
        let file = Transport::Unix(std::env::current_exe()?);
        assert!(matches!(file.status().await, Err(Error::Socket)));
        let missing = Transport::Unix("/dev/null/missing".into());
        assert!(matches!(missing.status().await, Err(Error::Missing)));
        Ok(())
    }

    #[tokio::test]
    async fn refuses_path_lookup_even_for_an_installed_command() {
        assert!(matches!(
            output("echo", &["shim"]).await,
            Err(Error::Command)
        ));
    }

    #[tokio::test]
    async fn rejects_excessive_output_and_nonzero_exit() {
        assert!(matches!(
            output("/usr/bin/yes", &[]).await,
            Err(Error::Size)
        ));
        assert!(matches!(
            output("/usr/bin/false", &[]).await,
            Err(Error::Command)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn bounds_a_silent_child() {
        assert!(matches!(
            output("/bin/sleep", &["60"]).await,
            Err(Error::Timeout)
        ));
    }
}
