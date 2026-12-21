//! `duet share`: run an agent in a local PTY and stream it to a relay.

use std::{
    ffi::OsString,
    io::{IsTerminal, Read, Write},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context, bail};
use duet_protocol::{
    Mode,
    usage::Cap,
    wire::{TermSize, View},
};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::mpsc;

use crate::{
    harness::Harness,
    host::{self, Event},
    invite,
    overlay::{KeyAction, Overlay},
    recording::Store,
    sink::Sink,
    surface::{ChannelSurface, Supervisor},
    transcript::{self, claude::Claude},
    usage::{Ledger, Measures, Meter},
};

pub(crate) struct ShareArgs {
    pub(crate) via: host::Via,
    pub(crate) mode: Mode,
    pub(crate) ttl: Duration,
    pub(crate) offer: host::Offer,
    pub(crate) pair: Option<crate::pair::Pair>,
    /// Each guest's cap on what its prompts may spend.
    pub(crate) cap: Cap,
    pub(crate) record: bool,
    pub(crate) agent: Vec<OsString>,
}

/// Chunks waiting between threads and the relay. Bounded, so a stuck relay
/// slows the stream instead of growing memory.
/// The terminal's own controls, shown before the share starts.
const CONTROLS: &str =
    "Ctrl-] m changes the guests' mode while sharing; the share ends when the agent exits.";

const QUEUE: usize = 1_024;

const TICK: Duration = Duration::from_millis(250);

/// How long to wait for more output once the agent exited.
const DRAIN: Duration = Duration::from_millis(100);

/// How long, at most, to keep reading output once the agent exited.
const DRAIN_TOTAL: Duration = Duration::from_millis(500);

/// How long the link gets to finish once the agent exited.
pub(crate) const CLOSE: Duration = Duration::from_secs(2);

