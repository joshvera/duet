//! Asking the person at this terminal, and nobody else.
//!
//! An agent can run a command in a real terminal and answer its question. So
//! what only a person may do is refused under any agent, however far up it
//! is (`docs/threads.md`, "A terminal alone proves nothing").

use std::io::{IsTerminal, Write as _};

use anyhow::{Context, bail};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use secrecy::{SecretString, zeroize::Zeroizing};

use crate::harness;

/// The longest link anyone pastes.
const MAX_LINK: usize = 1_024;

/// Proof that a person is there, needed for asking anything.
pub(crate) struct Person(());

impl Person {
    /// Refuses unless input and output are a terminal and no agent is above.
    pub(crate) fn here(action: &str) -> anyhow::Result<Self> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            bail!("{action} needs a person at a terminal: its input or output is piped");
        }
        match harness::agent_above() {
            Ok(None) => Ok(Self(())),
            Ok(Some(agent)) => bail!(
                "{action} is for a person, and this terminal runs under an agent ({agent}): use \
                 another terminal"
            ),
            Err(error) => Err(error.context(format!(
                "{action} is for a person, and duet cannot tell whether one is here"
            ))),
        }
    }

    /// Ask, and take only a typed `yes` for one.
    pub(crate) fn agrees(&self, question: &str) -> anyhow::Result<bool> {
        print!("{question} [yes/no] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        Ok(answer.trim().eq_ignore_ascii_case("yes"))
    }

    /// Ask, or stop the command.
    pub(crate) fn confirm(&self, question: &str) -> anyhow::Result<()> {
        if self.agrees(question)? {
            Ok(())
        } else {
            bail!("nothing was done")
        }
    }

    /// Read a link without showing it.
    pub(crate) fn secret(&self, prompt: &str) -> anyhow::Result<SecretString> {
        print!("{prompt} ");
        std::io::stdout().flush()?;
        crossterm::terminal::enable_raw_mode().context("could not hide what is typed")?;
        let typed = hidden_line();
        crossterm::terminal::disable_raw_mode()?;
        println!();
        typed
    }
}

fn hidden_line() -> anyhow::Result<SecretString> {
    let mut line = Zeroizing::new(String::with_capacity(MAX_LINK));
    loop {
        let Event::Key(key) = crossterm::event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter => return Ok(SecretString::from(line.as_str())),
            KeyCode::Backspace => {
                line.pop();
            },
            KeyCode::Esc => bail!("nothing was done"),
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                bail!("nothing was done")
            },
            KeyCode::Char(c) if line.len() < MAX_LINK => line.push(c),
            KeyCode::Char(_) => bail!("that is too long for a link"),
            _ => {},
        }
    }
}
