//! The live view `join` opens beside the agent that joined: `duet join`
//! in a pane on the agent's right, in tmux, Herdr or Rex, so the person
//! watches the shared session change while their agent works in it.
//!
//! The link is a secret, so it never goes on a command line or into a
//! multiplexer's saved environment: it waits in a file only its owner can
//! read, and `duet join --link-file` deletes it once read.

use std::{
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;

use crate::{e2e::Destination, pane::Pane, rex::Rex};

use super::Target;

/// Where the view can open.
enum Place {
    Pane(Pane),
    Rex(Rex),
}

impl Place {
    async fn current() -> Option<Self> {
        if let Ok(found) = Pane::current().await {
            return Some(Self::Pane(found.pane));
        }
        Rex::current().map(Self::Rex)
    }

    async fn split_right(&self, command: &[String]) -> anyhow::Result<()> {
        match self {
            Self::Pane(pane) => pane.split_right(command).await,
            Self::Rex(rex) => rex.split_right("duet view", command).await,
        }
    }
}

/// Why no view opened, said to the agent so it can tell the person.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoView {
    /// The agent is not in tmux, Herdr or Rex.
    NoPlace,
    /// A tailnet pairing invite serves one connection: a viewer on it
    /// would replace the agent's own.
    OneConnection,
    /// Opening the pane failed.
    Failed(String),
}

impl NoView {
    pub(crate) fn advice(&self) -> String {
        let why = match self {
            Self::NoPlace => "this agent is not in a tmux, Herdr or Rex pane".to_owned(),
            Self::OneConnection => {
                "a tailnet invite serves one connection at a time, and a viewer would take it from this agent".to_owned()
            },
            Self::Failed(error) => format!("opening the pane failed ({error})"),
        };
        format!(
            "No live view opened beside you: {why}. To watch the session, the user can run \
             `duet join` with the same link in another terminal; never paste the link into \
             this conversation's output."
        )
    }
}

/// How long finding the place and opening the pane may take: a wedged
/// multiplexer must not hold up the agent that just joined.
const OPEN_LIMIT: Duration = Duration::from_secs(5);

/// How long the link file waits for the viewer before duet deletes it
/// anyway, in case the pane never ran `duet join` or was closed at once.
const UNREAD_LIMIT: Duration = Duration::from_secs(60);

/// Open the live view of `link` beside this agent.
pub(crate) async fn open(link: &str, target: &Target) -> Result<(), NoView> {
    if one_connection(target) {
        return Err(NoView::OneConnection);
    }
    match tokio::time::timeout(OPEN_LIMIT, open_in_place(link)).await {
        Ok(opened) => opened,
        Err(_) => Err(NoView::Failed(format!(
            "the pane did not open within {}s",
            OPEN_LIMIT.as_secs()
        ))),
    }
}

async fn open_in_place(link: &str) -> Result<(), NoView> {
    let place = Place::current().await.ok_or(NoView::NoPlace)?;
    let file = LinkFile::write(link).map_err(|error| NoView::Failed(format!("{error:#}")))?;
    let command = file
        .command()
        .map_err(|error| NoView::Failed(format!("{error:#}")))?;
    place
        .split_right(&command)
        .await
        .map_err(|error| NoView::Failed(format!("{error:#}")))?;
    // The viewer deletes the file once it has read it; if it never does,
    // duet does.
    let path = file.keep();
    tokio::spawn(async move {
        tokio::time::sleep(UNREAD_LIMIT).await;
        remove(&path);
    });
    Ok(())
}

fn one_connection(target: &Target) -> bool {
    matches!(target, Target::Sheprd(invite) if matches!(invite.destination, Destination::Tailnet(_)))
}

/// The link, in a private directory only its owner can enter. Dropped
/// unkept, it deletes itself.
struct LinkFile {
    path: PathBuf,
    kept: bool,
}

impl LinkFile {
    fn write(link: &str) -> anyhow::Result<Self> {
        let path = crate::approve::private_dir()?.join("link");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let written = Self { path, kept: false };
        file.write_all(link.as_bytes())?;
        Ok(written)
    }

    fn command(&self) -> anyhow::Result<Vec<String>> {
        Ok(vec![
            std::env::current_exe()?.to_string_lossy().into_owned(),
            "join".into(),
            "--link-file".into(),
            self.path.to_string_lossy().into_owned(),
        ])
    }

