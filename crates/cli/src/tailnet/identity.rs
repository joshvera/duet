//! External JSON is untrusted. In particular Sharer may be zero when the
//! sharer owns the machine, so also require the local MagicDNS suffix.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, de};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error, PartialEq)]
pub(super) enum Invalid {
    #[error("invalid LocalAPI response")]
    Response,
    #[error("tailscaled is not running")]
    Stopped,
    #[error("shared or foreign node")]
    Shared,
    #[error("ambiguous node ownership")]
    Owner,
    #[error("node key expired")]
    Expired,
    #[error("address does not identify this node")]
    Address,
}

#[derive(Debug, PartialEq)]
pub(super) struct StableNodeId(String);
#[derive(Debug, PartialEq)]
pub(super) struct LoginName(String);
#[derive(Debug, PartialEq)]
pub(super) struct Tag(String);
#[derive(Debug)]
pub(super) struct DisplayName(String);

#[derive(Debug, PartialEq)]
enum Owner {
    User { id: u64, login: LoginName },
    Tagged(Vec<Tag>),
}

#[derive(Debug)]
pub(super) struct Node {
    id: StableNodeId,
    owner: Owner,
    name: DisplayName,
}

impl Node {
    pub(super) fn stable_id(&self) -> &StableNodeId {
        &self.id
    }
    pub(super) fn display(&self) -> &str {
        &self.name.0
    }
    pub(super) fn same_node(&self, other: &Self) -> bool {
        self.id == other.id
    }
    pub(super) fn same_identity(&self, other: &Self) -> bool {
        self.same_node(other) && self.owner == other.owner
    }
}

#[derive(Debug)]
pub(super) struct Status {
    pub(super) local: Node,
    pub(super) ip: Ipv4Addr,
    pub(super) tun: bool,
    suffix: String,
    exit: bool,
    peers: Option<BTreeMap<String, PeerRoutes>>,
}

#[derive(Deserialize)]
struct Backend {
    #[serde(rename = "BackendState")]
    state: String,
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "ExitNodeStatus")]
    exit: Option<de::IgnoredAny>,
    #[serde(rename = "Peer")]
    peers: Option<BTreeMap<String, PeerRoutes>>,
    #[serde(rename = "MagicDNSSuffix")]
    suffix: String,
    #[serde(rename = "TUN")]
    tun: bool,
    #[serde(rename = "Self")]
    local: Peer,
    #[serde(rename = "TailscaleIPs")]
    ips: Vec<IpAddr>,
    #[serde(rename = "User", deserialize_with = "profiles")]
    users: BTreeMap<u64, Profile>,
}

// Deserializing directly into a map would silently keep the last owner.
fn profiles<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<u64, Profile>, D::Error> {
    struct Profiles;
    impl<'de> de::Visitor<'de> for Profiles {
        type Value = BTreeMap<u64, Profile>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique user profiles")
        }
        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut users = BTreeMap::new();
            while let Some((id, profile)) = map.next_entry::<u64, Profile>()? {
                if id != profile.id || users.insert(id, profile).is_some() {
                    return Err(de::Error::custom("conflicting user profiles"));
                }
            }
            Ok(users)
        }
    }
    d.deserialize_map(Profiles)
}

#[derive(Deserialize)]
struct Peer {
    #[serde(rename = "TailscaleIPs")]
    ips: Vec<IpAddr>,
    #[serde(rename = "ID", deserialize_with = "stable_id")]
    id: StableNodeId,
    #[serde(rename = "DNSName")]
    name: String,
    #[serde(rename = "UserID")]
    user: u64,
    #[serde(rename = "AltSharerUserID", default)]
    sharer: u64,
    #[serde(rename = "Tags", default)]
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Whois {
    #[serde(rename = "Node")]
    node: RawNode,
    #[serde(rename = "UserProfile")]
    profile: Profile,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(rename = "LoginName")]
    login: String,
}

#[derive(Deserialize)]
struct RawNode {
    #[serde(rename = "Expired", default)]
    expired: bool,
    #[serde(rename = "KeyExpiry", default, deserialize_with = "expiry::parse")]
    expiry: Option<std::time::SystemTime>,
    #[serde(rename = "StableID", deserialize_with = "stable_id")]
    id: StableNodeId,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "User")]
    user: u64,
    #[serde(rename = "Sharer", alias = "AltSharerUserID", default)]
    sharer: u64,
    #[serde(rename = "Tags", default)]
    tags: Vec<String>,
    #[serde(rename = "Addresses", default)]
    addresses: Vec<String>,
}

