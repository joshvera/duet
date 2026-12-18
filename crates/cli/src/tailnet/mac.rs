//! https://github.com/tailscale/tailscale/blob/v1.106.6/safesocket/safesocket_darwin.go
//! readMacsysProof and readMacosSameUserProof. Prefer the read-only proof.
use crate::tailnet::client::Transport;
use secrecy::SecretString;

fn proof(port: &str, token: &str) -> Option<Transport> {
    let number = port.parse::<u16>().ok()?;
    let token = token.strip_suffix('\n').unwrap_or(token);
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

// Require a single IPv4 listener on exactly the address we will dial.
// lsof may include a file descriptor field even without -Ff.
fn trusted_listener(output: &str, port: u16, uid: u32) -> bool {
    let mut fields = output.lines();
    let Some(pid) = fields.next().and_then(|s| s.strip_prefix('p')) else {
        return false;
    };
    if !pid.parse::<u32>().is_ok_and(|id| id > 0) {
        return false;
    }
    let mut command = None;
    let mut owner = None;
    let mut address = None;
    for field in fields {
        match field.as_bytes().first() {
            Some(b'c') if command.is_none() => command = Some(&field[1..]),
            Some(b'u') if owner.is_none() => {
                let Ok(id) = field[1..].parse::<u32>() else {
                    return false;
                };
                owner = Some(id);
            },
            Some(b'n') if address.is_none() => address = Some(&field[1..]),
            Some(b'f') => {},
            _ => return false,
        }
    }
    address == Some(format!("127.0.0.1:{port}").as_str())
        && (owner == Some(0)
            || (owner == Some(uid) && matches!(command, Some("Tailscale" | "IPNExtension"))))
}

#[cfg(target_os = "macos")]
pub(super) async fn listener(port: u16) -> bool {
    let Ok(bytes) = crate::tailnet::client::output(
        "/usr/sbin/lsof",
        &[
            "-nP",
            "+c",
            "0",
            &format!("-i4TCP:{port}"),
            "-sTCP:LISTEN",
            "-Fpcun",
        ],
    )
    .await
    else {
        return false;
    };
    std::str::from_utf8(&bytes)
        .is_ok_and(|s| trusted_listener(s, port, rustix::process::getuid().as_raw()))
}

#[cfg(target_os = "macos")]
pub(super) async fn discover() -> Result<Option<Transport>, crate::tailnet::client::Error> {
    use crate::tailnet::client::{Error, output};
    let root = std::path::Path::new("/Library/Tailscale");
    match tokio::fs::symlink_metadata(root.join("ipnport")).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        _ => {
            // macOS admin group is gid 80.
            return discover_at(root, 0, 80, listener)
                .await
                .map(Some)
                .ok_or(Error::Gui);
        },
    }
    let uid = format!("-u{}", rustix::process::getuid().as_raw());
    let Ok(bytes) = output(
        "/usr/sbin/lsof",
        &["-n", "-a", &uid, "-c", "IPNExtension", "-F"],
    )
    .await
    else {
        return Ok(None);
    };
    let gui = app_store(std::str::from_utf8(&bytes).map_err(|_| Error::Gui)?);
    if let Some(Transport::Gui(port, _)) = &gui
        && !listener(*port).await
    {
        return Err(Error::Gui);
    }
    Ok(gui)
}

#[cfg(target_os = "macos")]
async fn discover_at(
    root: &std::path::Path,
    owner: u32,
    admin: u32,
    listening: impl AsyncFn(u16) -> bool,
) -> Option<Transport> {
    use rustix::fs::OFlags;
    use std::os::unix::fs::MetadataExt;
    use tokio::{fs, io::AsyncReadExt};

    let directory =
        checked_open(root, owner, 0o40755, OFlags::DIRECTORY | OFlags::NOFOLLOW).await?;
    let link = root.join("ipnport");
    let ipnport = checked_open(&link, owner, 0o120755, OFlags::SYMLINK).await?;
    let target = fs::read_link(&link).await.ok()?;
    let port = target.to_str()?;
    let number = port.parse::<u16>().ok()?;
    if number == 0 || number.to_string() != port {
        return None;
    }

    let ro = root.join(format!("sameuserproof-ro-{port}"));
    let file = match fs::symlink_metadata(&ro).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let rw = root.join(format!("sameuserproof-{port}"));
            let file = checked_open(&rw, owner, 0o100640, OFlags::NOFOLLOW).await?;
            if file.metadata().await.ok()?.gid() != admin {
                return None;
            }
            file
        },
        _ => checked_open(&ro, owner, 0o100644, OFlags::NOFOLLOW).await?,
    };
    let mut token = String::new();
    file.take(22).read_to_string(&mut token).await.ok()?;
    let gui = proof(port, &token)?;
    if !still_published(root, &directory).await
        || !still_published(&link, &ipnport).await
        || !listening(number).await
    {
        return None;
    }
    Some(gui)
}

