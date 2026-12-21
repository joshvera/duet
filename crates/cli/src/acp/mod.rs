//! `duet acp -- <agent>`: share any Agent Client Protocol session.
//!
//! An ACP client (Zed, Sheprd, ...) starts `duet acp` as its agent; duet
//! starts the real agent and sits between them on stdio, passing every
//! message through as it came. Guests read the shared session's
//! conversation, rendered from the agent's `session/update` notifications
//! like every other conversation source, and approved guest prompts reach
//! the agent as `session/prompt` turns framed as a guest's.
//!
//! The person is asked in their client's own permission dialog
//! (`session/request_permission`, see [`ask`]), and in a `duet approve`
//! pane when the client runs in tmux, Herdr, or Rex. `/duet` typed in the client
//! shows the link and controls the share (see [`command`]).

mod ask;
mod command;
mod proxy;
mod side;
mod state;
#[cfg(test)]
mod tests;

use std::{
    ffi::OsString,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context, bail};
use duet_protocol::{
    Mode,
    usage::Cap,
    wire::{TermSize, View},
};
pub(crate) use proxy::{Proxy, Target};
use tokio::{
    process::{Child, Command},
    sync::{mpsc, oneshot, watch},
};

use crate::{
    approve,
    conversation::Rendered,
    host::{self, Event},
    invite,
    pane::Beside,
    recording::Store,
    sink::Sink,
    source,
    surface::{ChannelSurface, Supervisor, Surface},
    usage::Ledger,
};

const CONVERSATION_SIZE: TermSize = TermSize { cols: 80, rows: 24 };

/// How long the agent has to exit once the client is gone.
const EXIT_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct AcpArgs {
    pub(crate) via: host::Via,
    pub(crate) mode: Mode,
    pub(crate) ttl: Duration,
    /// Also a reviewer link (#19).
    pub(crate) reviewer: bool,
    /// Whether guests may read the repository's code: the person's own
    /// command line chose it, as with `duet share --code`.
    pub(crate) code: duet_protocol::code::CodeAccess,
    /// Record the share on this machine; guests are told.
    pub(crate) record: bool,
    pub(crate) agent: Vec<OsString>,
}

