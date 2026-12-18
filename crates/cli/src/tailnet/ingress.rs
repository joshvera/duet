use crate::tailnet::{
    client::{Transport, output},
    identity::{Status, tail_ip},
};
use std::{fmt, net::Ipv4Addr};

#[derive(Debug, PartialEq)]
pub(super) struct Host {
    ip: Ipv4Addr,
    interface: String,
    protection: Protection,
}

#[derive(Debug, PartialEq)]
enum Protection {
    Mac,
    DeviceRequired(&'static str),
    VerifiedFilter,
}

#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    Supported(Host),
    Verified(&'static str),
    Refused(&'static str),
}
use Verdict::{Refused, Verified};

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Supported(host) => {
                let interface = &host.interface;
                write!(f, "supported (")?;
                match host.protection {
                    Protection::Mac => write!(
                        f,
                        "IP_BOUND_IF for replies only via {interface}, check_interface on, IPv4 and IPv6 forwarding off"
                    )?,
                    Protection::DeviceRequired(reason) => {
                        write!(f, "SO_BINDTODEVICE {interface} required, {reason}")?
                    },
                    Protection::VerifiedFilter => write!(
                        f,
                        "SO_BINDTODEVICE {interface} preferred, ts-input spoof drop verified"
                    )?,
                }
                write!(f, ", per-connection reply-path check)")
            },
            Verified(reason) => write!(f, "verified ({reason})"),
            Refused(reason) => write!(f, "refused ({reason})"),
        }
    }
}

pub(super) async fn host(status: &Status, transport: &Transport) -> Verdict {
    if !status.tun {
        return Refused("userspace networking");
    }
    let prefs = transport.prefs().await.unwrap_or_default();
    if let Err(reason) = status.check_sources(&prefs) {
        return Refused(reason);
    }
    if cfg!(target_os = "linux") {
        let addresses = read(
            ip_command(),
            &["-j", "-4", "addr", "show", "dev", "tailscale0"],
        )
        .await;
        if !linux_owns(addresses.as_deref(), status.ip) {
            return Refused("cannot verify this node's IPv4 on tailscale0");
        }
        let rules = read("/usr/sbin/iptables", &["-S"]).await;
        return linux(status.ip, &prefs, rules.as_deref());
    }
    if cfg!(target_os = "macos") {
        let routes = read("/usr/sbin/netstat", &["-rn", "-f", "inet"])
            .await
            .unwrap_or_default();
        let Some(interface) = prefix_interface(&routes) else {
            return Refused("missing or ambiguous 100.64/10 utun route");
        };
        let info = read("/sbin/ifconfig", &[interface])
            .await
            .unwrap_or_default();
        let check = sysctl("net.inet.ip.check_interface").await;
        let v4 = sysctl("net.inet.ip.forwarding").await;
        let v6 = sysctl("net.inet6.ip6.forwarding").await;
        return mac_host(status.ip, &routes, &info, &check, &v4, &v6);
    }
    Refused("unsupported platform")
}

async fn sysctl(key: &str) -> String {
    read("/usr/sbin/sysctl", &["-n", key])
        .await
        .unwrap_or_default()
}

fn prefix_interface(routes: &str) -> Option<&str> {
    let mut matches = routes.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        matches!(fields.next()?, "100.64/10" | "100.64.0.0/10").then_some(fields)
    });
    let mut fields = matches.next()?;
    fields.next()?;
    let flags = fields.next()?;
    let name = fields.next()?;
    (matches.next().is_none() && flags.contains('U') && !flags.contains(['R', 'B']) && utun(name))
        .then_some(name)
}

fn mac_host(ip: Ipv4Addr, routes: &str, info: &str, check: &str, v4: &str, v6: &str) -> Verdict {
    let Some(interface) = prefix_interface(routes) else {
        return Refused("missing or ambiguous 100.64/10 utun route");
    };
    if !info.starts_with(&format!("{interface}:")) || !owns(info, ip) {
        return Refused("utun does not hold this node's IPv4");
    }
    // Off, macOS accepts packets for the utun address that arrive on
    // another interface (weak host), so a spoofed 100.x source could reach
    // the listener. Refuse rather than lean on the reply path alone.
    let protection = match check.trim() {
        "1" => Protection::Mac,
        "0" => return Refused("net.inet.ip.check_interface is off"),
        _ => return Refused("cannot verify net.inet.ip.check_interface"),
    };
    // XNU bypasses the IPv4 interface check when forwarding is enabled.
    match v4.trim() {
        "0" => {},
        "1" => return Refused("net.inet.ip.forwarding is on"),
        _ => return Refused("cannot verify net.inet.ip.forwarding"),
    }
    match v6.trim() {
        "0" => {},
        "1" => return Refused("net.inet6.ip6.forwarding is on"),
        _ => return Refused("cannot verify net.inet6.ip6.forwarding"),
    }
    Verdict::Supported(Host {
        ip,
        interface: interface.to_owned(),
        protection,
    })
}

