//! Tailscale diagnostics and checked TCP endpoints.
mod client;
mod identity;
mod ingress;
#[cfg(target_os = "macos")]
mod mac;
pub(crate) mod tcp;

use std::net::Ipv4Addr;

pub(crate) async fn report(host: Option<Ipv4Addr>) {
    let (transport, status) = match local_status().await {
        Ok(result) => result,
        Err(err) => {
            println!("tailscaled  unverified ({err})");
            println!("  whois skipped, ingress refused (no valid LocalAPI status)");
            if host.is_some() {
                println!("  guest route refused (no valid LocalAPI status)")
            }
            if std::env::var_os("DUET_TAILSCALE_SOCKET").is_none() {
                cli_diagnostic().await;
            }
            return;
        },
    };
    let label = transport.label();
    println!("tailscaled  found ({label})");
    println!("  node {} ({})", status.local.display(), status.ip);
    match transport.whois(&status, (status.ip, 1).into()).await {
        Ok(node) if status.local.same_identity(&node) => println!("  whois OK (self)"),
        Ok(_) => println!("  whois failed (self identity mismatch)"),
        Err(err) => println!("  whois failed ({err})"),
    }
    println!(
        "  tailnet route: {}",
        ingress::host(&status, &transport).await
    );
    if let Some(ip) = host {
        println!(
            "  guest route to {ip} {}",
            ingress::guest(&status, ip).await
        )
    }
}

async fn local_status() -> Result<(client::Transport, identity::Status), String> {
    let transport = client::Transport::discover()
        .await
        .map_err(|err| err.to_string())?;
    let status = transport
        .status()
        .await
        .map_err(|err| format!("{}: {err}", transport.label()))?;
    Ok((transport, status))
}

async fn cli_diagnostic() {
    let program = if cfg!(target_os = "macos") {
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
    } else {
        "/usr/bin/tailscale"
    };
    if let Ok(bytes) = client::output(program, &["status", "--json"]).await
        && let Ok(status) = identity::Status::parse(&bytes)
    {
        println!(
            "  CLI only (diagnostic): {} ({})",
            status.local.display(),
            status.ip
        );
    }
}
