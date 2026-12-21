//! The live view `join` opens beside the agent that joined: `duet join`
//! in a pane on the agent's right, in tmux, Herdr or Rex, so the person
//! watches the shared session change while their agent works in it.
//!
//! The link is a secret, so it never goes on a command line or into a
//! multiplexer's saved environment: it waits in a file only its owner can
//! read, and `duet join --link-file` deletes it once read.

use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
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

/// Open the live view of `link` beside this agent.
pub(crate) async fn open(link: &str, target: &Target) -> Result<(), NoView> {
    if one_connection(target) {
        return Err(NoView::OneConnection);
    }
    let place = Place::current().await.ok_or(NoView::NoPlace)?;
    let file = LinkFile::write(link).map_err(|error| NoView::Failed(format!("{error:#}")))?;
    let command = file
        .command()
        .map_err(|error| NoView::Failed(format!("{error:#}")))?;
    match place.split_right(&command).await {
        // The viewer deletes the file once it has read it.
        Ok(()) => {
            file.keep();
            Ok(())
        },
        Err(error) => Err(NoView::Failed(format!("{error:#}"))),
    }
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

    fn keep(mut self) {
        self.kept = true;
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
/// private directory.
pub(crate) fn take(path: &Path) -> anyhow::Result<String> {
    let link = std::fs::read_to_string(path)
        .with_context(|| format!("could not read the link at {}", path.display()));
    remove(path);
    Ok(link?.trim().to_owned())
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
        file.keep();
        assert_eq!(take(&path)?, SHEPRD);
        assert!(!path.exists());
        assert!(path.parent().is_some_and(|dir| !dir.exists()));
        assert!(take(&path).is_err(), "read twice");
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
