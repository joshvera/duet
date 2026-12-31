//! Where this machine keeps its copies of threads.

use std::{
    io::Write as _,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use duet_protocol::thread::{MemberId, ThreadId};
use secrecy::ExposeSecret;

use super::{link::Link, replica::Replica};

/// What all copies on this machine may take, in bytes.
const MAX_BYTES: u64 = 1 << 30;

pub(crate) struct Home(PathBuf);

impl Home {
    /// `$XDG_DATA_HOME/duet/threads`, else `~/.local/share/duet/threads`.
    pub(crate) fn open() -> anyhow::Result<Self> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
            .context("neither XDG_DATA_HOME nor HOME is set")?;
        Ok(Self::at(base.join("duet").join("threads")))
    }

    pub(crate) fn at(dir: PathBuf) -> Self {
        Self(dir)
    }

    pub(crate) fn dir(&self, thread: ThreadId) -> PathBuf {
        self.0.join(thread.to_string())
    }

    pub(crate) fn replica(&self, thread: ThreadId) -> anyhow::Result<Replica> {
        Replica::open(&self.dir(thread), thread)
    }

    pub(crate) fn threads(&self) -> anyhow::Result<Vec<ThreadId>> {
        let entries = match std::fs::read_dir(&self.0) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", self.0.display()));
            },
        };
        let mut threads = Vec::new();
        for entry in entries {
            if let Some(thread) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
                threads.push(thread);
            }
        }
        threads.sort_unstable();
        Ok(threads)
    }

    fn bytes(&self) -> anyhow::Result<u64> {
        let mut bytes = 0;
        for thread in self.threads()? {
            for file in std::fs::read_dir(self.dir(thread))? {
                bytes += file?.metadata()?.len();
            }
        }
        Ok(bytes)
    }

    /// Whether another copy may be started, and a warning if not for long.
    pub(crate) fn room(&self) -> anyhow::Result<Option<String>> {
        self.room_in(MAX_BYTES)
    }

    pub(super) fn room_in(&self, most: u64) -> anyhow::Result<Option<String>> {
        let bytes = self.bytes()?;
        if bytes >= most {
            bail!(
                "the copies of threads on this machine take {} MiB, which is all they may: delete \
                 one with `duet thread delete`",
                bytes >> 20
            );
        }
        Ok((bytes >= most / 5 * 4).then(|| {
            format!(
                "the copies of threads on this machine take {} of {} MiB",
                bytes >> 20,
                most >> 20
            )
        }))
    }

    fn invites(&self) -> PathBuf {
        self.0.join("invites")
    }

    fn invite_file(&self, thread: ThreadId, member: MemberId) -> PathBuf {
        self.invites().join(format!("{thread}-{member}"))
    }

    /// Put a link where only this person can read it.
    pub(crate) fn write_invite(
        &self,
        thread: ThreadId,
        member: MemberId,
        link: &Link,
    ) -> anyhow::Result<PathBuf> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.invites())?;
        let path = self.invite_file(thread, member);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("could not write {}", path.display()))?;
        writeln!(file, "{}", link.text().expose_secret())?;
        Ok(path)
    }

    /// Delete the files of invites that are used, cancelled or over: with a
    /// leaked link, a leftover copy of the record opens the history.
    pub(crate) fn tidy_invites(&self, replica: &Replica) -> anyhow::Result<()> {
        let invited: Vec<MemberId> = replica.state().invited().collect();
        for id in replica.state().members().keys() {
            if !invited.contains(id) {
                remove_if_there(&self.invite_file(replica.thread(), *id))?;
            }
        }
        Ok(())
    }

    /// Delete this machine's copy, its keys included.
    pub(crate) fn delete(&self, thread: ThreadId) -> anyhow::Result<()> {
        let dir = self.dir(thread);
        for file in std::fs::read_dir(&dir)
            .with_context(|| format!("this machine has no copy of thread {thread}"))?
        {
            std::fs::remove_file(file?.path())?;
        }
        std::fs::remove_dir(&dir).with_context(|| format!("could not delete {}", dir.display()))?;
        if let Ok(invites) = std::fs::read_dir(self.invites()) {
            let ours = format!("{thread}-");
            for file in invites {
                let file = file?;
                if file.file_name().to_string_lossy().starts_with(&ours) {
                    remove_if_there(&file.path())?;
                }
            }
        }
        Ok(())
    }
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