    fn keep(mut self) -> PathBuf {
        self.kept = true;
        self.path.clone()
    }
}

impl Drop for LinkFile {
    fn drop(&mut self) {
        if !self.kept {
            remove(&self.path);
        }
    }
}

/// Read the link `open` left at `path`, then delete the file and its
/// private directory. Only a file `open` could have written is read or
/// deleted, so `--link-file` cannot be pointed at anything else.
pub(crate) fn take(path: &Path) -> anyhow::Result<String> {
    check_link_file(path)?;
    let link = std::fs::read_to_string(path)
        .with_context(|| format!("could not read the link at {}", path.display()));
    remove(path);
    Ok(link?.trim().to_owned())
}

/// `path` is `…/duet-<hex>/link`: a private directory
/// and a private file, both its owner's, neither a link.
fn check_link_file(path: &Path) -> anyhow::Result<()> {
    let not_ours = || anyhow::anyhow!("{} is not a link file duet wrote", path.display());
    let dir = path.parent().ok_or_else(not_ours)?;
    // The viewer's pane may have another temporary directory than the
    // agent's, so the name and modes carry the check, not the location.
    let named = path.file_name().is_some_and(|name| name == "link")
        && dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("duet-"))
            .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if !named {
        return Err(not_ours());
    }
    let dir_meta = std::fs::symlink_metadata(dir).map_err(|_| not_ours())?;
    let file_meta = std::fs::symlink_metadata(path).map_err(|_| not_ours())?;
    let private = dir_meta.is_dir()
        && dir_meta.mode() & 0o777 == 0o700
        && file_meta.is_file()
        && file_meta.mode() & 0o777 == 0o600
        && dir_meta.uid() == rustix::process::getuid().as_raw()
        && file_meta.uid() == dir_meta.uid();
    if !private {
        return Err(not_ours());
    }
    Ok(())
}

fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEPRD: &str = "duet+sheprd://join/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/\
                          AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA?relay=relay.example.org\
                          #AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn the_link_file_is_private_and_read_once() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let file = LinkFile::write(SHEPRD)?;
        let path = file.path.clone();
        let command = file.command()?;
        assert!(
            !command.iter().any(|arg| arg.contains("sheprd")),
            "{command:?}"
        );
        assert_eq!(command.last(), Some(&path.to_string_lossy().into_owned()));
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        let _ = file.keep();
        assert_eq!(take(&path)?, SHEPRD);
        assert!(!path.exists());
        assert!(path.parent().is_some_and(|dir| !dir.exists()));
        assert!(take(&path).is_err(), "read twice");
        Ok(())
    }

    #[test]
    fn take_refuses_files_duet_did_not_write() -> anyhow::Result<()> {
        let dir = crate::approve::private_dir()?;
        let other = dir.with_file_name(format!(
            "not-duet-{}",
            dir.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        std::fs::create_dir(&other)?;
        std::fs::remove_dir(&dir)?;
        let other = other.join("link");
        std::fs::write(&other, "keep me")?;
        assert!(take(&other).is_err());
        assert_eq!(std::fs::read_to_string(&other)?, "keep me", "not deleted");
        remove(&other);
        // A file in a duet-looking directory with the wrong mode is refused too.
        let file = LinkFile::write(SHEPRD)?;
        let path = file.keep();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
        assert!(take(&path).is_err());
        assert!(path.exists(), "not deleted");
        remove(&path);
        Ok(())
    }

    #[test]
    fn an_unkept_link_file_deletes_itself() -> anyhow::Result<()> {
        let file = LinkFile::write(SHEPRD)?;
        let path = file.path.clone();
        drop(file);
        assert!(!path.exists());
        assert!(path.parent().is_some_and(|dir| !dir.exists()));
        Ok(())
    }

    #[test]
    fn only_tailnet_invites_skip_the_view() -> anyhow::Result<()> {
        assert!(!one_connection(&Target::parse(SHEPRD)?));
        let tailnet = SHEPRD
            .replace("duet+sheprd://", "duet+tailnet://")
            .replace("relay=relay.example.org", "tcp=100.64.0.1:41641");
        assert!(one_connection(&Target::parse(&tailnet)?));
        assert!(!one_connection(&Target::parse(
            "https://duet.example/j/a/b"
        )?));
        Ok(())
    }
}
