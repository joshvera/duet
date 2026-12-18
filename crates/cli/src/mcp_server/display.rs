//! Local displays available before opening a share.
use crate::{
    approve,
    host::{Event, Via},
    pair::Pair,
    pane::Found,
    surface::{Supervisor, Surface},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

pub(super) async fn prepare(
    via: &Via,
    pair: Option<&Pair>,
    label: &str,
    person_pane: Option<&Found>,
    surfaces: &mut Vec<Arc<dyn Surface>>,
    events: &mpsc::Sender<Event>,
) -> anyhow::Result<Option<approve::StartingPane>> {
    if !matches!(via, Via::Sheprd(_) | Via::Tailnet(_)) && pair.is_none() {
        return Ok(None);
    }
    let starting = if let Some(found) = person_pane {
        let pane = approval_pane(found, None, events).await?;
        surfaces.push(pane.surface.clone());
        Some(pane)
    } else {
        None
    };
    let supervisor = Supervisor::new(surfaces.clone());
    if matches!(via, Via::Sheprd(_) | Via::Tailnet(_)) {
        anyhow::ensure!(
            crate::host::invites::can_notify(
                &supervisor,
                &pair.map_or_else(|| "default".into(), Pair::label)
            ),
            "{}",
            crate::host::invites::NO_DISPLAY
        );
    }
    if let Some(pair) = pair {
        pair.consent(label, &supervisor).await?;
    }
    Ok(starting)
}

pub(super) async fn approval_pane(
    found: &Found,
    link: Option<&str>,
    events: &mpsc::Sender<Event>,
) -> anyhow::Result<approve::StartingPane> {
    let socket = approve::private_socket_path()?;
    let mut pane = approve::StartingPane::bind(socket.clone(), link, events.clone())?;
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let approver = [
        exe,
        "approve".into(),
        "--socket".into(),
        socket.to_string_lossy().into_owned(),
    ];
    found.pane.split_below(&approver).await?;
    if link.is_none() {
        tokio::time::timeout(Duration::from_secs(10), &mut pane.connected).await??;
    }
    Ok(pane)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sheprd_preflight_requires_local_delivery_before_opening() -> anyhow::Result<()> {
        let (events, _rx) = mpsc::channel(1);
        let via = Via::Sheprd(Vec::new());
        let mut surfaces = Vec::new();
        assert!(
            prepare(&via, None, "test", None, &mut surfaces, &events)
                .await
                .is_err(),
            "would open without a display"
        );
        let (bar, _questions, _notes, _live) = crate::surface::tests::live_channel();
        surfaces.push(bar);
        assert!(
            prepare(&via, None, "test", None, &mut surfaces, &events)
                .await?
                .is_none()
        );
        Ok(())
    }
}
