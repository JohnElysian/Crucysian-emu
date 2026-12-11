//! Target build 360229 role bits and an explicit project development policy.
//!
//! Values are observed in the target's `service.py` and `eveService.py`; see
//! docs/LOGIN_SESSION_EVIDENCE.md and the private local evidence index. A role
//! bit does not itself implement a server action or authenticate a caller.
use std::ops::{BitAnd, BitOr, BitOrAssign};

/// An unsigned role mask. Storage should use the exact eight little-endian
/// bytes, rather than casting values with bit 63 set into a SQLite integer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RoleMask(u64);
impl RoleMask {
    pub const NONE: Self = Self(0);
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }
    pub const fn bits(self) -> u64 {
        self.0
    }
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn contains_all(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    pub const fn contains_any(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub const fn to_le_bytes(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }
    pub const fn from_le_bytes(bytes: [u8; 8]) -> Self {
        Self(u64::from_le_bytes(bytes))
    }
}
impl BitOr for RoleMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}
impl BitOrAssign for RoleMask {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}
impl BitAnd for RoleMask {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

// Target service.py: ROLE_ANY is the complete u64 mask except ROLE_IGB.
pub const ROLE_IGB: RoleMask = RoleMask::from_bits(2_147_483_648);
pub const ROLE_ANY: RoleMask = RoleMask::from_bits(!ROLE_IGB.bits());
pub const ROLE_LOGIN: RoleMask = RoleMask::from_bits(4_611_686_018_427_387_904);
pub const ROLE_PLAYER: RoleMask = RoleMask::from_bits(2_305_843_009_213_693_952);
pub const ROLE_GMH: RoleMask = RoleMask::from_bits(9_007_199_254_740_992);
pub const ROLE_GML: RoleMask = RoleMask::from_bits(18_014_398_509_481_984);
pub const ROLE_GMS: RoleMask = RoleMask::from_bits(274_877_906_944);
pub const ROLE_ADMIN: RoleMask = RoleMask::from_bits(72_057_594_037_927_936);
pub const ROLE_WORLDMOD: RoleMask = RoleMask::from_bits(4_096);
pub const ROLE_HEALSELF: RoleMask = RoleMask::from_bits(4_194_304);
pub const ROLE_HEALOTHERS: RoleMask = RoleMask::from_bits(8_388_608);
pub const ROLE_SPAWN: RoleMask = RoleMask::from_bits(8_589_934_592);
pub const ROLE_TRANSFER: RoleMask = RoleMask::from_bits(137_438_953_472);
pub const ROLE_CHTADMINISTRATOR: RoleMask = RoleMask::from_bits(2_097_152);
pub const ROLE_LEGIONEER: RoleMask = RoleMask::from_bits(262_144);
pub const ROLE_PROGRAMMER: RoleMask = RoleMask::from_bits(2_251_799_813_685_248);
pub const ROLE_QA: RoleMask = RoleMask::from_bits(4_503_599_627_370_496);
pub const ROLE_CONTENT: RoleMask = RoleMask::from_bits(36_028_797_018_963_968);
pub const ROLE_VIPLOGIN: RoleMask = RoleMask::from_bits(144_115_188_075_855_872);
// Infrastructure constants are exposed for explicit exclusion checks, not grants.
pub const ROLE_SERVICE: RoleMask = RoleMask::from_bits(1_152_921_504_606_846_976);
pub const ROLE_REMOTESERVICE: RoleMask = RoleMask::from_bits(131_072);
pub const ROLE_DBA: RoleMask = RoleMask::from_bits(16_384);
pub const ROLE_BSDADMIN: RoleMask = RoleMask::from_bits(35_184_372_088_832);
pub const ROLE_BATTLESERVER: RoleMask = RoleMask::from_bits(17_179_869_184);

/// Project policy for a loopback development GM, not a historical TQ profile.
/// The target separately gates slash/chat, healing, world actions, and some
/// GM menus using programmer/content/QA bits. Never infer service privileges
/// from this profile; each server mutation still requires authorization.
pub const fn development_game_master() -> RoleMask {
    ROLE_LOGIN
        .union(ROLE_PLAYER)
        .union(ROLE_GMH)
        .union(ROLE_GML)
        .union(ROLE_GMS)
        .union(ROLE_ADMIN)
        .union(ROLE_WORLDMOD)
        .union(ROLE_HEALSELF)
        .union(ROLE_HEALOTHERS)
        .union(ROLE_SPAWN)
        .union(ROLE_TRANSFER)
        .union(ROLE_CHTADMINISTRATOR)
        .union(ROLE_LEGIONEER)
        .union(ROLE_PROGRAMMER)
        .union(ROLE_QA)
        .union(ROLE_CONTENT)
        .union(ROLE_VIPLOGIN)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn role_any_excludes_only_igb() {
        assert_eq!(ROLE_IGB.bits(), 2_147_483_648);
        assert_eq!(ROLE_ANY.bits(), u64::MAX ^ ROLE_IGB.bits());
        assert!(!ROLE_ANY.contains_any(ROLE_IGB));
        assert!(ROLE_ANY.contains_any(ROLE_LOGIN | ROLE_PLAYER));
    }
    #[test]
    fn development_profile_includes_evidenced_gates_and_excludes_infrastructure() {
        let gm = development_game_master();
        for required in [
            ROLE_LOGIN,
            ROLE_PLAYER,
            ROLE_GMH,
            ROLE_GML,
            ROLE_GMS,
            ROLE_ADMIN,
            ROLE_WORLDMOD,
            ROLE_HEALSELF,
            ROLE_HEALOTHERS,
            ROLE_SPAWN,
            ROLE_TRANSFER,
            ROLE_CHTADMINISTRATOR,
            ROLE_PROGRAMMER,
            ROLE_CONTENT,
            ROLE_QA,
        ] {
            assert!(gm.contains_all(required));
        }
        // Local chat slash dispatch accepts either GML or LEGIONEER.
        assert!(gm.contains_any(ROLE_GML | ROLE_LEGIONEER));
        for excluded in [
            ROLE_SERVICE,
            ROLE_REMOTESERVICE,
            ROLE_DBA,
            ROLE_BSDADMIN,
            ROLE_BATTLESERVER,
        ] {
            assert!(!gm.contains_any(excluded));
        }
    }
    #[test]
    fn full_unsigned_width_and_empty_mask_semantics() {
        let mask = RoleMask::from_bits(0x8000_0000_0000_0021);
        assert_eq!(mask.to_le_bytes(), [0x21, 0, 0, 0, 0, 0, 0, 0x80]);
        assert_eq!(RoleMask::from_le_bytes(mask.to_le_bytes()), mask);
        assert!(!RoleMask::NONE.contains_any(mask));
        assert!(mask.contains_all(RoleMask::NONE));
        assert!(!mask.contains_any(RoleMask::NONE));
        assert!(!RoleMask::NONE.contains_all(mask));
        let one = RoleMask::from_bits(1);
        let two = RoleMask::from_bits(2);
        assert!(one.contains_any(one | two));
        assert!(!one.contains_all(one | two));
        assert!(RoleMask::NONE.is_empty());
        assert!(!mask.is_empty());
    }
}
