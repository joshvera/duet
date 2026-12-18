//! Tailscale v1.106.6 ipn/prefs.go (Prefs) and ipn/ipnstate/ipnstate.go
//! (Status, PeerStatus). RouteAll controls subnets independently of exit choice.
use crate::tailnet::identity::Status;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Deserialize)]
struct Prefs {
    #[serde(rename = "RouteAll")]
    route_all: bool,
    #[serde(rename = "ExitNodeID", default)]
    id: String,
    #[serde(rename = "ExitNodeIP", default)]
    ip: String,
    #[serde(rename = "AutoExitNode", default)]
    auto: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct PeerRoutes {
    #[serde(rename = "ExitNode", default)]
    exit: bool,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<IpAddr>>,
    #[serde(rename = "PrimaryRoutes", default)]
    primary: Vec<String>,
    #[serde(rename = "AllowedIPs", default)]
    allowed: Vec<String>,
}

impl Status {
    pub(in crate::tailnet) fn check_sources(&self, bytes: &[u8]) -> Result<(), &'static str> {
        let prefs: Prefs =
            serde_json::from_slice(bytes).map_err(|_| "cannot verify routing preferences")?;
        let peers = self.peers.as_ref().ok_or("cannot verify peer routes")?;
        if self.exit
            || !prefs.id.is_empty()
            || !prefs.ip.is_empty()
            || !prefs.auto.is_empty()
            || peers.values().any(|p| p.exit)
        {
            return Err("exit node selected");
        }
        if prefs.route_all {
            for peer in peers.values() {
                // PrimaryRoutes excludes node addresses. AllowedIPs also covers
                // standby subnet routes and the peer's own host prefixes.
                for (routes, assigned) in [
                    (&peer.primary, &[][..]),
                    (&peer.allowed, peer.ips.as_deref().unwrap_or_default()),
                ] {
                    for route in routes {
                        if overlaps(route, assigned).ok_or("invalid peer route")? {
                            return Err("accepted subnet route overlaps Tailscale addresses");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn overlaps(route: &str, assigned: &[IpAddr]) -> Option<bool> {
    let (address, bits) = route.split_once('/')?;
    let ip = address.parse::<IpAddr>().ok()?;
    let bits = bits.parse::<u32>().ok()?;
    // Default routes are exit offers. Selection was checked separately.
    let (width, common, prefix) = match ip {
        IpAddr::V4(v4) => (
            32,
            (v4.to_bits() ^ Ipv4Addr::new(100, 64, 0, 0).to_bits()).leading_zeros(),
            10,
        ),
        IpAddr::V6(v6) => (
            128,
            (v6.to_bits() ^ Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0).to_bits())
                .leading_zeros(),
            48,
        ),
    };
    if bits > width {
        return None;
    }
    Some(bits != 0 && !(bits == width && assigned.contains(&ip)) && common >= bits.min(prefix))
}