#[cfg(target_os = "macos")]
async fn checked_open(
    path: &std::path::Path,
    uid: u32,
    mode: u32,
    flags: rustix::fs::OFlags,
) -> Option<tokio::fs::File> {
    use std::os::unix::fs::MetadataExt;
    use tokio::fs;
    let before = fs::symlink_metadata(path).await.ok()?;
    if before.uid() != uid || before.mode() != mode {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            (flags | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .try_into()
                .ok()?,
        )
        .open(path)
        .await
        .ok()?;
    let after = file.metadata().await.ok()?;
    (after.dev() == before.dev()
        && after.ino() == before.ino()
        && after.uid() == uid
        && after.mode() == mode)
        .then_some(file)
}

#[cfg(target_os = "macos")]
async fn still_published(path: &std::path::Path, file: &tokio::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (
        tokio::fs::symlink_metadata(path).await,
        file.metadata().await,
    ) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[test]
fn listener_requires_one_matching_loopback_owner() {
    let good = "p123\ncIPNExtension\nu501\nf8\nn127.0.0.1:4321\n";
    assert!(trusted_listener(good, 4321, 501));
    assert!(trusted_listener(&good.replace("u501", "u0"), 4321, 501));
    assert!(trusted_listener(
        &good.replace("IPNExtension", "Tailscale"),
        4321,
        501
    ));
    for bad in [
        good.replace("u501", "u502"),
        good.replace("IPNExtension", "shim"),
        good.replace("127.0.0.1", "*"),
        good.replace("4321", "1234"),
        format!("{good}{good}"),
        String::new(),
    ] {
        assert!(!trusted_listener(&bad, 4321, 501));
    }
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
    assert!(proof("1234", "0123456789abcdef0123\n\n").is_none());
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn discovery_requires_a_trusted_listener_and_secure_publication() -> anyhow::Result<()> {
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let path = std::env::temp_dir().join(format!(
            "duet-proof-{}",
            hex::encode(getrandom::u64()?.to_le_bytes())
        ));
        fs::create_dir(&path)?;
        let dir = Directory(path);
        let root = &dir.0;
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        let link = root.join("ipnport");
        symlink("4321", &link)?;
        let ro = root.join("sameuserproof-ro-4321");
        let rw = root.join("sameuserproof-4321");
        fs::write(&rw, "aaaaaaaaaaaaaaaaaaaa\n")?;
        fs::set_permissions(&rw, fs::Permissions::from_mode(0o640))?;
        fs::write(&ro, "bbbbbbbbbbbbbbbbbbbb\n")?;
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o644))?;
        let listening = async |port| port == 4321;
        let token = |gui| match gui {
            Some(Transport::Gui(4321, token)) => Some(token.expose_secret().to_owned()),
            _ => None,
        };
        assert_eq!(
            token(discover_at(root, uid, gid, listening).await).as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbb")
        );
        assert!(
            discover_at(root, uid, gid, async |_| false).await.is_none(),
            "untrusted listener"
        );
        assert!(discover_at(root, uid ^ 1, gid, listening).await.is_none());
        fs::set_permissions(root, fs::Permissions::from_mode(0o777))?;
        assert!(discover_at(root, uid, gid, listening).await.is_none());
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o666))?;
        assert!(discover_at(root, uid, gid, listening).await.is_none());
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o644))?;
        fs::write(&ro, "bad")?;
        assert!(discover_at(root, uid, gid, listening).await.is_none());
        fs::remove_file(&ro)?;
        symlink(&rw, &ro)?;
        assert!(discover_at(root, uid, gid, listening).await.is_none());
        fs::remove_file(&ro)?;
        assert_eq!(
            token(discover_at(root, uid, gid, listening).await).as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaa")
        );
        assert!(discover_at(root, uid, gid ^ 1, listening).await.is_none());
        fs::remove_file(&link)?;
        symlink("04321", &link)?;
        assert!(discover_at(root, uid, gid, listening).await.is_none());
        Ok(())
    }
}
