//! Tailscale diagnostics and checked TCP endpoints.
mod client;
mod identity;
mod ingress;
#[cfg(target_os = "macos")]
mod mac;
pub(crate) mod tcp;

use std::net::Ipv4Addr;

pub(crate) async fn report(host: Option<Ipv4Addr>) {
    let transport = match client::Transport::discover().await {
        Ok(transport) => transport,
        Err(err) => {
            println!("tailscaled  unverified ({err}), ingress refused");
            return;
        },
    };
    let label = transport.label();
    let status = match transport.status().await {
        Ok(status) => status,
        Err(err) => {
            println!("tailscaled  unverified ({label}: {err})");
            println!("  node unknown, whois skipped, ingress refused (no valid status)");
            if host.is_some() {
                println!("  guest route refused (no valid status)")
            }
            return;
        },
    };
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