pub(crate) async fn run(args: ShareArgs) -> anyhow::Result<i32> {
    let Some(program) = args.agent.first() else {
        bail!("missing agent command");
    };
    let label = Path::new(program).file_name().map_or_else(
        || "agent".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let interactive = std::io::stdin().is_terminal();
    if args.pair.is_some() && !interactive {
        bail!("duet pair needs a terminal to ask before recording");
    }
    let size = terminal_size();
    // Only Claude Code's transcript is found exactly, by its process id:
    // anything else reports no usage, so a cap could only refuse.
    let claude = Harness::from_program(&program.to_string_lossy()) == Some(Harness::ClaudeCode);
    if !args.cap.is_none() && !claude {
        bail!(
            "guest caps need a session that reports usage: `duet share` measures Claude Code \
             (`duet share -- claude`); {label} reports none"
        );
    }
    let ledger = Ledger::new(args.cap);
    if claude {
        ledger.expect(Measures::TOKENS);
    }

    if let Some(pair) = &args.pair {
        eprintln!("duet will {}", pair.warning(&label));
        eprint!("Press Enter to share and record (Ctrl-C to cancel) ");
        let read = tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
            .await??;
        if read == 0 {
            bail!("pairing cancelled");
        }
    }
    let mut link = host::open(
        &args.via,
        args.mode,
        args.ttl,
        size,
        &label,
        View::Screen,
        args.offer,
        args.record.then(Store::open).transpose()?,
    )
    .await?;
    link.pair = args.pair;
    let join_link = link.join_link.clone();
    eprint!(
        "{}",
        invite::banner(
            &label,
            // The pairing invite's holders get auto as they join.
            if link.pair.is_some() {
                Mode::Auto
            } else {
                args.mode
            },
            args.ttl,
            &join_link,
            crate::person::name().await.as_deref(),
        )
    );
    if let Some(review_link) = &link.review_link {
        eprint!("{}", invite::reviewer_banner(&label, review_link));
    }
    if let Some(host_link) = &link.host_link {
        eprint!("{}", invite::host_page(host_link));
    }
    if let Some(path) = &link.recording {
        eprint!("Recording to {} (guests are told).\r\n", path.display());
    }
    if interactive {
        eprint!("{CONTROLS}\r\n");
    }
    if interactive && link.pair.is_none() {
        eprint!("Press Enter to start {label} (Ctrl-C to cancel) ");
        tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new())).await??;
    }

    let pty = native_pty_system().openpty(pty_size(size))?;
    let mut command = CommandBuilder::new(program);
    command.args(&args.agent[1..]);
    command.cwd(std::env::current_dir()?);
    let mut child = pty
        .slave
        .spawn_command(command)
        .with_context(|| format!("could not start {label}"))?;
    drop(pty.slave);
    // What the agent spends, once Claude Code writes its transcript; until
    // then usage is unknown and a cap refuses.
    if claude
        && let Some(pid) = child.process_id()
        && let Some(format) = Claude::new(pid, std::env::current_dir()?)
    {
        transcript::meter(format, Meter::new(&ledger), Measures::TOKENS);
    }
    let master = pty.master;
    let mut reader = master.try_clone_reader()?;
    let mut writer = master.take_writer()?;

    let _raw = interactive.then(RawMode::enable).transpose()?;

    // Everything typed into the agent, by the host or approved guests.
    let (to_pty, pty_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for bytes in pty_rx {
            if writer
                .write_all(&bytes)
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let (output_tx, mut output_rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    std::thread::spawn(move || {
        let mut buf = [0_u8; 16 * 1024];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            if output_tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (keys_tx, mut keys_rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    if interactive {
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0_u8; 4 * 1024];
            while let Ok(n @ 1..) = stdin.read(&mut buf) {
                if keys_tx.blocking_send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }

    let (events_tx, events_rx) = mpsc::channel(QUEUE);
    let (questions_tx, mut questions_rx) = mpsc::channel(16);
    let (notes_tx, mut notes_rx) = mpsc::channel(16);
    // The bar over the agent shows and asks. Without a keyboard nobody is
    // there: guests can read, but their input is refused.
    let overlay_surface = ChannelSurface::new(
        questions_tx,
        notes_tx,
        Arc::new(AtomicBool::new(interactive)),
    );
    // The host page, while open, is asked alongside the bar.
    let supervisor =
        Supervisor::new(vec![Arc::new(overlay_surface)]).with_companion(link.page_surface());
    let closer = link.closer();
    let mut link_task = tokio::spawn(link.run(
        events_rx,
        events_tx.clone(),
        Sink::Pty(to_pty.clone()),
        supervisor,
        ledger,
    ));

    let mut overlay = Overlay::new(size.rows, size.cols);
    let mut stdout = std::io::stdout();
    let mut exit = tokio::task::spawn_blocking(move || child.wait());
    let mut tick = tokio::time::interval(TICK);
    let mut current = size;
    let mut sharing = true;
    let status = loop {
        tokio::select! {
            status = &mut exit => break status??,
            Some(chunk) = output_rx.recv() => {
                overlay.output(&mut stdout, &chunk)?;
                if sharing {
                    let _ = events_tx.try_send(Event::Output(chunk));
                }
            },
            Some(bytes) = keys_rx.recv() => match overlay.key(&mut stdout, &bytes)? {
                KeyAction::Forward(bytes) => to_pty.send(bytes)?,
                KeyAction::CycleMode => { let _ = events_tx.try_send(Event::CycleMode); },
                KeyAction::ShowLink => overlay.note(&mut stdout, join_link.clone())?,
                KeyAction::Nothing => {},
            },
            Some(question) = questions_rx.recv() => overlay.ask(&mut stdout, question)?,
            Some(note) = notes_rx.recv() => overlay.take(&mut stdout, note)?,
            result = &mut link_task, if sharing => {
                sharing = false;
                let message = match result {
                    Ok(Ok(())) => "the share ended; the agent keeps running locally".to_owned(),
                    Ok(Err(error)) => format!("the share failed: {error}"),
                    Err(error) => format!("the share failed: {error}"),
                };
                overlay.note(&mut stdout, message)?;
            },
            _ = tick.tick() => {
                overlay.tick(&mut stdout)?;
                let now = terminal_size();
                if now != current {
                    current = now;
                    master.resize(pty_size(now))?;
                    overlay.resize(now.rows, now.cols);
                    let _ = events_tx.try_send(Event::Resize(now));
                }
            },
        }
    };
    // The agent's last words, still on their way from the PTY. Bounded in
    // total: a background process the agent left may keep writing.
    let drained = tokio::time::Instant::now() + DRAIN_TOTAL;
    while let Ok(Some(chunk)) = tokio::time::timeout_at(
        drained.min(tokio::time::Instant::now() + DRAIN),
        output_rx.recv(),
    )
    .await
    {
        overlay.output(&mut stdout, &chunk)?;
        if sharing {
            let _ = events_tx.try_send(Event::Output(chunk));
        }
    }
    // Let the link send what is queued and close its recording, then stop
    // it in time to finish, however much a throttled relay still queues.
    closer.within(CLOSE);
    let _ = events_tx.send(Event::Stop).await;
    if sharing {
        let _ = tokio::time::timeout(CLOSE, &mut link_task).await;
    }
    drop(_raw);
    eprintln!("\r\nduet: {label} exited; the share is closed.");
    Ok(i32::try_from(status.exit_code()).unwrap_or(1))
}

fn terminal_size() -> TermSize {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    TermSize { cols, rows }
}

fn pty_size(size: TermSize) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Raw mode for the host's terminal, restored on drop even on error.
pub(crate) struct RawMode;

impl RawMode {
    pub(crate) fn enable() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
