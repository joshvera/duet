use crate::tailnet::{
    client::{Error, Transport},
    identity::{Node, StableNodeId, Status, tail_ip},
    ingress::{Host, Verdict, host, ip_command, read, tunnel},
};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

#[derive(Debug, PartialEq)]
pub(in crate::tailnet) enum Refusal {
    HostChanged,
    RequiresIpv4,
    Loopback,
    SelfNode,
    OutsideTailnet,
    ReplyPath,
    Whois,
    InviteMismatch,
}

impl Host {
    /// Supply kernel endpoints from the accepted IPv4 TCP stream. The returned
    /// identity still needs invite verification before any access is granted.
    pub(in crate::tailnet) async fn admit(
        &self,
        status: &Status,
        transport: &Transport,
        local: SocketAddr,
        peer: SocketAddr,
        expected: Option<&StableNodeId>,
    ) -> Result<Node, Refusal> {
        // Keep the kernel address family. Never canonicalize mapped peers.
        let (SocketAddr::V4(local), SocketAddr::V4(peer)) = (local, peer) else {
            return Err(Refusal::RequiresIpv4);
        };
        if *local.ip() != self.ip {
            return Err(Refusal::HostChanged);
        }
        self.check(
            status,
            peer,
            expected,
            async {
                // Refresh source policy.
                matches!(host(status, transport).await, Verdict::Supported(current) if current == *self)
                    && self.reply_path(local, peer).await
            },
            transport.whois(status, SocketAddr::V4(peer)),
        )
        .await
    }

    // Futures are lazy: never start a probe for an ineligible address, or
    // send a whois request until the route check has succeeded.
    async fn check(
        &self,
        status: &Status,
        peer: SocketAddrV4,
        expected: Option<&StableNodeId>,
        route: impl Future<Output = bool>,
        whois: impl Future<Output = Result<Node, Error>>,
    ) -> Result<Node, Refusal> {
        if !status.tun || status.ip != self.ip {
            return Err(Refusal::HostChanged);
        }
        let ip = *peer.ip();
        if ip.is_loopback() {
            return Err(Refusal::Loopback);
        }
        if ip == self.ip {
            return Err(Refusal::SelfNode);
        }
        if !tail_ip(ip) {
            return Err(Refusal::OutsideTailnet);
        }
        if !route.await {
            return Err(Refusal::ReplyPath);
        }
        let node = whois.await.map_err(|_| Refusal::Whois)?;
        if status.local.same_node(&node) {
            return Err(Refusal::SelfNode);
        }
        if expected.is_some_and(|id| id != node.stable_id()) {
            return Err(Refusal::InviteMismatch);
        }
        Ok(node)
    }

    async fn reply_path(&self, local: SocketAddrV4, peer: SocketAddrV4) -> bool {
        let ip = *peer.ip();
        if cfg!(target_os = "macos") {
            return read("/sbin/route", &["-n", "get", &ip.to_string()])
                .await
                .is_some_and(|s| self.mac_reply(&s, ip));
        }
        if cfg!(target_os = "linux") {
            // Include source and ports for policy routing. Don't force an oif.
            return read(
                ip_command(),
                &[
                    "-j",
                    "-4",
                    "route",
                    "get",
                    &ip.to_string(),
                    "from",
                    &self.ip.to_string(),
                    "ipproto",
                    "tcp",
                    "sport",
                    &local.port().to_string(),
                    "dport",
                    &peer.port().to_string(),
                ],
            )
            .await
            .is_some_and(|s| self.linux_reply(&s, ip));
        }
        false
    }

    fn mac_reply(&self, route: &str, peer: Ipv4Addr) -> bool {
        let mut destinations = route
            .lines()
            .filter_map(|line| line.trim().strip_prefix("route to:"));
        let mut flags = route
            .lines()
            .filter_map(|line| line.trim().strip_prefix("flags:"));
        let Some(values) = flags
            .next()
            .and_then(|s| s.trim().strip_prefix('<')?.strip_suffix('>'))
        else {
            return false;
        };
        tunnel(route) == Some(self.interface.as_str())
            && destinations.next().and_then(|s| s.trim().parse().ok()) == Some(peer)
            && destinations.next().is_none()
            && flags.next().is_none()
            && values.split(',').any(|flag| flag == "UP")
            && !values
                .split(',')
                .any(|flag| matches!(flag, "REJECT" | "BLACKHOLE" | "LOCAL"))
    }

