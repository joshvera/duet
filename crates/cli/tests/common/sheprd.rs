use std::net::SocketAddr;
use tokio::net::TcpListener;

/// A relay with QUIC and HTTP on loopback; its endpoint.
pub(crate) async fn relay() -> anyhow::Result<String> {
    let (quic, info) = sheprd_relay::bind_quic("127.0.0.1:0".parse()?, None, None)?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let http = tcp.local_addr()?;
    let options = sheprd_relay::Options {
        metrics: None,
        public_host: Some(http.to_string()),
        ..sheprd_relay::Options::default()
    };
    let (router, hub) = sheprd_relay::app(&options, Some(info))?;
    tokio::spawn(sheprd_relay::quic::run(quic, hub));
    tokio::spawn(async move {
        axum::serve(
            tcp,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    Ok(format!("http://{http}"))
}
