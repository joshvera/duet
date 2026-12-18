use std::{net::SocketAddr, path::PathBuf, process::Stdio, time::Duration};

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
    #[error("not a socket")]
    Socket,
    #[error("socket owner must be root or the current user")]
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
    Unix(PathBuf),
    Override(PathBuf),
    #[cfg(any(target_os = "macos", test))]
    Gui(u16, SecretString),
    Cli,
}

fn trusted_socket(is_socket: bool, owner: u32) -> Result<(), Error> {
    if !is_socket {
        return Err(Error::Socket);
    }
    if owner != 0 && owner != rustix::process::getuid().as_raw() {
        return Err(Error::SocketOwner);
    }
    Ok(())
}

impl Transport {
    pub(super) async fn discover() -> Result<Self, Error> {
        use std::os::unix::fs::FileTypeExt;
        if let Some(path) = std::env::var_os("DUET_TAILSCALE_SOCKET") {
            return Ok(Self::Override(path.into()));
        }
        const SOCKETS: &[&str] = &[
            #[cfg(target_os = "macos")]
            "/var/run/tailscaled.socket",
            "/var/run/tailscale/tailscaled.sock",
        ];
        for socket in SOCKETS {
            let path = PathBuf::from(socket);
            if tokio::fs::metadata(&path)
                .await
                .is_ok_and(|m| m.file_type().is_socket())
            {
                return Ok(Self::Unix(path));
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(gui) = crate::tailnet::mac::discover().await? {
            return Ok(gui);
        }
        Ok(Self::Cli)
    }

    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Override(_) => "DUET_TAILSCALE_SOCKET override",
            Self::Unix(_) => "Unix socket",
            #[cfg(any(target_os = "macos", test))]
            Self::Gui(..) => "macOS loopback",
            Self::Cli => "tailscale CLI fallback",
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
            Self::Override(path) => {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let meta = path.symlink_metadata().map_err(|_| Error::Socket)?;
                trusted_socket(meta.file_type().is_socket(), meta.uid())?;
                (builder.unix_socket(path.clone()), HOST.to_owned(), None)
            },
            Self::Unix(path) => (builder.unix_socket(path.clone()), HOST.to_owned(), None),
            #[cfg(any(target_os = "macos", test))]
            Self::Gui(port, secret) => (builder, format!("127.0.0.1:{port}"), Some(secret)),
            Self::Cli => return Err(Error::Request),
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
        if matches!(self, Self::Cli) {
            let program = if cfg!(target_os = "macos") {
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
            } else {
                "/usr/bin/tailscale"
            };
            return match query {
                Query::Status => output(program, &["status", "--json"]).await,
                Query::Whois(addr) => {
                    output(program, &["whois", "--json", &addr.to_string()]).await
                },
                Query::Prefs => output(program, &["debug", "prefs"]).await,
            };
        }
        let request = match self {
            // Reopen the publication so the checked proof is the one we send.
            #[cfg(target_os = "macos")]
            Self::Gui(port, _) => match crate::tailnet::mac::discover().await? {
                Some(ref gui @ Self::Gui(now, _)) if now == *port => gui.request(query)?,
                _ => return Err(crate::tailnet::mac::Refusal::Changed.into()),
            },
            _ => self.request(query)?,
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
        assert!(!request.headers().contains_key("authorization"));
        Ok(())
    }

    #[test]
    fn socket_owner_must_be_root_or_current_user() {
        let uid = rustix::process::getuid().as_raw();
        assert!(trusted_socket(true, 0).is_ok());
        assert!(trusted_socket(true, uid).is_ok());
        assert!(matches!(
            trusted_socket(true, if uid == 1 { 2 } else { 1 }),
            Err(Error::SocketOwner)
        ));
        assert!(matches!(trusted_socket(false, 0), Err(Error::Socket)));
    }

    #[test]
    fn override_reports_its_source_and_refuses_regular_files() -> anyhow::Result<()> {
        let path = std::env::current_exe()?;
        let transport = Transport::Override(path);
        assert!(transport.request(Query::Status).is_err());
        assert!(transport.label().contains("DUET_TAILSCALE_SOCKET"));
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
