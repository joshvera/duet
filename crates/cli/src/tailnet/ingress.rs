use crate::tailnet::{
    client::{Transport, output},
    identity::{Status, tail_ip},
};
use std::{fmt, net::Ipv4Addr};

#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    Verified(&'static str),
    Refused(&'static str),
}
use Verdict::{Refused, Verified};

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Verified(reason) => write!(f, "verified ({reason})"),
            Refused(reason) => write!(f, "refused ({reason})"),
        }
    }
}

pub(super) async fn host(status: &Status, transport: &Transport) -> Verdict {
    if !status.tun {
        return Refused("userspace networking");
    }
    if cfg!(target_os = "linux") {
        if matches!(transport, Transport::Cli) {
            return Refused("cannot verify netfilter preferences via CLI fallback");
        }
        let Ok(prefs) = transport.prefs().await else {
            return Refused("cannot read netfilter preferences");
        };
        let rules = read("/usr/sbin/iptables", &["-S"]).await;
        return linux(status.ip, &prefs, rules.as_deref());
    }
    Refused("outbound routes cannot prove tunnel-only IPv4 ingress")
}

async fn read(program: &str, args: &[&str]) -> Option<String> {
    String::from_utf8(output(program, args).await.ok()?).ok()
}

// preftype.NetfilterMode and util/linuxfw/iptables_runner.go (v1.106.6).
// Require an unconditional first jump. No unrecognized rule may precede
// the drop, even when an identical drop appears later in the chain.
fn linux(ip: Ipv4Addr, prefs: &[u8], rules: Option<&str>) -> Verdict {
    #[derive(serde::Deserialize)]
    struct Prefs {
        #[serde(rename = "NetfilterMode")]
        mode: u8,
    }
    match serde_json::from_slice::<Prefs>(prefs) {
        Ok(Prefs { mode: 2 }) => {},
        Ok(Prefs { mode: 1 }) => return Refused("netfilter nodivert"),
        Ok(Prefs { mode: 0 }) => return Refused("netfilter off"),
        _ => return Refused("unknown netfilter mode"),
    }
    let Some(rules) = rules else {
        return Refused("cannot inspect iptables, run as root to verify ingress");
    };
    if rules.lines().find(|line| line.starts_with("-A INPUT ")) != Some("-A INPUT -j ts-input") {
        return Refused("missing first INPUT jump to ts-input");
    }
    let local = format!("-s {ip}/32 -i lo -j ACCEPT");
    for rule in rules
        .lines()
        .filter_map(|line| line.strip_prefix("-A ts-input "))
    {
        match rule {
            "-s 100.64.0.0/10 ! -i tailscale0 -j DROP"
            | "! -i tailscale0 -s 100.64.0.0/10 -j DROP" => {
                return Verified(
                    "netfilter on, INPUT jumps to ts-input with IPv4 spoof protection",
                );
            },
            "-s 100.115.92.0/23 ! -i tailscale0 -j RETURN"
            | "! -i tailscale0 -s 100.115.92.0/23 -j RETURN"
            | "-i tailscale0 -j ACCEPT" => continue,
            _ if rule == local => continue,
            _ => break,
        }
    }
    Refused("missing or bypassable ts-input IPv4 drop")
}

pub(super) async fn guest(status: &Status, ip: Ipv4Addr) -> Verdict {
    if !status.tun {
        return Refused("userspace networking");
    }
    if !tail_ip(ip) || ip == status.ip {
        return Refused("expected a remote Tailscale IPv4 address");
    }
    let address = ip.to_string();
    if cfg!(target_os = "linux") {
        let program = if std::path::Path::new("/usr/sbin/ip").is_file() {
            "/usr/sbin/ip"
        } else {
            "/sbin/ip"
        };
        let route = read(program, &["-j", "-4", "route", "get", &address]).await;
        return linux_route(route.as_deref(), ip, status.ip);
    }
    if cfg!(target_os = "macos")
        && let Some(route) = read("/sbin/route", &["-n", "get", &address]).await
        && let Some(interface) = tunnel(&route)
        && let Some(info) = read("/sbin/ifconfig", &[interface]).await
        && owns(&info, status.ip)
    {
        return Verified("route uses the utun holding this node's address");
    }
    Refused("cannot verify route through this node's tunnel")
}

