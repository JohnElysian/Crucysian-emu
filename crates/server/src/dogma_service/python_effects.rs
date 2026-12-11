//! The six fitted effects the target runs as Python classes instead of their
//! expressions (`SetupEffects` installs every `dogmaXP` class carrying
//! `__effectIDs__`, 00597:78-91; `IsEffectPythonOverridden`, 00597:340-341). Each
//! class is a fixed list of `AddModifier` calls on the ship, so each is a fixed
//! modifier plan here. They are shared dogma code (`eve/common/script/dogma`,
//! 00649:4), so the server ran the same plans.
use super::{EnvironmentItem, ModifierPlan, ModifierTarget};
use anyhow::{Result, ensure};

/// Target `const.dgmAssModAdd` and `const.dgmAssModSub` (the association numbers
/// `plans.rs` reads as "ModAdd" and "ModSub").
const MOD_ADD: i8 = 2;
const MOD_SUB: i8 = 3;

/// dgmAttributeTypes rows (static_cache_800004), checked by name at warm-up.
pub(crate) const SLOTS: u32 = 47;
pub(crate) const LAUNCHER_SLOTS_LEFT: u32 = 101;
pub(crate) const TURRET_SLOTS_LEFT: u32 = 102;
pub(crate) const UPGRADE_LOAD: u32 = 1152;
pub(crate) const UPGRADE_COST: u32 = 1153;
pub(crate) const UPGRADE_SLOTS_LEFT: u32 = 1154;
pub(crate) const TURRET_HARDPOINT_MODIFIER: u32 = 1368;
pub(crate) const LAUNCHER_HARDPOINT_MODIFIER: u32 = 1369;
pub(crate) const HI_SLOT_MODIFIER: u32 = 1374;
pub(crate) const MED_SLOT_MODIFIER: u32 = 1375;
pub(crate) const LOW_SLOT_MODIFIER: u32 = 1376;
pub(crate) const HI_SLOTS: u32 = 14;
pub(crate) const MED_SLOTS: u32 = 13;
pub(crate) const LOW_SLOTS: u32 = 12;

/// The attribute names the table relies on, as the catalog must spell them.
pub(crate) const ATTRIBUTE_NAMES: &[(u32, &str)] = &[
    (SLOTS, "slots"),
    (LAUNCHER_SLOTS_LEFT, "launcherSlotsLeft"),
    (TURRET_SLOTS_LEFT, "turretSlotsLeft"),
    (UPGRADE_LOAD, "upgradeLoad"),
    (UPGRADE_COST, "upgradeCost"),
    (UPGRADE_SLOTS_LEFT, "upgradeSlotsLeft"),
    (TURRET_HARDPOINT_MODIFIER, "turretHardPointModifier"),
    (LAUNCHER_HARDPOINT_MODIFIER, "launcherHardPointModifier"),
    (HI_SLOT_MODIFIER, "hiSlotModifier"),
    (MED_SLOT_MODIFIER, "medSlotModifier"),
    (LOW_SLOT_MODIFIER, "lowSlotModifier"),
    (HI_SLOTS, "hiSlots"),
    (MED_SLOTS, "medSlots"),
    (LOW_SLOTS, "lowSlots"),
];

/// dgmEffects IDs of the six classes.
pub(crate) const LAUNCHER_FITTED: u32 = 40;
pub(crate) const TURRET_FITTED: u32 = 42;
pub(crate) const RIG_SLOT: u32 = 2663;
pub(crate) const SUBSYSTEM: u32 = 3772;
pub(crate) const HARDPOINT_MODIFIER: u32 = 3773;
pub(crate) const SLOT_MODIFIER: u32 = 3774;

const fn ship(association: i8, target_attribute: u32, source_attribute: u32) -> ModifierPlan {
    ModifierPlan {
        association,
        target: ModifierTarget::Item(EnvironmentItem::Ship),
        target_attribute,
        source_attribute,
    }
}
/// launcherFitted (00649:7-21): `ship.launcherSlotsLeft -= self.slots`.
const LAUNCHER_FITTED_PLANS: &[ModifierPlan] = &[ship(MOD_SUB, LAUNCHER_SLOTS_LEFT, SLOTS)];
/// turretFitted (00649:24-38): `ship.turretSlotsLeft -= self.slots`.
const TURRET_FITTED_PLANS: &[ModifierPlan] = &[ship(MOD_SUB, TURRET_SLOTS_LEFT, SLOTS)];
/// rigSlot (00649:41-58): `ship.upgradeSlotsLeft -= self.slots`, `ship.upgradeLoad +=
/// self.upgradeCost`.
const RIG_SLOT_PLANS: &[ModifierPlan] = &[
    ship(MOD_SUB, UPGRADE_SLOTS_LEFT, SLOTS),
    ship(MOD_ADD, UPGRADE_LOAD, UPGRADE_COST),
];
/// subSystem (00649:61-72): its Start adds nothing and returns 1.
const SUBSYSTEM_PLANS: &[ModifierPlan] = &[];
/// hardPointModifierEffect (00555:7-22).
const HARDPOINT_MODIFIER_PLANS: &[ModifierPlan] = &[
    ship(MOD_ADD, LAUNCHER_SLOTS_LEFT, LAUNCHER_HARDPOINT_MODIFIER),
    ship(MOD_ADD, TURRET_SLOTS_LEFT, TURRET_HARDPOINT_MODIFIER),
];
/// slotModifier (00996:7-22).
const SLOT_MODIFIER_PLANS: &[ModifierPlan] = &[
    ship(MOD_ADD, HI_SLOTS, HI_SLOT_MODIFIER),
    ship(MOD_ADD, MED_SLOTS, MED_SLOT_MODIFIER),
    ship(MOD_ADD, LOW_SLOTS, LOW_SLOT_MODIFIER),
];

/// The fixed plan of a Python-overridden effect, or None for an expression effect.
pub(crate) fn plans(effect_id: u32) -> Option<&'static [ModifierPlan]> {
    Some(match effect_id {
        LAUNCHER_FITTED => LAUNCHER_FITTED_PLANS,
        TURRET_FITTED => TURRET_FITTED_PLANS,
        RIG_SLOT => RIG_SLOT_PLANS,
        SUBSYSTEM => SUBSYSTEM_PLANS,
        HARDPOINT_MODIFIER => HARDPOINT_MODIFIER_PLANS,
        SLOT_MODIFIER => SLOT_MODIFIER_PLANS,
        _ => return None,
    })
}

/// Every attribute the table names exists under that name in the catalog.
pub(crate) fn check_names(name_of: impl Fn(u32) -> Result<Option<String>>) -> Result<()> {
    for &(id, expected) in ATTRIBUTE_NAMES {
        let actual = name_of(id)?;
        ensure!(
            actual.as_deref() == Some(expected),
            "attribute {id} is {actual:?}, not {expected}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_overridden_effect_has_its_class_plan_and_no_other_does() {
        for effect in [40, 42, 2663, 3772, 3773, 3774] {
            assert!(plans(effect).is_some(), "{effect}");
        }
        assert!(plans(16).is_none() && plans(11).is_none());
        assert_eq!(plans(RIG_SLOT).unwrap().len(), 2);
        assert!(plans(SUBSYSTEM).unwrap().is_empty());
        let names = |id| Ok(ATTRIBUTE_NAMES.iter().find(|(a, _)| *a == id).map(|(_, n)| n.to_string()));
        check_names(names).unwrap();
        assert!(check_names(|_| Ok(Some("other".into()))).is_err());
    }
}
