//! Host-local invite policy. These types never cross the wire.
use crate::Mode;

/// Assigned once per share, never taken from a guest or a display name.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InviteId(pub u8);

impl std::fmt::Display for InviteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "i{}", self.0)
    }
}

/// A limit on grants, never a grant itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ceiling(pub Mode);

impl Ceiling {
    #[must_use]
    pub fn clamp(self, mode: Mode) -> Mode {
        self.0.min(mode)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Live(Ceiling),
    Revoked,
}

impl Admission {
    /// Both proofs must refer to this same invite.
    #[must_use]
    pub fn admits(self, dial_matches: bool, tunnel_matches: bool) -> Option<Ceiling> {
        match self {
            Self::Live(limit) if dial_matches && tunnel_matches => Some(limit),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_proof_alone_nor_both_after_revocation_admit() {
        let limit = Ceiling(Mode::Auto);
        let live = Admission::Live(limit);
        assert_eq!(live.admits(true, true), Some(limit));
        assert_eq!(live.admits(true, false), None);
        assert_eq!(live.admits(false, true), None);
        assert_eq!(Admission::Revoked.admits(true, true), None);
        assert_eq!(limit.clamp(Mode::ReadOnly), Mode::ReadOnly);
        assert_eq!(limit.clamp(Mode::Bypass), Mode::Auto);
    }
}

/// Opaque, case-sensitive Tailscale identity. Display names are never pins.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct StableNodeId(String);

impl TryFrom<String> for StableNodeId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if (2..=64).contains(&id.len())
            && id.starts_with('n')
            && id.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            Ok(Self(id))
        } else {
            Err("invalid stable ID")
        }
    }
}

impl std::str::FromStr for StableNodeId {
    type Err = &'static str;
    fn from_str(id: &str) -> Result<Self, Self::Err> {
        id.to_owned().try_into()
    }
}

impl std::fmt::Display for StableNodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Prerequisites {
    Lost,
    Verified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TailnetDecision {
    Stop,
    RejectPeer,
    Revoked,
    WrongNode,
    Bind,
    Admit,
    Replace,
}

/// Evaluate under the invite lock after proof of the fresh Noise session.
/// A missing identity means the connection checks failed.
#[must_use]
pub fn admit_tailnet(
    invite: Admission,
    pin: Option<&StableNodeId>,
    paired_connection: bool,
    peer: Option<&StableNodeId>,
    host: Prerequisites,
) -> TailnetDecision {
    use TailnetDecision::*;
    match (host, invite, peer, pin) {
        (Prerequisites::Lost, ..) => Stop,
        (_, Admission::Revoked, ..) => Revoked,
        (_, _, None, _) => RejectPeer,
        (_, _, Some(_), None) => Bind,
        (_, _, Some(node), Some(expected)) if node != expected => WrongNode,
        _ if paired_connection => Replace,
        _ => Admit,
    }
}

#[cfg(test)]
mod tailnet_tests {
    use super::*;
    use Prerequisites::*;
    use TailnetDecision::*;

    #[test]
    fn admission_requires_live_invite_verified_host_and_matching_node() -> Result<(), &'static str>
    {
        let a = "nA".parse()?;
        let b = "nB".parse()?;
        let live = Admission::Live(Ceiling(Mode::Auto));
        assert_eq!(admit_tailnet(live, None, false, None, Lost), Stop);
        assert_eq!(admit_tailnet(live, None, false, None, Verified), RejectPeer);
        assert_eq!(
            admit_tailnet(Admission::Revoked, None, false, Some(&a), Verified),
            Revoked
        );
        assert_eq!(admit_tailnet(live, None, false, Some(&a), Verified), Bind);
        for paired in [false, true] {
            assert_eq!(
                admit_tailnet(live, Some(&a), paired, Some(&b), Verified),
                WrongNode
            );
            assert_eq!(
                admit_tailnet(live, Some(&a), paired, Some(&a), Verified),
                if paired { Replace } else { Admit }
            );
        }
        Ok(())
    }
}