fn ip_command() -> &'static str {
    if std::path::Path::new("/usr/sbin/ip").is_file() {
        "/usr/sbin/ip"
    } else {
        "/sbin/ip"
    }
}

fn linux_owns(json: Option<&str>, ip: Ipv4Addr) -> bool {
    #[derive(serde::Deserialize)]
    struct Device {
        ifname: String,
        addr_info: Vec<Address>,
    }
    #[derive(serde::Deserialize)]
    struct Address {
        local: Ipv4Addr,
    }
    matches!(json.and_then(|s| serde_json::from_str::<[Device;1]>(s).ok()),
        Some([dev]) if dev.ifname == "tailscale0" && dev.addr_info.iter().any(|addr| addr.local == ip))
}

async fn read(program: &str, args: &[&str]) -> Option<String> {
    String::from_utf8(output(program, args).await.ok()?).ok()
}

// preftype.NetfilterMode and util/linuxfw/iptables_runner.go (v1.106.6).
// Require an unconditional first jump. No unrecognized rule may precede
// the drop, even when an identical drop appears later in the chain.
fn linux(ip: Ipv4Addr, prefs: &[u8], rules: Option<&str>) -> Verdict {
    Verdict::Supported(Host {
        ip,
        interface: "tailscale0".into(),
        protection: filtering(ip, prefs, rules),
    })
}

fn filtering(ip: Ipv4Addr, prefs: &[u8], rules: Option<&str>) -> Protection {
    #[derive(serde::Deserialize)]
    struct Prefs {
        #[serde(rename = "NetfilterMode")]
        mode: u8,
    }
    match serde_json::from_slice::<Prefs>(prefs) {
        Ok(Prefs { mode: 2 }) => {},
        Ok(Prefs { mode: 1 }) => return Protection::DeviceRequired("netfilter nodivert"),
        Ok(Prefs { mode: 0 }) => return Protection::DeviceRequired("netfilter off"),
        _ => return Protection::DeviceRequired("netfilter unverified"),
    }
    let Some(rules) = rules else {
        return Protection::DeviceRequired("iptables unreadable");
    };
    if rules.lines().find(|line| line.starts_with("-A INPUT ")) != Some("-A INPUT -j ts-input") {
        return Protection::DeviceRequired("missing first INPUT jump to ts-input");
    }
    let local = format!("-s {ip}/32 -i lo -j ACCEPT");
    for rule in rules
        .lines()
        .filter_map(|line| line.strip_prefix("-A ts-input "))
    {
        match rule {
            "-s 100.64.0.0/10 ! -i tailscale0 -j DROP"
            | "! -i tailscale0 -s 100.64.0.0/10 -j DROP" => {
                return Protection::VerifiedFilter;
            },
            "-s 100.115.92.0/23 ! -i tailscale0 -j RETURN"
            | "! -i tailscale0 -s 100.115.92.0/23 -j RETURN"
            | "-i tailscale0 -j ACCEPT" => continue,
            _ if rule == local => continue,
            _ => break,
        }
    }
    Protection::DeviceRequired("missing or bypassable ts-input IPv4 drop")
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
        let route = read(ip_command(), &["-j", "-4", "route", "get", &address]).await;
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
    (interfaces.next().is_none() && utun(name)).then_some(name)
}

