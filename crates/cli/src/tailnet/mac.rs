//! macsys publication: https://github.com/tailscale/tailscale/blob/v1.106.6/safesocket/safesocket_darwin.go
use std::{
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime},
};

use rustix::fs::OFlags;
use secrecy::SecretString;
use tokio::{fs, io::AsyncReadExt};

use crate::tailnet::client::{Error, Transport, output};

#[derive(Debug, thiserror::Error)]
pub(super) enum Refusal {
    #[error("root Tailscale daemon not running")]
    Absent,
    #[error("multiple root Tailscale daemons")]
    Ambiguous,
    #[error("unsupported App Store IPNExtension proof layout")]
    AppStore,
    #[error("cannot determine Tailscale daemon start time")]
    Start,
    #[error("macOS proof or ipnport files older than daemon")]
    Stale,
    #[error("wrong ownership, type or mode on macOS Tailscale directory, link or proof")]
    Permissions,
    #[error("cannot read macOS Tailscale publication")]
    Read,
    #[error("invalid macOS ipnport or proof contents")]
    Invalid,
    #[error("macOS Tailscale publication changed")]
    Changed,
}

fn macsys(command: &str) -> bool {
    let Some((uuid, suffix)) = command
        .strip_prefix("/Library/SystemExtensions/")
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    suffix
        == "io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension"
        && uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

// Darwin ps etime is [[days-]hh:]mm:ss, including 60:00 at exactly one hour.
fn elapsed(value: &str) -> Option<Duration> {
    let (days, clock) = value.split_once('-').unwrap_or(("0", value));
    let (left, seconds) = clock.rsplit_once(':')?;
    let (hours, minutes) = left.split_once(':').unwrap_or(("0", left));
    let days = days.parse::<u32>().ok()?;
    let hours = hours.parse::<u32>().ok()?;
    let minutes = minutes.parse::<u32>().ok()?;
    let seconds = seconds.parse::<u32>().ok()?;
    if hours > 24 || minutes > 60 || seconds >= 60 {
        return None;
    }
    Some(Duration::from_secs(
        u64::from(days) * 86400 + u64::from(hours * 3600 + minutes * 60 + seconds),
    ))
}

fn daemon_start(rows: &str, now: SystemTime) -> Result<Option<SystemTime>, Refusal> {
    let mut start = None;
    let mut app_store = false;
    for row in rows.lines() {
        let mut fields = row.split_ascii_whitespace();
        let (Some(uid), Some(state), Some(age)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if state.starts_with('Z') {
            continue;
        }
        let Some(command) = fields.next() else {
            continue;
        };
        if fields.next().is_some() {
            continue;
        }
        let name = command.rsplit('/').next();
        app_store |= name == Some("IPNExtension");
        if uid != "0" || !(macsys(command) || name == Some("tailscaled")) {
            continue;
        }
        if start.is_some() {
            return Err(Refusal::Ambiguous);
        }
        start = Some(
            now.checked_sub(elapsed(age).ok_or(Refusal::Start)?)
                .ok_or(Refusal::Start)?,
        );
    }
    if start.is_none() && app_store {
        return Err(Refusal::AppStore);
    }
    Ok(start)
}

async fn running() -> Result<Option<SystemTime>, Error> {
    let bytes = output("/bin/ps", &["-axww", "-o", "uid=,state=,etime=,comm="]).await?;
    // Sampling after ps conservatively rounds the start time later.
    Ok(daemon_start(
        &String::from_utf8_lossy(&bytes),
        SystemTime::now(),
    )?)
}

pub(super) async fn discover() -> Result<Option<Transport>, Error> {
    let root = Path::new("/Library/Tailscale");
    if let Err(e) = fs::symlink_metadata(root.join("ipnport")).await
        && e.kind() == std::io::ErrorKind::NotFound
    {
        // Identify unsupported App Store installs before considering CLI fallback.
        running().await?;
        return Ok(None);
    }
    // macOS admin group is gid 80.
    discover_at(root, 0, 80, running).await.map(Some)
}

async fn discover_at(
    root: &Path,
    owner: u32,
    admin: u32,
    running: impl AsyncFn() -> Result<Option<SystemTime>, Error>,
) -> Result<Transport, Error> {
    let directory =
        checked_open(root, owner, 0o40755, OFlags::DIRECTORY | OFlags::NOFOLLOW).await?;
    let link = root.join("ipnport");
    let ipnport = checked_open(&link, owner, 0o120755, OFlags::SYMLINK).await?;
    let target = fs::read_link(&link).await.map_err(|_| Refusal::Read)?;
    let port = target.to_str().ok_or(Refusal::Invalid)?;
    let number = port.parse::<u16>().map_err(|_| Refusal::Invalid)?;
    if number == 0 || number.to_string() != port {
        return Err(Refusal::Invalid.into());
    }

    let ro = root.join(format!("sameuserproof-ro-{port}"));
    let rw = root.join(format!("sameuserproof-{port}"));
    let mut oldest = modified(&ipnport).await?;
    let (path, mut file) = match fs::symlink_metadata(&ro).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let file = checked_open(&rw, owner, 0o100640, OFlags::NOFOLLOW).await?;
            if file.metadata().await.map_err(|_| Refusal::Read)?.gid() != admin {
                return Err(Refusal::Permissions.into());
            }
            (rw, file)
        },
        _ => {
            let file = checked_open(&ro, owner, 0o100644, OFlags::NOFOLLOW).await?;
            // Non-admin users can stat the companion proof but cannot read it.
            match fs::symlink_metadata(&rw).await {
                Ok(meta) => {
                    if meta.uid() != owner || meta.gid() != admin || meta.mode() != 0o100640 {
                        return Err(Refusal::Permissions.into());
                    }
                    oldest = oldest.min(meta.modified().map_err(|_| Refusal::Read)?);
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(_) => return Err(Refusal::Read.into()),
            }
            (ro, file)
        },
    };
    oldest = oldest.min(modified(&file).await?);
    let mut token = String::new();
    (&mut file)
        .take(22)
        .read_to_string(&mut token)
        .await
        .map_err(|_| Refusal::Read)?;
    let token = token.strip_suffix('\n').unwrap_or(&token);
    if token.len() != 20 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Refusal::Invalid.into());
    }
    let start = running().await?.ok_or(Refusal::Absent)?;
    if start
        .duration_since(oldest)
        .is_ok_and(|age| age > Duration::from_secs(5))
    {
        return Err(Refusal::Stale.into());
    }
    if !still_published(root, &directory).await
        || !still_published(&link, &ipnport).await
        || !still_published(&path, &file).await
    {
        return Err(Refusal::Changed.into());
    }
    Ok(Transport::Gui(number, SecretString::from(token)))
}