fn stable_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<StableNodeId, D::Error> {
    let id = String::deserialize(d)?;
    if !(2..=64).contains(&id.len())
        || !id.starts_with('n')
        || !id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(de::Error::custom("invalid stable ID"));
    }
    Ok(StableNodeId(id))
}

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl RawNode {
    fn validate(self, profile: &Profile, suffix: &str) -> Result<Node, Invalid> {
        let name = self.name.strip_suffix('.').ok_or(Invalid::Response)?;
        let (host, domain) = name.split_once('.').ok_or(Invalid::Response)?;
        if self.sharer != 0 || domain != suffix {
            return Err(Invalid::Shared);
        }
        if !label(host) || name.len() > 253 || !domain.split('.').all(label) {
            return Err(Invalid::Response);
        }
        if self.user == 0 || self.user != profile.id {
            return Err(Invalid::Owner);
        }
        let login = &profile.login;
        let owner = match (self.tags.is_empty(), login.as_str()) {
            (false, "tagged-devices") => {
                let mut tags = Vec::new();
                for raw in self.tags {
                    let value = raw.strip_prefix("tag:").ok_or(Invalid::Response)?;
                    if !value.starts_with(|c: char| c.is_ascii_lowercase())
                        || !label(value)
                        || value.bytes().any(|b| b.is_ascii_uppercase())
                    {
                        return Err(Invalid::Response);
                    }
                    tags.push(Tag(raw));
                }
                tags.sort_by(|a, b| a.0.cmp(&b.0));
                if tags.windows(2).any(|pair| pair[0] == pair[1]) {
                    return Err(Invalid::Response);
                }
                Owner::Tagged(tags)
            },
            (true, "tagged-devices") | (false, _) => return Err(Invalid::Owner),
            (true, _) => {
                let (user, domain) = login.split_once('@').ok_or(Invalid::Owner)?;
                if login.len() > 254
                    || user.is_empty()
                    || !user
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
                    || !domain.split('.').all(label)
                {
                    return Err(Invalid::Owner);
                }
                Owner::User {
                    id: self.user,
                    login: LoginName(login.clone()),
                }
            },
        };
        Ok(Node {
            id: self.id,
            owner,
            name: DisplayName(self.name),
        })
    }
}

// Secondary IPv6 metadata may accompany a native IPv4 identity. Exclude
// mapped and NAT64 addresses outside the Tailscale ULA, plus the embedded
// 4via6 and 4-to-6 ranges defined by v1.106.6 net/tsaddr/tsaddr.go.
fn native(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => tail_ip(v4),
        IpAddr::V6(v6) => match v6.segments() {
            [0xfd7a, 0x115c, 0xa1e0, 0xb1a, ..] => false,
            [
                0xfd7a,
                0x115c,
                0xa1e0,
                0xab12,
                0x4843,
                0xcd96,
                0x6200..=0x62ff,
                _,
            ] => false,
            [0xfd7a, 0x115c, 0xa1e0, ..] => true,
            _ => false,
        },
    }
}

pub(super) fn tail_ip(ip: Ipv4Addr) -> bool {
    !matches!(ip.octets(), [100, 115, 92 | 93, _])
        && (u32::from(ip) >> 22) == (u32::from(Ipv4Addr::new(100, 64, 0, 0)) >> 22)
}

mod expiry;
mod routes;
use routes::PeerRoutes;

impl Status {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, Invalid> {
        let backend: Backend = serde_json::from_slice(bytes).map_err(|_| Invalid::Response)?;
        if backend.state != "Running" {
            return Err(Invalid::Stopped);
        }
        let raw: RawStatus = serde_json::from_slice(bytes).map_err(|_| Invalid::Response)?;
        if raw.ips != raw.local.ips || !raw.ips.iter().copied().all(native) {
            return Err(Invalid::Address);
        }
        let mut v4 = raw.ips.into_iter().filter_map(|ip| match ip {
            IpAddr::V4(v) => Some(v),
            _ => None,
        });
        let ip = v4
            .next()
            .filter(|ip| tail_ip(*ip))
            .ok_or(Invalid::Address)?;
        if v4.next().is_some() {
            return Err(Invalid::Address);
        }
        let profile = raw.users.get(&raw.local.user).ok_or(Invalid::Owner)?;
        let Peer {
            ips: _,
            id,
            name,
            user,
            sharer,
            tags,
        } = raw.local;
        let local = RawNode {
            expired: false,
            expiry: None,
            id,
            name,
            user,
            sharer,
            tags,
            addresses: Vec::new(),
        }
        .validate(profile, &raw.suffix)?;
        Ok(Self {
            local,
            ip,
            tun: raw.tun,
            suffix: raw.suffix,
            exit: raw.exit.is_some(),
            peers: raw.peers,
        })
    }

