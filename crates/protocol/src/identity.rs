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