pub(crate) async fn run(args: AcpArgs) -> anyhow::Result<i32> {
    let Some(program) = args.agent.first() else {
        bail!("missing agent command");
    };
    let label = Path::new(program).file_name().map_or_else(
        || "agent".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut child = Command::new(program)
        .args(&args.agent[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("could not start {label}"))?;
    let agent_in = child.stdin.take().context("no stdin for the agent")?;
    let agent_out = child.stdout.take().context("no stdout for the agent")?;
    // One prefix per side: the agent sees the ids of duet's turns, so it
    // must never learn those of duet's questions to the person.
    let proxy = Proxy::new(
        side::Side::new(tokio::io::stdout(), &side::random_prefix()?),
        side::Side::new(agent_in, &side::random_prefix()?),
        &label,
    );
    let mut from_client = tokio::spawn({
        let proxy = proxy.clone();
        async move { proxy.pump_client(tokio::io::stdin()).await }
    });
    let mut from_agent = tokio::spawn({
        let proxy = proxy.clone();
        async move { proxy.pump_agent(agent_out).await }
    });
    let (events_tx, events_rx) = mpsc::channel(256);
    let (closer_tx, mut closer) = oneshot::channel();
    let mut sharing = tokio::spawn(share(
        args,
        label,
        proxy,
        events_tx.clone(),
        events_rx,
        closer_tx,
    ));

    let status = tokio::select! {
        status = child.wait() => status?,
        // The client is gone and the agent's input closed, or nothing more
        // can be read from the agent: either way the session is over.
        _ = &mut from_client => {
            end(&mut child).await?
        },
        _ = &mut from_agent => {
            end(&mut child).await?
        },
    };
    // Let the link send what is queued and finish its recording, in time:
    // returning first would end the process mid-write.
    if let Ok(closer) = closer.try_recv() {
        closer.within(crate::share::CLOSE);
    }
    let _ = events_tx.send(Event::Stop).await;
    let _ = tokio::time::timeout(crate::share::CLOSE, &mut sharing).await;
    Ok(status.code().unwrap_or(1))
}

/// The agent's exit, given `EXIT_GRACE` to come before it is killed.
async fn end(child: &mut Child) -> std::io::Result<ExitStatus> {
    match tokio::time::timeout(EXIT_GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            child.kill().await?;
            child.wait().await
        },
    }
}

/// Open the share and serve it until it ends. The proxy goes on either
/// way: a share that cannot start never breaks the client's agent.
async fn share(
    args: AcpArgs,
    label: String,
    proxy: Proxy,
    events_tx: mpsc::Sender<Event>,
    events_rx: mpsc::Receiver<Event>,
    closer: oneshot::Sender<host::Closer>,
) {
    let result = serve(&args, &label, &proxy, events_tx, events_rx, closer).await;
    let share = match result {
        Ok(()) => command::Share::Ended,
        Err(error) => {
            // Partly the relay's words: never raw on the client's log.
            let error = format!("{error:#}");
            let shown = host::printable(&error, command::ERROR_CHARS);
            eprintln!("duet: the share could not start: {shown}");
            command::Share::Failed(error)
        },
    };
    proxy.set_share(share);
}

async fn serve(
    args: &AcpArgs,
    label: &str,
    proxy: &Proxy,
    events_tx: mpsc::Sender<Event>,
    events_rx: mpsc::Receiver<Event>,
    closer: oneshot::Sender<host::Closer>,
) -> anyhow::Result<()> {
    let mut link = host::open(
        &args.via,
        args.mode,
        args.ttl,
        CONVERSATION_SIZE,
        label,
        View::Conversation,
        host::Offer {
            reviewers: args.reviewer,
            code: args.code,
            // Each ACP session has its own working directory, and the
            // share follows the person between sessions: so do reads.
            code_place: {
                let proxy = proxy.clone();
                crate::code::Place::Follow(Arc::new(move || proxy.shared_cwd()))
            },
            ..host::Offer::default()
        },
        args.record.then(Store::open).transpose()?,
    )
    .await?;
    let _ = closer.send(link.closer());
    let join_link = link.join_link.clone();
    let host_name = crate::person::name().await;
    let banner = invite::banner(label, args.mode, args.ttl, &join_link, host_name.as_deref());
    // The agent's stderr is the client's log: no link there, neither the
    // join link nor the host page's (#17), both secrets.
    eprintln!(
        "duet: sharing `{label}` ({}); type /duet in your client for the link",
        args.mode
    );
    if let Some(path) = &link.recording {
        eprintln!("duet: recording to {} (guests are told)", path.display());
    }

    // The client's own dialog first, where the person already is; then an
    // approve pane when the client runs in tmux, Herdr, or Rex.
    let mut surfaces: Vec<Arc<dyn Surface>> = vec![Arc::new(ask::ClientDialog::new(proxy.clone()))];
    let mut about = "Guests read this session's conversation; approved guest prompts are sent to \
                     the agent as prompts of this session, framed as a guest's. You are asked in \
                     this client's permission dialog"
        .to_owned();
    if let Some(beside) = Beside::find(source::person_pane(None).await.as_ref()) {
        let (questions_tx, questions_rx) = mpsc::channel(16);
        let (notes_tx, notes_rx) = mpsc::channel(16);
        let live = Arc::new(AtomicBool::new(false));
        let socket = approve::private_socket_path()?;
        tokio::spawn(approve::serve(
            socket.clone(),
            join_link.clone(),
            questions_rx,
            notes_rx,
            events_tx.clone(),
            live.clone(),
        ));
        let exe = std::env::current_exe()?.to_string_lossy().into_owned();
        let approver = [
            exe,
            "approve".into(),
            "--socket".into(),
            socket.to_string_lossy().into_owned(),
        ];
        beside.open(&approver).await?;
        surfaces.push(Arc::new(ChannelSurface::new(questions_tx, notes_tx, live)));
        about.push_str(&format!(", or in the duet approve pane {}", beside.place()));
    }
    // Guests' prompts are counted; an ACP agent reports no usage duet
    // reads, so their tokens and cost stay unknown and no cap is offered.
    let ledger = Ledger::new(Cap::default());
    let page = link.page_surface();
    if page.is_some() {
        about.push_str(", and on your private host page while it is open");
    }
    about.push('.');
    if let Some(path) = &link.recording {
        about.push_str(&format!(
            " The share is recorded to {} (guests are told); `duet replay` plays it.",
            path.display()
        ));
    }
    proxy.set_share(command::Share::Open {
        banner,
        about,
        host_link: link.host_link.clone(),
        review_link: link.review_link.clone(),
        rights: link.rights.clone(),
        events: events_tx.clone(),
        ledger: ledger.clone(),
        room: link.room.clone(),
    });
    tokio::spawn(feed(proxy.conversation(), events_tx.clone()));
    link.run(
        events_rx,
        events_tx,
        Sink::Acp(Target::new(proxy.clone())),
        supervisor(surfaces, page),
        ledger,
    )
    .await
}

/// The surfaces, and the host page asked alongside the first that can ask
/// (#17), as `duet share` does: whichever answers first counts. The page
/// never grants bypass (`Page::can_ask`).
fn supervisor(surfaces: Vec<Arc<dyn Surface>>, page: Option<Arc<dyn Surface>>) -> Supervisor {
    Supervisor::new(surfaces).with_companion(page)
}

/// The conversation to guests as it changes, with whether a turn runs, so
/// the host tells reviewers waiting for a turn's end (#19).
async fn feed(mut updates: watch::Receiver<Rendered>, events: mpsc::Sender<Event>) {
    loop {
        let rendered = updates.borrow_and_update().clone();
        let event = Event::Conversation {
            idle: rendered.idle(),
            text: rendered.text,
        };
        if events.send(event).await.is_err() || updates.changed().await.is_err() {
            return;
        }
    }
}
