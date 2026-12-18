//! A share's bypass, and a guest's own time-boxed mode, gain no time
//! while the machine sleeps (`crate::clock`); and a bypass that runs out
//! takes back no guest's own mode (`Rights::lease_end`).

use super::*;

/// Let spawned timers start counting, run the paused clock on by `by`,
/// and let them report.
async fn pass(by: Duration) {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(by).await;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// The next event the link's timers send, if one comes soon.
async fn next(events: &mut mpsc::Receiver<Event>) -> Option<Event> {
    tokio::time::timeout(Duration::from_millis(10), events.recv())
        .await
        .ok()
        .flatten()
}

/// A bypass chosen a minute before the machine slept an hour is over on
/// waking: decisions see it at once, and its timer reports within
/// `RECHECK`, not nine minutes of awake time later.
#[tokio::test]
async fn a_bypass_gains_no_time_while_the_machine_sleeps() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::Auto).await?;
    let supervisor = Supervisor::default();
    let (events_tx, mut events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());

    tokio::time::pause();
    link.on_event(Event::CycleMode, &events_tx, &sink, &supervisor)
        .await?;
    pass(Duration::from_secs(60)).await;
    let now = crate::clock::now();
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::Bypass);
    crate::clock::tests::suspend(Duration::from_secs(60 * 60));
    let now = crate::clock::now();
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::Auto);
    pass(2 * crate::clock::RECHECK).await;
    let Some(Event::LeaseEnd { lease }) = next(&mut events).await else {
        anyhow::bail!("the bypass kept its awake time after the sleep");
    };
    link.on_event(Event::LeaseEnd { lease }, &events_tx, &sink, &supervisor)
        .await?;
    assert_eq!(link.rights.share_mode(), Mode::Auto);
    Ok(())
}

/// A guest's own mode for ten minutes ends on waking from an hour's
/// sleep too.
#[tokio::test]
async fn a_guests_own_mode_gains_no_time_while_the_machine_sleeps() -> anyhow::Result<()> {
    let (mut link, _sent) = fake_link(Mode::ReadOnly).await?;
    let supervisor = Supervisor::default();
    let (events_tx, mut events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());

    tokio::time::pause();
    let grant = Event::GuestMode(
        Grant {
            invite: None,
            guest: "g1".into(),
            who: "Alex".into(),
            mode: Some(Mode::Auto),
            lasting: Some(Duration::from_secs(10 * 60)),
        },
        None,
    );
    link.on_event(grant, &events_tx, &sink, &supervisor).await?;
    pass(Duration::from_secs(60)).await;
    assert!(next(&mut events).await.is_none(), "ended inside its time");
    crate::clock::tests::suspend(Duration::from_secs(60 * 60));
    let now = crate::clock::now();
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::ReadOnly);
    pass(2 * crate::clock::RECHECK).await;
    let Some(ended @ Event::GuestLeaseEnd { .. }) = next(&mut events).await else {
        anyhow::bail!("the guest's mode kept its awake time after the sleep");
    };
    link.on_event(ended, &events_tx, &sink, &supervisor).await?;
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::ReadOnly);
    Ok(())
}

/// A mode the person gave a guest for longer outlasts a share bypass
/// that runs out: the end goes back to the mode before the bypass and
/// takes nothing back, and the relay hears only the share's mode.
#[tokio::test]
async fn a_bypass_that_runs_out_keeps_guests_own_modes() -> anyhow::Result<()> {
    let (mut link, mut sent) = fake_link(Mode::ReadOnly).await?;
    let (surface, _asked, mut notes, _live) = crate::surface::tests::live_channel();
    let supervisor = Supervisor::new(vec![surface]);
    let (events_tx, mut events) = mpsc::channel(8);
    let sink = Sink::Inbox(crate::inbox::Inbox::default());

    tokio::time::pause();
    let grant = Event::GuestMode(
        Grant {
            invite: None,
            guest: "g1".into(),
            who: "Alex".into(),
            mode: Some(Mode::Auto),
            lasting: None,
        },
        None,
    );
    link.on_event(grant, &events_tx, &sink, &supervisor).await?;
    link.on_event(Event::SetMode(Mode::Bypass), &events_tx, &sink, &supervisor)
        .await?;
    pass(Duration::from_secs(10 * 60 + 1)).await;
    let Some(Event::LeaseEnd { lease }) = next(&mut events).await else {
        anyhow::bail!("the bypass never ended");
    };
    while notes.try_recv().is_ok() {}
    link.on_event(Event::LeaseEnd { lease }, &events_tx, &sink, &supervisor)
        .await?;
    tokio::time::resume();
    let now = crate::clock::now();
    assert_eq!(link.rights.share_mode(), Mode::ReadOnly);
    assert_eq!(link.rights.mode_of(Some(&alex()), now), Mode::Auto);
    assert_eq!(link.rights.mode_of(Some(&bo()), now), Mode::ReadOnly);
    let note = notes.recv().await.context("no note")?;
    assert_eq!(
        note.text,
        "bypass ended: guests are now in mode read-only, but for guests with a mode of their own"
    );
    let messages = sent_so_far(&mut link, &mut sent, &events_tx, &supervisor).await?;
    assert_eq!(
        messages,
        [
            HostMessage::GuestMode {
                guest: "g1".into(),
                mode: Some(Mode::Auto),
            },
            HostMessage::SetMode { mode: Mode::Bypass },
            HostMessage::SetMode {
                mode: Mode::ReadOnly
            },
        ]
    );
    Ok(())
}
