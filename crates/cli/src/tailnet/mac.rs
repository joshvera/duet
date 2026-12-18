//! https://github.com/tailscale/tailscale/blob/v1.106.6/safesocket/safesocket_darwin.go
//! readMacsysProof and readMacosSameUserProof. Prefer the read-only proof.
use crate::tailnet::client::Transport;
use secrecy::SecretString;

fn proof(port: &str, token: &str) -> Option<Transport> {
    let number = port.parse::<u16>().ok()?;
    let token = token.trim_end_matches('\n');
    if number == 0
        || number.to_string() != port
        || token.len() != 20
        || !token.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(Transport::Gui(number, SecretString::from(token)))
}

fn app_store(output: &str) -> Option<Transport> {
    let mut proofs = output.lines().filter_map(|line| {
        let (_, name) = line
            .strip_prefix('n')?
            .split_once(".tailscale.ipn.macos/sameuserproof-")?;
        let (port, token) = name.split_once('-')?;
        proof(port, token)
    });
    let only = proofs.next()?;
    proofs.next().is_none().then_some(only)
}

#[cfg(target_os = "macos")]
pub(super) async fn discover() -> Option<Transport> {
    use tokio::{fs, io::AsyncReadExt};
    let root = std::path::Path::new("/Library/Tailscale");
    if let Ok(target) = fs::read_link(root.join("ipnport")).await
        && let Some(port) = target.to_str().and_then(|s| s.parse::<u16>().ok())
    {
        for prefix in ["sameuserproof-ro-", "sameuserproof-"] {
            let mut token = String::new();
            if let Ok(file) = fs::File::open(root.join(format!("{prefix}{port}"))).await
                && file.take(22).read_to_string(&mut token).await.is_ok()
                && let Some(gui) = proof(&port.to_string(), &token)
            {
                return Some(gui);
            }
        }
    }
    let uid = format!("-u{}", rustix::process::getuid().as_raw());
    let bytes = crate::tailnet::client::output(
        "/usr/sbin/lsof",
        &["-n", "-a", &uid, "-c", "IPNExtension", "-F"],
    )
    .await
    .ok()?;
    app_store(std::str::from_utf8(&bytes).ok()?)
}

#[test]
fn parses_both_proof_formats_and_refuses_ambiguity() {
    let line = "n/path/group.io.tailscale.ipn.macos/sameuserproof-4321-0123456789abcdef0123";
    assert!(matches!(app_store(line), Some(Transport::Gui(4321, _))));
    assert!(app_store(&format!("{line}\n{line}")).is_none());
    assert!(matches!(
        proof("1234", "0123456789abcdef0123\n"),
        Some(Transport::Gui(1234, _))
    ));
    assert!(proof("0", "0123456789abcdef0123").is_none());
    assert!(proof("1234", "bad").is_none());
}
