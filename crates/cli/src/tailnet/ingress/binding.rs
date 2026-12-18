#[cfg(any(target_os = "macos", test))]
use std::num::NonZeroU32;
use std::{io, net::SocketAddrV4};

use crate::tailnet::{identity::tail_ip, ingress::Host};
use socket2::{Domain, Protocol, Socket, Type};

#[derive(Debug, PartialEq)]
pub(in crate::tailnet) enum Binding {
    #[cfg(any(target_os = "macos", test))]
    ReplyScope,
    #[cfg(any(target_os = "linux", test))]
    Device,
    #[cfg(any(target_os = "linux", test))]
    VerifiedNetfilter,
}

impl Host {
    fn address(&self, port: u16) -> io::Result<SocketAddrV4> {
        if !tail_ip(self.ip) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(SocketAddrV4::new(self.ip, port))
    }

    /// Bind only. The caller retains the binding result and this Host for admission.
    pub(in crate::tailnet) async fn bind_tcp(&self, port: u16) -> io::Result<(Socket, Binding)> {
        let address = self.address(port)?;
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        let binding = self.bind_interface(&socket).await?;
        socket.bind(&address.into())?;
        Ok((socket, binding))
    }

    #[cfg(target_os = "macos")]
    async fn bind_interface(&self, socket: &Socket) -> io::Result<Binding> {
        // A utun suffix is not an interface index. Resolve the kernel's link row.
        let table = crate::tailnet::ingress::read("/usr/sbin/netstat", &["-in"]).await;
        let device = table
            .as_deref()
            .and_then(|rows| index(rows, &self.interface))
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        // IP_BOUND_IF scopes outbound replies. XNU can still deliver packets
        // arriving on another interface, so give it no ingress credit.
        socket.bind_device_by_index_v4(Some(device))?;
        Ok(Binding::ReplyScope)
    }

    #[cfg(target_os = "linux")]
    async fn bind_interface(&self, socket: &Socket) -> io::Result<Binding> {
        // Linux >= 5.7 permits an unprivileged initial SO_BINDTODEVICE.
        linux_binding(socket.bind_device(Some(b"tailscale0")), &self.protection)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    async fn bind_interface(&self, _socket: &Socket) -> io::Result<Binding> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(any(target_os = "macos", test))]
fn index(table: &str, name: &str) -> Option<NonZeroU32> {
    let mut links = table.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != name {
            return None;
        }
        fields.nth(1)?.strip_prefix("<Link#")
    });
    let id = links.next()?.strip_suffix('>')?.parse().ok()?;
    links.next().is_none().then_some(id)
}

#[cfg(any(target_os = "linux", test))]
fn linux_binding(
    result: io::Result<()>,
    protection: &crate::tailnet::ingress::Protection,
) -> io::Result<Binding> {
    match result {
        Ok(()) => Ok(Binding::Device),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && matches!(
                    protection,
                    crate::tailnet::ingress::Protection::VerifiedFilter
                ) =>
        {
            Ok(Binding::VerifiedNetfilter)
        },
        Err(err) => Err(err),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn exact_local_address_only() -> io::Result<()> {
        let ip = Ipv4Addr::new(100, 64, 1, 2);
        let mut host = Host {
            ip,
            interface: "utun9".into(),
            protection: crate::tailnet::ingress::Protection::Mac,
        };
        assert_eq!(host.address(443)?, SocketAddrV4::new(ip, 443));
        for invalid in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(192, 168, 1, 2),
            Ipv4Addr::new(100, 115, 92, 1),
        ] {
            host.ip = invalid;
            assert!(host.address(443).is_err());
        }
        Ok(())
    }

    #[test]
    fn mac_uses_link_index_not_utun_suffix() {
        let table = "en0 1500 <Link#4>\nutun9 1280 <Link#23>\nutun9 1280 100.64.1.2";
        assert_eq!(index(table, "utun9"), NonZeroU32::new(23));
        for bad in [
            "utun9 1280 <Link#0>",
            "utun90 1280 <Link#23>",
            "utun9 1280 <Link#x>",
            &format!("{table}\nutun9 1280 <Link#24>"),
        ] {
            assert_eq!(index(bad, "utun9"), None);
        }
    }

    #[test]
    fn linux_requires_ingress_protection() -> io::Result<()> {
        use crate::tailnet::ingress::{Protection, filtering};
        let denied = || Err(io::ErrorKind::PermissionDenied.into());
        let rules = include_str!("../fixtures/iptables.txt");
        let on = include_bytes!("../fixtures/prefs.json");
        let ip = Ipv4Addr::new(100, 64, 1, 2);
        for unverified in [
            filtering(ip, on, None),
            filtering(ip, b"{}", Some(rules)),
            filtering(ip, on, Some("-A INPUT -j ACCEPT")),
        ] {
            assert_eq!(linux_binding(Ok(()), &unverified)?, Binding::Device);
            assert!(linux_binding(denied(), &unverified).is_err());
        }
        let verified = filtering(ip, on, Some(rules));
        assert_eq!(
            linux_binding(denied(), &verified)?,
            Binding::VerifiedNetfilter
        );
        assert_eq!(linux_binding(Ok(()), &verified)?, Binding::Device);
        assert!(
            linux_binding(
                Err(io::ErrorKind::NotFound.into()),
                &Protection::VerifiedFilter
            )
            .is_err()
        );
        Ok(())
    }
}
