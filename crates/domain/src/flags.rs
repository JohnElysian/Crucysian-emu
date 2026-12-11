//! Inventory flags of a ship's fitted slots, the target's `const.flag*`
//! (01750:76-134): low 11-18, medium 19-26, high 27-34, rigs 92-99 and Tech 3
//! subsystems 125-132.
use std::ops::RangeInclusive;

pub const LOW_SLOTS: RangeInclusive<u32> = 11..=18;
pub const MEDIUM_SLOTS: RangeInclusive<u32> = 19..=26;
pub const HIGH_SLOTS: RangeInclusive<u32> = 27..=34;
pub const RIG_SLOTS: RangeInclusive<u32> = 92..=99;
pub const SUBSYSTEM_SLOTS: RangeInclusive<u32> = 125..=132;
/// Target `const.flagAutoFit` (01750:55): "fit wherever this module goes", sent by
/// the stock "Fit to active ship" menu (00803:5424).
pub const AUTO_FIT: u32 = 0;
/// Target `const.flagHangar` and `const.flagCargo` (01750:76-134).
pub const HANGAR: u32 = 4;
pub const CARGO: u32 = 5;
/// Target `const.flagDroneBay` (01750:68).
pub const DRONE_BAY: u32 = 87;
/// Target `const.flagSpecializedOreHold` (01750:109).
pub const SPECIALIZED_ORE_HOLD: u32 = 134;
/// A ship's holds: what is in them is carried, not fitted.
pub const HOLDS: [u32; 3] = [CARGO, DRONE_BAY, SPECIALIZED_ORE_HOLD];

/// Whether an item with this flag is fitted to its ship (a module, rig or subsystem).
pub fn is_fitted(flag: u32) -> bool {
    rack_of(flag).is_some()
}

/// A ship's rack of slots: which flags it spans. A module's rack comes from the
/// effect that says which slot it needs (11 lo, 13 med, 12 hi, 2663 rig, 3772
/// subsystem; 00416:385-409).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rack {
    Low,
    Medium,
    High,
    Rig,
    Subsystem,
}
impl Rack {
    pub const ALL: [Rack; 5] = [Rack::Low, Rack::Medium, Rack::High, Rack::Rig, Rack::Subsystem];
    /// The flags of this rack, first slot first.
    pub fn flags(self) -> RangeInclusive<u32> {
        match self {
            Rack::Low => LOW_SLOTS,
            Rack::Medium => MEDIUM_SLOTS,
            Rack::High => HIGH_SLOTS,
            Rack::Rig => RIG_SLOTS,
            Rack::Subsystem => SUBSYSTEM_SLOTS,
        }
    }
    /// A flag's position in its rack, from zero.
    pub fn index(self, flag: u32) -> Option<u32> {
        self.flags().contains(&flag).then(|| flag - self.flags().start())
    }
}
/// The rack a fitting flag belongs to; None for any other flag.
pub fn rack_of(flag: u32) -> Option<Rack> {
    Rack::ALL.into_iter().find(|rack| rack.flags().contains(&flag))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fitted_flags_are_the_slot_ranges_only() {
        for flag in [11, 18, 19, 26, 27, 34, 92, 99, 125, 132] {
            assert!(is_fitted(flag), "{flag}");
        }
        // Hangar 4, cargo 5, drone bay 87, boosters 88, implants 89, around the edges.
        for flag in [0, 4, 5, 10, 35, 87, 88, 89, 91, 100, 124, 133] {
            assert!(!is_fitted(flag), "{flag}");
        }
        assert_eq!(rack_of(27), Some(Rack::High));
        assert_eq!(Rack::Medium.index(21), Some(2));
        assert_eq!(Rack::Low.index(19), None);
    }
}
