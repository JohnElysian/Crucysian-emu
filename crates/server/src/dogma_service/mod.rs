//! Source-bound cold dogma preparation and selected-session service.
//!
//! Expression data is immutable verified input, not proof of a started effect.
mod expressions;
pub use expressions::{DogmaExpression, DogmaExpressions};
mod modifiers;
pub use modifiers::{AttributePolicy, ResolvedModifier, evaluate_resolved_attribute};
mod plans;
pub use plans::{
    EnvironmentItem, ModifierPlan, ModifierTarget, compile_modifier_plan,
    compile_modifier_plan_for_type, compile_removal_plan, compile_removal_plan_for_type,
};
mod world;
pub use world::{DogmaAttributeFacts, DogmaItemFacts, DogmaWorld, EffectEnvironment, FittingChange};
mod metadata;
pub use metadata::{DogmaAttributeMetadata, RechargeDefinition};
mod effects;
pub(crate) mod activation;
pub use effects::{CompiledEffect, DogmaEffectPolicyCatalog, EffectKind};
pub(crate) use effects::EFFECT_ONLINE;
mod python_effects;
mod preparation;
pub use preparation::{
    DogmaCatalogs, DogmaWorldCache, prepare_rookie_parked_world,
};
pub(crate) use preparation::{QUANTITY_ATTRIBUTE, module_state, prepare_embarked_world, slot_other};
mod charges;
pub use charges::{prepare_rookie_charge_specs, verify_charge_snapshot};
mod pilot_cache;
pub(crate) use pilot_cache::PilotCache;
mod service;
mod transition;
pub use service::{CatalogBundle, DogmaDependencies, DogmaService, PreparedDockedDogma};
pub(crate) use service::SpaceShipFacts;
mod operands;
mod wire;
pub(crate) use wire::{
    SublocationChange, attribute_changes_event, project_all_info_for, project_ship_prime,
    project_ship_state, quantity_changes_event, sublocation_events,
};
/// Target `const.attributeCapacity`. An invTypes column, not a dgmTypeAttribs row.
pub(crate) const CAPACITY_ATTRIBUTE: u32 = 38;
/// The attributes a ship's Destiny ball is made from (target dgmAttributeTypes:
/// mass 4, maxVelocity 37, agility 70, radius 162).
pub(crate) const MASS_ATTRIBUTE: u32 = 4;
pub(crate) const MAX_VELOCITY_ATTRIBUTE: u32 = 37;
pub(crate) const AGILITY_ATTRIBUTE: u32 = 70;
pub(crate) const RADIUS_ATTRIBUTE: u32 = 162;
/// Target `shieldRechargeRate` (479), milliseconds: a ship's shield damage entry.
pub(crate) const SHIELD_RECHARGE_ATTRIBUTE: u32 = 479;
/// The combat attributes a seat is made from (target dgmAttributeTypes, cache
/// 800004): capacitor `charge` 18 (max `capacitorCapacity` 482, recharge
/// `rechargeRate` 55), `shieldCharge` 264 (max `shieldCapacity` 263), `armorHP` 265
/// and `armorDamage` 266, `hp` 9 (structure; its damage is `damage` 3,
/// `DAMAGE_ATTRIBUTE`), `signatureRadius` 552, `scanResolution` 564,
/// `maxTargetRange` 76 and `maxLockedTargets` 192.
pub(crate) const CHARGE_ATTRIBUTE: u32 = 18;
pub(crate) const CAPACITOR_CAPACITY_ATTRIBUTE: u32 = 482;
pub(crate) const CAPACITOR_RECHARGE_ATTRIBUTE: u32 = 55;
pub(crate) const SHIELD_CHARGE_ATTRIBUTE: u32 = 264;
pub(crate) const SHIELD_CAPACITY_ATTRIBUTE: u32 = 263;
pub(crate) const ARMOR_HP_ATTRIBUTE: u32 = 265;
pub(crate) const ARMOR_DAMAGE_ATTRIBUTE: u32 = 266;
pub(crate) const HP_ATTRIBUTE: u32 = 9;
pub(crate) use preparation::DAMAGE_ATTRIBUTE;
pub(crate) const SIGNATURE_RADIUS_ATTRIBUTE: u32 = 552;
pub(crate) const SCAN_RESOLUTION_ATTRIBUTE: u32 = 564;
pub(crate) const MAX_TARGET_RANGE_ATTRIBUTE: u32 = 76;
pub(crate) const MAX_LOCKED_TARGETS_ATTRIBUTE: u32 = 192;
/// Damage resonances by layer, in the client's damage order EM, explosive, kinetic,
/// thermal: shield 271-274, armor 267-270, hull `emDamageResonance` 113,
/// `explosiveDamageResonance` 111, `kineticDamageResonance` 109,
/// `thermalDamageResonance` 110 (dgmAttributeTypes, defaults 1.0).
pub(crate) const SHIELD_RESONANCE_ATTRIBUTES: [u32; 4] = [271, 272, 273, 274];
pub(crate) const ARMOR_RESONANCE_ATTRIBUTES: [u32; 4] = [267, 268, 269, 270];
pub(crate) const HULL_RESONANCE_ATTRIBUTES: [u32; 4] = [113, 111, 109, 110];
/// Target `warpSpeedMultiplier` (600) and `baseWarpSpeed` (1281).
pub(crate) const WARP_SPEED_MULTIPLIER_ATTRIBUTE: u32 = 600;
pub(crate) const BASE_WARP_SPEED_ATTRIBUTE: u32 = 1281;
/// Target `const.categoryModule`, `const.categoryCharge` and
/// `const.categorySubSystem` (01750:158-172).
pub(crate) const CATEGORY_MODULE: u32 = 7;
pub(crate) const CATEGORY_CHARGE: u32 = 8;
pub(crate) const CATEGORY_SUBSYSTEM: u32 = 32;
/// The categories whose items can stand in a ship's fitting slots.
pub(crate) const FITTING_CATEGORIES: [u32; 3] = [CATEGORY_MODULE, CATEGORY_CHARGE, CATEGORY_SUBSYSTEM];
/// A ship's fitted modules as its space slim lists them: `(moduleID, typeID)` for
/// every module, rig or subsystem in a fitting slot, in flag order then item order,
/// so high slots come in slot order and other pilots' clients fit turrets on the
/// hull's locators as the pilot's own does (00568:330-376). A crystal or script
/// loaded in a module shares its slot flag (00612:205-214) and is not listed.
pub(crate) fn slim_modules(
    snapshot: &crucysian_storage::dogma::DockedDogmaSnapshot,
    types: &crate::static_catalog::InventoryTypeCatalog,
) -> anyhow::Result<Vec<(u64, u32)>> {
    use anyhow::Context as _;
    let mut fitted: Vec<(u32, u64, u32)> = Vec::new();
    for item in &snapshot.ship_items {
        if !crucysian_domain::flags::is_fitted(item.flag_id) {
            continue;
        }
        let category = types.classify(item.item.type_id)?.category_id;
        if category == CATEGORY_MODULE || category == CATEGORY_SUBSYSTEM {
            let type_id = u32::try_from(item.item.type_id).context("fitted module type")?;
            fitted.push((item.flag_id, item.item.id, type_id));
        }
    }
    fitted.sort_unstable();
    Ok(fitted.into_iter().map(|(_, id, type_id)| (id, type_id)).collect())
}
/// A ship's evaluated movement attributes, skills and fitting included.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShipMotion {
    pub mass: f64,
    pub max_velocity: f64,
    pub agility: f64,
    pub radius: f64,
    pub shield_recharge_ms: f64,
    /// Warp speed in AU/s over 3 (the fitting window shows base * multiplier * 3 AU,
    /// 00460:1262-1264).
    pub base_warp_speed: f64,
    pub warp_speed_multiplier: f64,
}
impl ShipMotion {
    /// The motion of an evaluated ship, each value read by attribute.
    pub(crate) fn read(mut read: impl FnMut(u32) -> anyhow::Result<f64>) -> anyhow::Result<Self> {
        Ok(Self {
            mass: read(MASS_ATTRIBUTE)?,
            max_velocity: read(MAX_VELOCITY_ATTRIBUTE)?,
            agility: read(AGILITY_ATTRIBUTE)?,
            radius: read(RADIUS_ATTRIBUTE)?,
            shield_recharge_ms: read(SHIELD_RECHARGE_ATTRIBUTE)?,
            base_warp_speed: read(BASE_WARP_SPEED_ATTRIBUTE)?,
            warp_speed_multiplier: read(WARP_SPEED_MULTIPLIER_ATTRIBUTE)?,
        })
    }
}
/// Target `const.attributeSkillPoints` (01750:1659): a skill's trained points.
pub(crate) const SKILL_POINTS_ATTRIBUTE: u32 = 276;
/// dgmAttribs `expiryTime`: when a consumed booster ends, a FILETIME the character
/// sheet counts down to (00607.py:1832 `implant_booster.expiryTime`). Sent as an
/// integer: a float would lose ticks and the client's interval formatter rejects it.
pub(crate) const EXPIRY_TIME_ATTRIBUTE: u32 = 1088;
/// dgmAttribs `boosterDuration`, in milliseconds.
pub(crate) const BOOSTER_DURATION_ATTRIBUTE: u32 = 330;
/// dgmAttribs `boosterness`: the booster's slot (00757.py:1690, 00803.py:354).
pub(crate) const BOOSTERNESS_ATTRIBUTE: u32 = 1087;
/// dgmAttribs `boosterMaxCharAgeHours`: only younger pilots may consume it.
pub(crate) const BOOSTER_MAX_AGE_ATTRIBUTE: u32 = 1647;
/// dgmAttribs `implantness`: an implant's slot.
pub(crate) const IMPLANTNESS_ATTRIBUTE: u32 = 331;
/// Target `const.categoryImplant` (01750:156): implants and boosters.
pub(crate) const IMPLANT_CATEGORY: u32 = 20;
/// Target `const.groupBooster` (01750:279).
pub(crate) const BOOSTER_GROUP: u32 = 303;
pub use operands::OperandService;