async fn modified(file: &fs::File) -> Result<SystemTime, Refusal> {
    file.metadata()
        .await
        .and_then(|m| m.modified())
        .map_err(|_| Refusal::Read)
}

async fn checked_open(
    path: &Path,
    uid: u32,
    mode: u32,
    flags: OFlags,
) -> Result<fs::File, Refusal> {
    let before = fs::symlink_metadata(path)
        .await
        .map_err(|_| Refusal::Read)?;
    if before.uid() != uid || before.mode() != mode {
        return Err(Refusal::Permissions);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            (flags | OFlags::NONBLOCK)
                .bits()
                .try_into()
                .map_err(|_| Refusal::Read)?,
        )
        .open(path)
        .await
        .map_err(|_| Refusal::Read)?;
    let after = file.metadata().await.map_err(|_| Refusal::Read)?;
    (after.dev() == before.dev()
        && after.ino() == before.ino()
        && after.uid() == uid
        && after.mode() == mode)
        .then_some(file)
        .ok_or(Refusal::Changed)
}

async fn still_published(path: &Path, file: &fs::File) -> bool {
    match (fs::symlink_metadata(path).await, file.metadata().await) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(test)]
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

    const MACSYS: &str = "/Library/SystemExtensions/01234567-89AB-CDEF-0123-456789ABCDEF/io.tailscale.ipn.macsys.network-extension.systemextension/Contents/MacOS/io.tailscale.ipn.macsys.network-extension";

    #[test]
    fn recognizes_only_live_root_daemons() -> anyhow::Result<()> {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(200_000);
        let gui = "501 S 00:30 /Applications/Tailscale.app/Contents/MacOS/Tailscale";
        for row in [
            format!("501 S 00:01 {MACSYS}"),
            format!("0 Z 00:01 {MACSYS}"),
            format!("0 S 00:01 {MACSYS}.fake"),
            format!("0 S 00:01 {}", MACSYS.replace("01234567", "bad")),
            format!("0 S 00:01 /tmp{MACSYS}"),
            "0 S 00:01 /tmp/faketailscaled".into(),
            "501 S 00:01 tailscaled".into(),
        ] {
            assert!(
                daemon_start(&format!("{gui}\n{row}"), now)?.is_none(),
                "{row}"
            );
        }
        for (row, seconds) in [
            (format!("0 Ss 01-01:02:03 {MACSYS}"), 90123),
            ("0 S 02:03:04 /usr/local/bin/tailscaled".into(), 7384),
            ("0 R 01:01 tailscaled".into(), 61),
        ] {
            assert_eq!(
                daemon_start(&format!("{gui}\n{row}"), now)?,
                Some(now - Duration::from_secs(seconds))
            );
        }
        assert!(matches!(
            daemon_start("501 S 00:01 /path/IPNExtension", now),
            Err(Refusal::AppStore)
        ));
        assert!(matches!(
            daemon_start("0 S invalid tailscaled", now),
            Err(Refusal::Start)
        ));
        assert!(matches!(
            daemon_start("0 S 00:01 tailscaled\n0 R 00:02 tailscaled", now),
            Err(Refusal::Ambiguous)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn discovery_requires_a_root_daemon_and_secure_publication() -> anyhow::Result<()> {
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
        let processes = format!("    0 Ss 01-00:00:00 {MACSYS}\n");
        let now = fs::symlink_metadata(&link)?.modified()?;
        let running = async || Ok(daemon_start(&processes, now)?);
        let token = |gui| match gui {
            Ok(Transport::Gui(4321, token)) => Some(token.expose_secret().to_owned()),
            _ => None,
        };
        assert_eq!(
            token(discover_at(root, uid, gid, running).await).as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbb")
        );
        assert!(matches!(
            discover_at(root, uid, gid, async || Ok(None)).await,
            Err(Error::Gui(Refusal::Absent))
        ));
        assert!(matches!(
            discover_at(root, uid ^ 1, gid, running).await,
            Err(Error::Gui(Refusal::Permissions))
        ));

        // Hold both proofs newer than the link to isolate the skew boundary.
        let fresh = now + Duration::from_secs(10);
        let stale = now - Duration::from_secs(6);
        for proof in [&ro, &rw] {
            fs::File::open(proof)?.set_modified(fresh)?;
        }
        assert!(
            discover_at(root, uid, gid, async || Ok(Some(
                now + Duration::from_secs(5)
            )))
            .await
            .is_ok()
        );
        assert!(matches!(
            discover_at(root, uid, gid, async || Ok(Some(
                now + Duration::from_secs(6)
            )))
            .await,
            Err(Error::Gui(Refusal::Stale))
        ));
        for proof in [&ro, &rw] {
            let file = fs::File::open(proof)?;
            file.set_modified(stale)?;
            assert!(
                matches!(
                    discover_at(root, uid, gid, async || Ok(Some(now))).await,
                    Err(Error::Gui(Refusal::Stale))
                ),
                "stale {proof:?}"
            );
            file.set_modified(fresh)?;
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o777))?;
        assert!(discover_at(root, uid, gid, running).await.is_err());
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o666))?;
        assert!(discover_at(root, uid, gid, running).await.is_err());
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o644))?;
        for bad in ["bad", "bbbbbbbbbbbbbbbbbbbb\n\n", "zzzzzzzzzzzzzzzzzzzz"] {
            fs::write(&ro, bad)?;
            assert!(matches!(
                discover_at(root, uid, gid, running).await,
                Err(Error::Gui(Refusal::Invalid))
            ));
        }
        fs::remove_file(&ro)?;
        symlink(&rw, &ro)?;
        assert!(discover_at(root, uid, gid, running).await.is_err());
        fs::remove_file(&ro)?;
        assert_eq!(
            token(discover_at(root, uid, gid, running).await).as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaa")
        );
        assert!(discover_at(root, uid, gid ^ 1, running).await.is_err());
        fs::remove_file(&link)?;
        symlink("04321", &link)?;
        assert!(discover_at(root, uid, gid, running).await.is_err());
        Ok(())
    }
}