fn utun(name: &str) -> bool {
    name.strip_prefix("utun")
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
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

    const PREFS: &[u8] = include_bytes!("fixtures/prefs.json");

    fn router_status(router: &str) -> anyhow::Result<Status> {
        let status = include_str!("fixtures/status.json").replace(
            r#""Peer": {}"#,
            &format!(r#""Peer": {{"nodekey:test":{router}}}"#),
        );
        Ok(Status::parse(status.as_bytes())?)
    }

    #[test]
    fn exit_selection_refuses_even_without_accept_routes() -> anyhow::Result<()> {
        let status = router_status(include_str!("fixtures/router.json"))?;
        for prefs in [
            r#"{"RouteAll":false,"ExitNodeID":"nExit"}"#,
            r#"{"RouteAll":false,"ExitNodeIP":"100.64.1.3"}"#,
            r#"{"RouteAll":true,"AutoExitNode":"any"}"#,
        ] {
            assert!(status.check_sources(prefs.as_bytes()).is_err(), "{prefs}");
        }
        let status = include_str!("fixtures/status.json").replace(
            r#""Peer": {}"#,
            r#""Peer": {}, "ExitNodeStatus":{"ID":"nExit","Online":false}"#,
        );
        assert!(
            Status::parse(status.as_bytes())?
                .check_sources(PREFS)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_accepted_overlapping_subnets_expand_sources() -> anyhow::Result<()> {
        let router = include_str!("fixtures/router.json");
        let status = router_status(router)?;
        assert!(status.check_sources(PREFS).is_ok());
        for prefix in [
            "100.0.0.0/8",
            "100.64.0.0/10",
            "100.127.255.255/32",
            "fd7a:115c::/32",
            "fd7a:115c:a1e0::4/128",
            "bad",
            "100.64.0.0/33",
        ] {
            for field in ["PrimaryRoutes", "AllowedIPs"] {
                let peer = router.replace(
                    &format!(r#""{field}": ["#),
                    &format!(r#""{field}": ["{prefix}", "#),
                );
                let status = router_status(&peer)?;
                assert!(status.check_sources(PREFS).is_err(), "{field} {prefix}");
                assert!(status.check_sources(br#"{"RouteAll":false}"#).is_ok());
            }
        }
        for prefs in ["", "{}", "null"] {
            assert!(status.check_sources(prefs.as_bytes()).is_err());
        }
        Ok(())
    }

    const RULES: &str = include_str!("fixtures/iptables.txt");
    const ON: &[u8] = br#"{"NetfilterMode":2}"#;
    const LOCAL: Ipv4Addr = Ipv4Addr::new(100, 64, 1, 2);

    #[test]
    fn requires_on_and_a_reachable_drop() {
        assert_eq!(
            filtering(LOCAL, ON, Some(RULES)),
            Protection::VerifiedFilter
        );
        for prefs in [
            br#"{"NetfilterMode":0}"#,
            br#"{"NetfilterMode":1}"#,
            br#"{"NetfilterMode":9}"#,
        ] {
            assert_ne!(
                filtering(LOCAL, prefs, Some(RULES)),
                Protection::VerifiedFilter
            );
            assert!(matches!(
                linux(LOCAL, prefs, Some(RULES)),
                Verdict::Supported(_)
            ))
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
            assert_ne!(
                filtering(LOCAL, ON, Some(&rules)),
                Protection::VerifiedFilter
            )
        }
    }

    #[test]
    fn unreadable_rules_require_device_binding() {
        assert!(
            linux(LOCAL, ON, None)
                .to_string()
                .contains("SO_BINDTODEVICE tailscale0 required")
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

    const ROUTES: &str = "100.64/10 100.64.1.2 UGSc utun9";
    const INFO: &str = "utun9: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1280\n inet 100.64.1.2 --> 100.64.1.2";

    #[test]
    fn forwarding_must_be_verifiably_disabled() {
        for value in ["1", "", "2", "0 1"] {
            for (v4, v6, key) in [
                (value, "0", "net.inet.ip.forwarding"),
                ("0", value, "net.inet6.ip6.forwarding"),
            ] {
                let verdict = mac_host(LOCAL, ROUTES, INFO, "1", v4, v6);
                assert!(
                    matches!(verdict, Refused(reason) if reason.contains(key)),
                    "{key}={value}: {verdict}"
                );
            }
        }
    }

    #[test]
    fn mac_host_supports_owned_prefix() {
        let report = mac_host(LOCAL, ROUTES, INFO, "1\n", "0", "0").to_string();
        assert!(
            report.contains("IP_BOUND_IF for replies only via utun9"),
            "{report}"
        );
        assert!(report.contains("check_interface on"), "{report}");
        assert!(
            report.contains("per-connection reply-path check"),
            "{report}"
        );
    }

    #[test]
    fn mac_host_refuses_when_check_interface_is_off() {
        let report = mac_host(LOCAL, ROUTES, INFO, "0", "0", "0").to_string();
        assert!(report.contains("check_interface is off"), "{report}");
        assert!(matches!(
            mac_host(LOCAL, ROUTES, INFO, "0", "0", "0"),
            Refused(_)
        ));
    }

    #[test]
    fn requires_prefix_owner_and_known_sysctl() {
        for routes in [
            "",
            "default link#4 UGSc utun9",
            "100.64/10 link#4 UGSc en0",
            "100.64/10 link#4 UBR utun9",
            &format!("{ROUTES}\n{ROUTES}"),
        ] {
            assert!(matches!(
                mac_host(LOCAL, routes, INFO, "1", "0", "0"),
                Refused(_)
            ));
        }
        for info in [
            "",
            &INFO.replace("utun9", "utun8"),
            &INFO.replace("1.2", "1.3"),
        ] {
            assert!(matches!(
                mac_host(LOCAL, ROUTES, info, "1", "0", "0"),
                Refused(_)
            ));
        }
        for check in ["", "2", "1 0"] {
            assert!(matches!(
                mac_host(LOCAL, ROUTES, INFO, check, "0", "0"),
                Refused(_)
            ));
        }
        let dev = r#"[{"ifname":"tailscale0","addr_info":[{"local":"100.64.1.2"}]}]"#;
        assert!(linux_owns(Some(dev), LOCAL));
        assert!(!linux_owns(Some(&dev.replace("tailscale0", "eth0")), LOCAL));
        assert!(!linux_owns(Some(&dev.replace("1.2", "1.3")), LOCAL));
        assert!(!linux_owns(None, LOCAL));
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

// Entry points for the future listener.
#[allow(dead_code)]
pub(super) mod admission;
#[allow(dead_code)]
pub(super) mod binding;