fn linux_route(route: Option<&str>, ip: Ipv4Addr, local: Ipv4Addr) -> Verdict {
    #[derive(serde::Deserialize)]
    struct Route {
        dst: Ipv4Addr,
        dev: String,
        prefsrc: Ipv4Addr,
    }
    if let Some(json) = route
        && let Ok([route]) = serde_json::from_str::<[Route; 1]>(json)
        && route.dst == ip
        && route.dev == "tailscale0"
        && route.prefsrc == local
    {
        return Verified("route uses tailscale0 and this node's address");
    }
    Refused("cannot verify route via tailscale0")
}

fn tunnel(route: &str) -> Option<&str> {
    let mut interfaces = route
        .lines()
        .filter_map(|line| line.trim().strip_prefix("interface:").map(str::trim));
    let name = interfaces.next()?;
    let index = name.strip_prefix("utun")?;
    (interfaces.next().is_none() && !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        .then_some(name)
}

fn owns(info: &str, ip: Ipv4Addr) -> bool {
    info.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some("inet") && fields.next().and_then(|s| s.parse().ok()) == Some(ip)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &str = include_str!("fixtures/iptables.txt");
    const ON: &[u8] = br#"{"NetfilterMode":2}"#;
    const LOCAL: Ipv4Addr = Ipv4Addr::new(100, 64, 1, 2);

    #[test]
    fn requires_on_and_a_reachable_drop() {
        assert!(matches!(linux(LOCAL, ON, Some(RULES)), Verified(_)));
        for prefs in [
            br#"{"NetfilterMode":0}"#,
            br#"{"NetfilterMode":1}"#,
            br#"{"NetfilterMode":9}"#,
        ] {
            assert!(matches!(linux(LOCAL, prefs, Some(RULES)), Refused(_)))
        }
        for rules in [
            RULES.replace(
                "-A ts-input -s 100.64.0.0",
                "-A ts-input -p udp -m udp --dport 41641 -j ACCEPT\n-A ts-input -s 100.64.0.0",
            ),
            RULES.replace("DROP", "RETURN"),
            RULES.replace("INPUT", "FORWARD"),
            format!("-A INPUT -j ACCEPT\n{RULES}"),
            RULES.replace("100.115.92.0/23", "100.64.0.0/10"),
        ] {
            assert!(matches!(linux(LOCAL, ON, Some(&rules)), Refused(_)))
        }
    }

    #[test]
    fn unreadable_rules_explain_required_privileges() {
        assert!(
            linux(LOCAL, ON, None)
                .to_string()
                .contains("run as root to verify ingress")
        )
    }

    #[tokio::test]
    async fn userspace_refuses_both_directions() -> anyhow::Result<()> {
        let mut status = Status::parse(include_bytes!("fixtures/status.json"))?;
        status.tun = false;
        assert_eq!(
            host(&status, &Transport::Cli).await,
            Refused("userspace networking")
        );
        assert_eq!(
            guest(&status, Ipv4Addr::new(100, 64, 1, 3)).await,
            Refused("userspace networking")
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn mac_tunnel_does_not_prove_ingress() -> anyhow::Result<()> {
        let status = Status::parse(include_bytes!("fixtures/status.json"))?;
        assert!(status.tun);
        assert!(matches!(host(&status, &Transport::Cli).await, Refused(_)));
        Ok(())
    }

    #[test]
    fn guest_route_must_match_interface_and_local_address() {
        let dest = Ipv4Addr::new(100, 64, 1, 3);
        let route = r#"[{"dst":"100.64.1.3","dev":"tailscale0","prefsrc":"100.64.1.2"}]"#;
        assert!(matches!(linux_route(Some(route), dest, LOCAL), Verified(_)));
        assert!(matches!(
            linux_route(Some(&route.replace("tailscale0", "eth0")), dest, LOCAL),
            Refused(_)
        ));
        assert!(matches!(linux_route(Some(route), dest, dest), Refused(_)));
        assert_eq!(tunnel("  interface: utun9"), Some("utun9"));
        assert_eq!(tunnel("  interface: en0"), None);
        assert!(owns(" inet 100.64.1.2 --> 100.64.1.2", LOCAL));
        assert!(!owns(" inet 100.64.1.3 --> 100.64.1.2", LOCAL));
    }
}