    pub(super) fn whois(&self, addr: SocketAddr, bytes: &[u8]) -> Result<Node, Invalid> {
        self.whois_at(addr, bytes, std::time::SystemTime::now())
    }

    fn whois_at(
        &self,
        addr: SocketAddr,
        bytes: &[u8],
        now: std::time::SystemTime,
    ) -> Result<Node, Invalid> {
        if !matches!(addr.ip(), IpAddr::V4(ip) if tail_ip(ip)) {
            return Err(Invalid::Address);
        }
        let answer: Whois = serde_json::from_slice(bytes).map_err(|_| Invalid::Response)?;
        if answer.node.expired || answer.node.expiry.is_some_and(|end| end <= now) {
            return Err(Invalid::Expired);
        }
        let expected = format!("{}/32", addr.ip());
        if !answer.node.addresses.contains(&expected)
            || !answer.node.addresses.iter().all(|entry| {
                entry == &expected
                    || entry
                        .strip_suffix("/128")
                        .and_then(|s| s.parse().ok())
                        .is_some_and(|ip| native(IpAddr::V6(ip)))
            })
        {
            return Err(Invalid::Address);
        }
        answer.node.validate(&answer.profile, &self.suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = include_str!("fixtures/status.json");
    const WHO: &str = include_str!("fixtures/whois.json");
    const TAGGED: &str = include_str!("fixtures/tagged.json");

    fn lookup(ip: &str, json: &str) -> Result<Node, Invalid> {
        Status::parse(STATUS.as_bytes())?
            .whois(ip.parse().map_err(|_| Invalid::Address)?, json.as_bytes())
    }

    #[test]
    fn whois_requires_an_exact_host_prefix() {
        for prefix in [
            "100.64.1.2/24",
            "100.64.1.0/24",
            "100.64.1.3/32",
            "100.64.1.2",
        ] {
            assert_eq!(
                lookup("100.64.1.2:80", &WHO.replace("100.64.1.2/32", prefix)).err(),
                Some(Invalid::Address)
            );
        }
    }

    #[test]
    fn whois_rejects_explicit_expiration() {
        assert!(lookup("100.64.1.2:80", include_str!("fixtures/expired.json")).is_err());
    }

    #[test]
    fn whois_rejects_elapsed_key_expiry() {
        let who = include_str!("fixtures/expired.json")
            .replace("true", "false")
            .replace("2099", "2000");
        assert!(lookup("100.64.1.2:80", &who).is_err());
    }

    #[test]
    fn expiry_boundary_accounts_for_offsets_and_subseconds() -> anyhow::Result<()> {
        use std::time::{Duration, UNIX_EPOCH};
        let status = Status::parse(STATUS.as_bytes())?;
        let now = UNIX_EPOCH + Duration::from_secs(1_709_164_800); // 2024-02-29 UTC
        let addr = "100.64.1.2:80".parse()?;
        let lookup_at = |expiry: &str| {
            let who = include_str!("fixtures/expired.json")
                .replace("true", "false")
                .replace("2099-01-01T00:00:00Z", expiry);
            status.whois_at(addr, who.as_bytes(), now)
        };
        assert_eq!(
            lookup_at("2024-02-28T18:00:00-06:00").err(),
            Some(Invalid::Expired)
        );
        lookup_at("2024-02-29T00:00:00.000000001Z")?;
        lookup_at("0001-01-01T00:00:00Z")?;
        for invalid in [
            "",
            "2024-02-30T00:00:00Z",
            "2025-01-01T00:00:00",
            "2026-01-01",
        ] {
            assert_eq!(lookup_at(invalid).err(), Some(Invalid::Response));
        }
        Ok(())
    }

    #[test]
    fn raw_login_and_stable_id_survive_a_display_rename() -> anyhow::Result<()> {
        let status = Status::parse(STATUS.as_bytes())?;
        let node = lookup("100.64.1.2:1234", WHO)?;
        assert!(status.local.same_identity(&node));
        assert_ne!(status.local.display(), node.display());
        assert_eq!(node.id, StableNodeId("nTestLaptopCNTRL".into()));
        assert_eq!(
            node.owner,
            Owner::User {
                id: 42,
                login: LoginName("Alice+dev@Example.org".into())
            }
        );
        Ok(())
    }

    #[test]
    fn account_replacement_or_login_case_change_breaks_identity() -> anyhow::Result<()> {
        let local = Status::parse(STATUS.as_bytes())?.local;
        for json in [WHO.replace(": 42", ": 99"), WHO.replace("Alice", "alice")] {
            let node = lookup("100.64.1.2:80", &json)?;
            assert!(!local.same_identity(&node), "{node:?}");
        }
        Ok(())
    }

    #[test]
    fn translated_addresses_cannot_back_a_native_identity() {
        for alias in [
            "::ffff:100.64.1.2",
            "64:ff9b::6440:102",
            "64:ff9b:1::1",
            "fd7a:115c:a1e0:b1a::6440:102",
            "fd7a:115c:a1e0:ab12:4843:cd96:6240:102",
        ] {
            let status = STATUS.replace("fd7a:115c:a1e0::1", alias);
            let who = WHO.replace("fd7a:115c:a1e0::1", alias);
            assert!(Status::parse(status.as_bytes()).is_err(), "local {alias}");
            assert_eq!(
                lookup("100.64.1.2:80", &who).err(),
                Some(Invalid::Address),
                "peer {alias}"
            );
        }
    }

    #[test]
    fn even_a_matching_ipv6_address_cannot_establish_identity() {
        assert_eq!(
            lookup("[fd7a:115c:a1e0::1]:80", WHO).err(),
            Some(Invalid::Address)
        );
    }

    #[test]
    fn tagged_node_has_only_tag_ownership() -> anyhow::Result<()> {
        let node = lookup("100.64.1.3:80", TAGGED)?;
        assert_eq!(
            node.owner,
            Owner::Tagged(vec![Tag("tag:builder".into()), Tag("tag:ci".into())])
        );
        for bad in ["ci", "tag:0bad", "tag:builder", "tag:a b"] {
            assert!(lookup("100.64.1.3:80", &TAGGED.replace("tag:ci", bad)).is_err())
        }
        Ok(())
    }

    #[test]
    fn refuses_shared_conflicting_and_malformed_answers() {
        for (json, error) in [
            (include_str!("fixtures/shared.json"), Invalid::Shared),
            (include_str!("fixtures/ambiguous.json"), Invalid::Owner),
            (include_str!("fixtures/malformed.json"), Invalid::Response),
            ("{", Invalid::Response),
            (
                &WHO.replace("example.ts.net", "other.ts.net"),
                Invalid::Shared,
            ),
            (&WHO.replace("Alice+dev", " Alice"), Invalid::Owner),
            (
                &WHO.replace("Alice+dev@Example.org", "tagged-devices"),
                Invalid::Owner,
            ),
            (&WHO.replace("\"User\": 42", "\"User\": 41"), Invalid::Owner),
            (&WHO.replace("renamed", "bad\\u001b"), Invalid::Response),
        ] {
            assert_eq!(lookup("100.64.1.2:80", json).err(), Some(error));
        }
        assert_eq!(lookup("100.64.1.3:80", WHO).err(), Some(Invalid::Address));
    }

    #[test]
    fn logged_out_status_with_null_fields_is_stopped() {
        let status = include_str!("fixtures/logged-out.json");
        assert_eq!(
            Status::parse(status.as_bytes()).err(),
            Some(Invalid::Stopped)
        );
        let invalid = status.replace("NeedsLogin", "Running");
        assert_eq!(
            Status::parse(invalid.as_bytes()).err(),
            Some(Invalid::Response)
        );
    }

    #[test]
    fn duplicate_user_profiles_are_ambiguous() {
        let duplicate = STATUS.replace(
            r#""User": {"#,
            r#""User": {"42":{"ID":42,"LoginName":"other@example.org"},"#,
        );
        assert!(Status::parse(duplicate.as_bytes()).is_err());
    }

    #[test]
    fn self_addresses_must_match_status() {
        let inconsistent = STATUS.replacen("100.64.1.2", "100.64.1.3", 1);
        assert!(Status::parse(inconsistent.as_bytes()).is_err());
    }

    #[test]
    fn requires_a_running_local_node_with_a_tail_address_and_owner() {
        for invalid in [
            STATUS.replace("Running", "Stopped"),
            STATUS.replace("100.64.1.2", "192.168.1.1"),
            STATUS.replace("100.64.1.2", "100.115.92.1"),
            STATUS.replace("UserID\": 42", "UserID\": 90"),
        ] {
            assert!(Status::parse(invalid.as_bytes()).is_err())
        }
    }
}
