//! Drive the MCP consent pane over its private socket.
use super::*;
use crate::{pair::Pair, surface::Supervisor};

async fn receive(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
) -> anyhow::Result<ToApprover> {
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
        .await??
        .context("early EOF")?;
    Ok(serde_json::from_str(&line)?)
}

#[tokio::test]
async fn pairing_decline_and_timeout_close_the_pane_before_sharing() -> anyhow::Result<()> {
    for decline in [true, false] {
        let path = private_socket_path()?;
        let (events, _rx) = mpsc::channel(1);
        let mut pane = StartingPane::bind(path.clone(), None, events)?;
        let (read, mut write) = UnixStream::connect(&path).await?.into_split();
        let mut lines = BufReader::new(read).lines();
        (&mut pane.connected).await?;
        assert!(
            matches!(receive(&mut lines).await?, ToApprover::Hello { link } if link == "awaiting pairing consent")
        );
        let supervisor = Supervisor::new(vec![pane.surface.clone()]);
        let pair = Pair::new("Alice".into())?;
        let consent = pair.consent("agent", &supervisor);
        tokio::pin!(consent);
        assert!(futures_util::poll!(&mut consent).is_pending());
        let ToApprover::Question { id, .. } = receive(&mut lines).await? else {
            bail!("missing consent question");
        };
        if decline {
            reply(
                &mut write,
                &FromApprover::Answer {
                    id,
                    answer: Answer::Deny,
                },
            )
            .await?;
        } else {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(121)).await;
        }
        assert!(consent.await.is_err());
        if !decline {
            tokio::time::resume();
        }
        // Even with the supervisor still alive, failed startup closes the stream.
        drop(pane);
        tokio::time::timeout(Duration::from_secs(3), async {
            while lines.next_line().await?.is_some() {}
            anyhow::Ok(())
        })
        .await??;
        assert!(!path.exists());
        assert!(UnixStream::connect(&path).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn pairing_publishes_the_link_to_connected_and_new_panes() -> anyhow::Result<()> {
    let path = private_socket_path()?;
    let (events, _rx) = mpsc::channel(1);
    let pane = StartingPane::bind(path.clone(), None, events)?;
    let surface = pane.surface.clone();
    let connect = || async {
        let (read, write) = UnixStream::connect(&path).await?.into_split();
        anyhow::Ok((BufReader::new(read).lines(), write))
    };
    let (mut first, _first_writer) = connect().await?;
    assert!(
        matches!(receive(&mut first).await?, ToApprover::Hello { link } if link == "awaiting pairing consent")
    );
    pane.started("join here");
    assert!(
        matches!(receive(&mut first).await?, ToApprover::Hello { link } if link == "join here")
    );
    let (mut second, _second_writer) = connect().await?;
    assert!(
        matches!(receive(&mut second).await?, ToApprover::Hello { link } if link == "join here")
    );
    drop(surface);
    assert!(
        tokio::time::timeout(Duration::from_secs(3), second.next_line())
            .await??
            .is_none()
    );
    Ok(())
}
