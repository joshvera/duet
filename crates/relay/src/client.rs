//! Who is calling: the client address that limits and the audit log use.

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, FromRef, FromRequestParts},
    http::{HeaderMap, StatusCode, request::Parts},
};

use crate::{AppState, limits::IpKey};

/// The calling client's address.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Client {
    pub(crate) ip: IpAddr,
}

impl Client {
    /// A guest that reached the host through an end-to-end tunnel: the
    /// host never learns its address, only the relay does.
    pub(crate) const TUNNEL: Self = Self {
        ip: IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
    };

    /// How the audit log names where a guest came from.
    pub(crate) fn describe(self) -> String {
        if self.ip.is_unspecified() {
            "end-to-end tunnel".to_owned()
        } else {
            self.ip.to_string()
        }
    }

    pub(crate) fn key(self) -> IpKey {
        IpKey::of(self.ip)
    }
}

impl<S> FromRequestParts<S> for Client
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        // Without the peer address, limits cannot apply: refuse.
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip())
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let ip = state
            .config
            .client_ip_header
            .as_deref()
            .and_then(|name| from_header(&parts.headers, name))
            .unwrap_or(peer);
        Ok(Self { ip })
    }
}

/// The client address a trusted proxy put in `name`. For lists such as
/// `X-Forwarded-For`, the last entry is the one the nearest proxy added;
/// earlier entries come from the client and could be forged.
pub(crate) fn from_header(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    let value = headers.get_all(name).iter().next_back()?.to_str().ok()?;
    value.rsplit(',').next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn the_nearest_proxy_wins() {
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 203.0.113.9"),
        );
        assert_eq!(
            from_header(&headers, "x-forwarded-for"),
            "203.0.113.9".parse().ok()
        );
        headers.append("x-forwarded-for", HeaderValue::from_static("2001:db8::1"));
        assert_eq!(
            from_header(&headers, "x-forwarded-for"),
            "2001:db8::1".parse().ok()
        );
        headers.insert("fly-client-ip", HeaderValue::from_static("not an ip"));
        assert_eq!(from_header(&headers, "fly-client-ip"), None);
        assert_eq!(from_header(&headers, "x-real-ip"), None);
    }
}
