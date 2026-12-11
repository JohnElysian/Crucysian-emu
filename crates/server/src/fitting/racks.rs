//! Which rack a type fits and how many slots a hull's racks have. Slot ranges
//! come from `crucysian_domain::flags`; nothing here redefines them.
use crate::dogma_static::DogmaStaticCatalog;
use anyhow::Result;
use crucysian_domain::flags::Rack;

/// The effects that say which slot a type needs (00416:385-409): loPower 11,
/// hiPower 12, medPower 13, rigSlot 2663, subSystem 3772 (dgmEffects).
pub(crate) const EFFECT_LO_POWER: u32 = 11;
pub(crate) const EFFECT_HI_POWER: u32 = 12;
pub(crate) const EFFECT_MED_POWER: u32 = 13;
pub(crate) const EFFECT_RIG_SLOT: u32 = 2663;
pub(crate) const EFFECT_SUBSYSTEM: u32 = 3772;
/// turretFitted 42 and launcherFitted 40: the type uses a hardpoint.
pub(crate) const EFFECT_TURRET_FITTED: u32 = 42;
pub(crate) const EFFECT_LAUNCHER_FITTED: u32 = 40;

/// A hull's slot counts (dgmAttributeTypes): lowSlots 12, medSlots 13, hiSlots 14,
/// rigSlots 1137, maxSubSystems 1367. Subsystems change the first three (3774,
/// 00996:12-16), so they are read from the evaluated hull.
pub(crate) const fn slot_count_attribute(rack: Rack) -> u32 {
    match rack {
        Rack::Low => 12,
        Rack::Medium => 13,
        Rack::High => 14,
        Rack::Rig => 1137,
        Rack::Subsystem => 1367,
    }
}

/// The rack a type fits, from its slot effect; None for a type that is no hardware.
pub(crate) fn rack_of_type(dogma: &DogmaStaticCatalog, type_id: u32) -> Result<Option<Rack>> {
    for link in dogma.effects_for_type(type_id)? {
        let rack = match link.effect_id {
            EFFECT_LO_POWER => Rack::Low,
            EFFECT_MED_POWER => Rack::Medium,
            EFFECT_HI_POWER => Rack::High,
            EFFECT_RIG_SLOT => Rack::Rig,
            EFFECT_SUBSYSTEM => Rack::Subsystem,
            _ => continue,
        };
        return Ok(Some(rack));
    }
    Ok(None)
}
pub(crate) fn has_effect(dogma: &DogmaStaticCatalog, type_id: u32, effect: u32) -> Result<bool> {
    Ok(dogma.effects_for_type(type_id)?.iter().any(|link| link.effect_id == effect))
}

/// "Fit to active ship" (`flagAutoFit`): the lowest free flag of the rack whose
/// index is below the hull's slot count.
pub(crate) fn autofit_flag(rack: Rack, slots: f64, occupied: impl Fn(u32) -> bool) -> Option<u32> {
    rack.flags()
        .take_while(|flag| f64::from(rack.index(*flag).unwrap_or(u32::MAX)) < slots)
        .find(|flag| !occupied(*flag))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn autofit_takes_the_lowest_free_slot_the_hull_has() {
        let taken = [27, 28];
        assert_eq!(autofit_flag(Rack::High, 8.0, |f| taken.contains(&f)), Some(29));
        assert_eq!(autofit_flag(Rack::High, 2.0, |f| taken.contains(&f)), None);
        assert_eq!(autofit_flag(Rack::Rig, 3.0, |_| false), Some(92));
        assert_eq!(autofit_flag(Rack::Low, 0.0, |_| false), None);
    }
}
