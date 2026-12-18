//! The link's recording: what it writes as the share runs and ends, the
//! deadline that lets it finish however much is still queued, and the
//! rules that keep a recorded share told to its guests.

use std::time::Duration;

use duet_protocol::{
    Mode,
    wire::{Outcome, TermSize, View},
};
use tokio::{sync::oneshot, time::Instant};

use super::{Link, printable};
use crate::{
    recording::{Entry, events},
    surface::Supervisor,
};

/// Tells a running [`Link`] when to stop, however much is still queued.
pub(crate) struct Closer(oneshot::Sender<Instant>);

impl Closer {
    #[cfg(test)]
    pub(crate) fn disconnected() -> Self {
        Self(oneshot::channel().0)
    }

    /// Give the link until `within` from now: it stops sending then,
    /// [`FINISH`] before `within` runs out, records the end, and
    /// finishes its recording.
    pub(crate) fn within(self, within: Duration) {
        let _ = self.0.send(Instant::now() + within.saturating_sub(FINISH));
    }
}

/// Time a link keeps, out of its last [`Closer::within`], to record the
/// end and finish its recording.
pub(super) const FINISH: Duration = Duration::from_millis(500);

/// What the recording says when the share ended with output still queued.
pub(super) const UNSENT: &str = "the share ended with output still queued for guests; it was \
                                 neither sent nor recorded";

/// Why a recorded share did not open on an older relay.
pub(crate) const NOT_TOLD: &str = "this relay cannot tell guests the share is recorded (it \
     predates recording), so the share did not open: update the relay, or share without \
     recording";

/// A session served end to end, from this process: with `record`, it
/// tells its guests so itself, as no relay confirms it on this path.
pub(super) fn open_local(
    mode: Mode,
    ttl: Duration,
    size: TermSize,
    label: &str,
    view: View,
    record: bool,
) -> duet_relay::local::Opened {
    let opened = duet_relay::local::open(mode, ttl, size, label, view);
    opened.session.set_recorded(record);
    opened
}

/// When `close_by` says, else never.
pub(super) async fn deadline(close_by: Option<oneshot::Receiver<Instant>>) {
    match close_by {
        Some(close_by) => match close_by.await {
            Ok(at) => tokio::time::sleep_until(at).await,
            Err(_) => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

impl Link {
    /// A handle to tell the link, once it runs, when it must be done.
    pub(crate) fn closer(&mut self) -> Closer {
        let (closer, close_by) = oneshot::channel();
        self.close_by = Some(close_by);
        Closer(closer)
    }

    /// Say which old recordings went to make room for this one.
    pub(super) fn tell_made_room(&mut self, supervisor: &Supervisor) {
        if self.made_room.is_empty() {
            return;
        }
        supervisor.note(format!(
            "removed {} old recording(s) to make room: {}",
            self.made_room.len(),
            std::mem::take(&mut self.made_room).join(", ")
        ));
    }

    /// Record why the share ended (`None`: the deadline passed), then the
    /// end, and finish the recording.
    pub(super) async fn finish_recording(
        &mut self,
        served: Option<&anyhow::Result<()>>,
        supervisor: &Supervisor,
    ) {
        let why = match served {
            None => Some(UNSENT.to_owned()),
            Some(Err(error)) => Some(printable(&format!("the share failed: {error:#}"), 200)),
            Some(Ok(())) => None,
        };
        if let Some(why) = why {
            self.record(Entry::Event(&why), supervisor).await;
        }
        self.record(Entry::Event("the share ended"), supervisor)
            .await;
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.finish().await;
        }
    }

    /// Record `entry` when recording. A recording that stops says so to
    /// the supervisor; the share goes on.
    pub(super) async fn record(&mut self, entry: Entry<'_>, supervisor: &Supervisor) {
        let masked;
        let entry = match entry {
            Entry::Event(text) if self.recorder.is_some() && self.mask_links() => {
                masked = self.mask_text(text.to_owned());
                Entry::Event(&masked)
            },
            other => other,
        };
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        if let Some(note) = recorder.write(entry).await {
            supervisor.note(note);
        }
    }

    /// Show a note guests caused, as theirs, and record it.
    pub(super) async fn guest_note(&mut self, text: impl Into<String>, supervisor: &Supervisor) {
        let text = text.into();
        self.record(Entry::Event(&text), supervisor).await;
        supervisor.guest_note(text);
    }

    /// Tell the supervisor, and record it.
    pub(super) async fn note(&mut self, text: impl Into<String>, supervisor: &Supervisor) {
        let text = text.into();
        self.record(Entry::Event(&text), supervisor).await;
        supervisor.note(text);
    }

    pub(super) async fn record_outcome(
        &mut self,
        request_id: u64,
        outcome: Outcome,
        supervisor: &Supervisor,
    ) {
        if self.recorder.is_none() {
            return;
        }
        let text = events::outcome(request_id, outcome);
        self.record(Entry::Event(&text), supervisor).await;
    }
}