    fn linux_reply(&self, route: &str, peer: Ipv4Addr) -> bool {
        #[derive(serde::Deserialize)]
        struct Route {
            dst: Ipv4Addr,
            from: Ipv4Addr,
            dev: String,
            #[serde(rename = "type")]
            kind: Option<String>,
        }
        let Ok([reply]) = serde_json::from_str::<[Route; 1]>(route) else {
            return false;
        };
        reply.dst == peer
            && reply.from == self.ip
            && reply.dev == self.interface
            && matches!(reply.kind.as_deref(), None | Some("unicast"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    const PEER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(100, 64, 1, 3), 1234);
    const WHOIS: &str = include_str!("../fixtures/whois.json");
    const ROUTE: &str = "route to: 100.64.1.3\n  interface: utun9\n flags: <UP,HOST,DONE>";
    const LINUX: &str = r#"[{"dst":"100.64.1.3","from":"100.64.1.2","dev":"tailscale0"}]"#;

    fn fixture() -> anyhow::Result<(Status, Host)> {
        let status = Status::parse(include_bytes!("../fixtures/status.json"))?;
        let host = Host {
            ip: status.ip,
            interface: "utun9".into(),
        };
        Ok((status, host))
    }

    fn remote() -> String {
        WHOIS
            .replace("100.64.1.2", "100.64.1.3")
            .replace("nTestLaptopCNTRL", "nRemoteCNTRL")
    }

    #[tokio::test]
    async fn reject_local_reserved_and_non_tail_peers_before_probes() -> anyhow::Result<()> {
        let (mut status, host) = fixture()?;
        for (ip, reason) in [
            (Ipv4Addr::new(127, 1, 2, 3), Refusal::Loopback),
            (status.ip, Refusal::SelfNode),
            (Ipv4Addr::new(100, 63, 255, 255), Refusal::OutsideTailnet),
            (Ipv4Addr::new(100, 128, 0, 0), Refusal::OutsideTailnet),
            (Ipv4Addr::new(100, 115, 92, 0), Refusal::OutsideTailnet),
            (Ipv4Addr::new(100, 115, 93, 255), Refusal::OutsideTailnet),
        ] {
            let result = host
                .check(
                    &status,
                    SocketAddrV4::new(ip, 1),
                    None,
                    async { panic!("route probe for rejected peer {ip}") },
                    async { panic!("whois before route verification") },
                )
                .await;
            assert_eq!(result.as_ref().err(), Some(&reason), "{ip}");
            let refused = host
                .admit(
                    &status,
                    &Transport::Unix("/dev/null/missing".into()),
                    (status.ip, 443).into(),
                    (ip, 1).into(),
                    None,
                )
                .await;
            assert_eq!(refused.err(), Some(reason), "{ip}");
        }
        assert_eq!(
            host.admit(
                &status,
                &Transport::Unix("/dev/null/missing".into()),
                PEER.into(),
                PEER.into(),
                None
            )
            .await
            .err(),
            Some(Refusal::HostChanged)
        );
        status.tun = false;
        assert_eq!(
            host.check(&status, PEER, None, ready(true), async {
                panic!("whois before route verification")
            })
            .await
            .err(),
            Some(Refusal::HostChanged)
        );
        Ok(())
    }

    #[tokio::test]
    async fn both_kernel_endpoints_must_be_af_inet() -> anyhow::Result<()> {
        let (status, host) = fixture()?;
        let local = SocketAddr::from((status.ip, 443));
        for ip in [
            "::ffff:100.64.1.2",
            "::ffff:100.64.1.3",
            "64:ff9b::6440:103",
            "fd7a:115c:a1e0:b1a::6440:103",
            "fd7a:115c:a1e0::3",
        ] {
            let v6 = SocketAddr::new(ip.parse()?, 1234);
            for (listener, peer) in [(v6, PEER.into()), (local, v6)] {
                assert_eq!(
                    host.admit(
                        &status,
                        &Transport::Unix("/dev/null/missing".into()),
                        listener,
                        peer,
                        None
                    )
                    .await
                    .err(),
                    Some(Refusal::RequiresIpv4)
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn route_failure_precedes_whois() -> anyhow::Result<()> {
        let (status, host) = fixture()?;
        assert_eq!(
            host.check(&status, PEER, None, ready(false), async {
                panic!("whois before route verification")
            })
            .await
            .err(),
            Some(Refusal::ReplyPath)
        );
        Ok(())
    }

    #[test]
    fn reply_requires_exact_peer_and_device() -> anyhow::Result<()> {
        let (_, mut host) = fixture()?;
        let ip = *PEER.ip();
        assert!(host.mac_reply(ROUTE, ip));
        for bad in [
            String::new(),
            ROUTE.replace("utun9", "en0"),
            ROUTE.replace("utun9", "utun8"),
            ROUTE.replace("1.3", "1.4"),
            ROUTE.replace("UP", "UP,REJECT"),
            format!("{ROUTE}\ninterface: utun9"),
        ] {
            assert!(!host.mac_reply(&bad, ip));
        }
        host.interface = "tailscale0".into();
        assert!(host.linux_reply(LINUX, ip));
        for bad in [
            String::new(),
            LINUX.replace("tailscale0", "eth0"),
            LINUX.replace("1.3", "1.4"),
            LINUX.replace("1.2", "1.4"),
            LINUX.replace("{", r#"{"type":"local","#),
            format!(
                "[{},{}]",
                &LINUX[1..LINUX.len() - 1],
                &LINUX[1..LINUX.len() - 1]
            ),
        ] {
            assert!(!host.linux_reply(&bad, ip));
        }
        Ok(())
    }

    #[tokio::test]
    async fn invite_requires_the_expected_stable_id() -> anyhow::Result<()> {
        let (status, host) = fixture()?;
        let expected = status.whois(PEER.into(), remote().as_bytes())?;
        for (id, allowed) in [("nRemoteCNTRL", true), ("nOtherCNTRL", false)] {
            let answer = remote().replace("nRemoteCNTRL", id);
            let peer = status.whois(PEER.into(), answer.as_bytes())?;
            let result = host
                .check(
                    &status,
                    PEER,
                    Some(expected.stable_id()),
                    ready(true),
                    ready(Ok(peer)),
                )
                .await;
            assert_eq!(result.is_ok(), allowed, "{id}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn require_valid_remote_identity() -> anyhow::Result<()> {
        let (status, host) = fixture()?;
        let lookup = |json: &str| {
            ready(
                status
                    .whois(SocketAddr::V4(PEER), json.as_bytes())
                    .map_err(Error::from),
            )
        };
        for answer in [
            lookup(WHOIS),
            lookup("{}"),
            lookup(&remote().replace("example.ts.net", "foreign.ts.net")),
            ready(Err(Error::Timeout)),
        ] {
            assert_eq!(
                host.check(&status, PEER, None, ready(true), answer)
                    .await
                    .err(),
                Some(Refusal::Whois)
            );
        }
        let alias = WHOIS
            .replace("100.64.1.2", "100.64.1.3")
            .replace("Alice", "alice");
        assert_eq!(
            host.check(&status, PEER, None, ready(true), lookup(&alias))
                .await
                .err(),
            Some(Refusal::SelfNode)
        );
        let node = host
            .check(
                &status,
                PEER,
                None,
                ready(host.mac_reply(ROUTE, *PEER.ip())),
                lookup(&remote()),
            )
            .await
            .map_err(|reason| anyhow::anyhow!("remote peer refused: {reason:?}"))?;
        assert_eq!(node.display(), "renamed.example.ts.net.");
        Ok(())
    }
}
