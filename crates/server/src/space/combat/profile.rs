//! Combat profiles: immutable evaluated numbers for one seat,
//! built on a dogma worker and never in the system task. A pilot's profile reads its
//! kept dogma world (skills and fitting applied) with the modifiers of its active
//! modules added; a dummy's reads its type's own values. Both hulls go through
//! `HullProfile::read`, so the two cannot drift apart.
use crate::dogma_service::{
    ARMOR_HP_ATTRIBUTE, ARMOR_RESONANCE_ATTRIBUTES, CAPACITOR_CAPACITY_ATTRIBUTE,
    CAPACITOR_RECHARGE_ATTRIBUTE, CHARGE_ATTRIBUTE, CatalogBundle, DAMAGE_ATTRIBUTE, DogmaItemFacts, DogmaWorld, EffectEnvironment, EffectKind,
    AGILITY_ATTRIBUTE, FittingChange, HP_ATTRIBUTE, HULL_RESONANCE_ATTRIBUTES, MAX_LOCKED_TARGETS_ATTRIBUTE,
    MAX_TARGET_RANGE_ATTRIBUTE, MAX_VELOCITY_ATTRIBUTE, SCAN_RESOLUTION_ATTRIBUTE, SHIELD_CAPACITY_ATTRIBUTE,
    SHIELD_CHARGE_ATTRIBUTE, SHIELD_RECHARGE_ATTRIBUTE, SHIELD_RESONANCE_ATTRIBUTES, SIGNATURE_RADIUS_ATTRIBUTE, ShipMotion,
    activation::{Compiled, EFFECT_USE_MISSILES, EffectProgram, Event, WARP_FIELD_EFFECT, WARP_FIELD_RANGE, compile_activation, default_activation},
};
use super::heat::{HeatProfile, ModuleHeat};
use anyhow::{Context, Result, ensure};
use crucysian_simulation::combat::Damage;
use crucysian_storage::dogma::{DockedDogmaSnapshot, DogmaAttributeDelta};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Module attributes every activation reads (dgmAttributeTypes): `moduleReactivationDelay`
/// 669 (ms after a stop before the next start) and `disallowEarlyDeactivation` 906.
pub(crate) const REACTIVATION_DELAY_ATTRIBUTE: u32 = 669;
pub(crate) const DISALLOW_EARLY_DEACTIVATION_ATTRIBUTE: u32 = 906;
/// `disallowRepeatingActivation` 1014 and `disallowInEmpireSpace` 1074.
const DISALLOW_REPEATING_ACTIVATION: u32 = 1014;
const DISALLOW_IN_EMPIRE_SPACE: u32 = 1074;
/// `cloakingTargetingDelay` 560: how long after its cloak drops a ship cannot lock.
const CLOAKING_TARGETING_DELAY: u32 = 560;
/// Charge attributes a cycle reads: `capacitorBonus` 67 (a cap booster charge) and
/// the four damages `emDamage` 114, `explosiveDamage` 116, `kineticDamage` 117 and
/// `thermalDamage` 118, in the client's damage order.
pub(crate) const CAPACITOR_BONUS_ATTRIBUTE: u32 = 67;
pub(crate) const CHARGE_DAMAGE_ATTRIBUTES: [u32; 4] = [114, 116, 117, 118];
/// Turret attributes a shot reads besides the effect's range, falloff and tracking
/// columns: `optimalSigRadius` 620 (Destiny's `GetAccuracy`, Ballpark.cpp:3427-3488)
/// and `chargeRate` 56 (charges used per shot).
pub(crate) const OPTIMAL_SIGNATURE_RADIUS_ATTRIBUTE: u32 = 620;
pub(crate) const CHARGE_RATE_ATTRIBUTE: u32 = 56;
/// `attributeSpecialisationAsteroidGroup` 781 and `...YieldMultiplier` 782
/// (01750:1686-1687): the ore group a mining crystal is cut for, and its yield on it.
const CRYSTAL_ORE_GROUP: u32 = 781;
const CRYSTAL_YIELD_MULTIPLIER: u32 = 782;
/// `attributeRequiredSkill1` and `2` (01750:1595, 1597).
const REQUIRED_SKILL_ATTRIBUTES: [u32; 2] = [182, 183];
/// The Ice Harvesting and Deep Core Mining skill types: a mining tool that requires
/// one of them is an ice harvester or a deep core miner (faction variants included).
const ICE_HARVESTING_SKILL: f64 = 16_281.0;
const DEEP_CORE_MINING_SKILL: f64 = 11_395.0;
/// `const.groupIce` and `groupMercoxit` (01750:411, 440).
const GROUP_ICE: u32 = 465;
const GROUP_MERCOXIT: u32 = 468;
/// `const.groupHarvestableCloud`.
const GROUP_GAS_CLOUD: u32 = 711;
const GAS_CLOUD_HARVESTING_SKILL: f64 = 25_544.0;
/// Crystal attributes (a reconstruction from their names):
/// `crystalsGetDamaged` 786 (a charge type carrying it is a crystal, never used up
/// by a shot; 1 when it wears), `crystalVolatilityChance` 783 and
/// `crystalVolatilityDamage` 784 (per shot, the chance of that much damage), against
/// the crystal's `hp` 9.
pub(crate) const CRYSTALS_GET_DAMAGED_ATTRIBUTE: u32 = 786;
pub(crate) const CRYSTAL_VOLATILITY_CHANCE_ATTRIBUTE: u32 = 783;
pub(crate) const CRYSTAL_VOLATILITY_DAMAGE_ATTRIBUTE: u32 = 784;
/// A missile charge's flight and explosion (dgmAttributeTypes):
/// `explosionDelay` 281 (its flight time, ms), `aimedLaunch` 644 (1: launched at the
/// target, Thunkers.cpp:734-740), and the four numbers `missile_factor` reads,
/// `aoeVelocity` 653, `aoeCloudSize` 654, `aoeDamageReductionFactor` 1353 and
/// `aoeDamageReductionSensitivity` 1354.
pub(crate) const EXPLOSION_DELAY_ATTRIBUTE: u32 = 281;
/// Cache 800004 `missileNeverDoesDamage`, set on the target's snowballs.
pub(crate) const MISSILE_NEVER_DOES_DAMAGE: u32 = 1075;
pub(crate) const AIMED_LAUNCH_ATTRIBUTE: u32 = 644;
pub(crate) const AOE_VELOCITY_ATTRIBUTE: u32 = 653;
pub(crate) const AOE_CLOUD_SIZE_ATTRIBUTE: u32 = 654;
pub(crate) const AOE_DAMAGE_REDUCTION_FACTOR_ATTRIBUTE: u32 = 1353;
pub(crate) const AOE_DAMAGE_REDUCTION_SENSITIVITY_ATTRIBUTE: u32 = 1354;
/// The character's `missileDamageMultiplier` 212: every missile's damage is scaled
/// by it (Ballistic Control Systems modify it, effect 763).
pub(crate) const MISSILE_DAMAGE_MULTIPLIER_ATTRIBUTE: u32 = 212;
/// godma's `electronicAttributes` (00109:998-1001): each ECM strength bonus a module
/// attacks with (`scanGravimetricStrengthBonus` 238, `scanLadarStrengthBonus` 239,
/// `scanMagnetometricStrengthBonus` 240, `scanRadarStrengthBonus` 241) and the
/// target's sensor strength it is matched against (`scanGravimetricStrength` 211,
/// `scanLadarStrength` 209, `scanMagnetometricStrength` 210, `scanRadarStrength`
/// 208). Its `propulsionAttributes` (00109:1002-1005) name strengths this data has
/// no attribute for; no runnable effect has a propulsion chance.
pub(crate) const ELECTRONIC_ATTRIBUTES: [(u32, u32); 4] = [(238, 211), (239, 209), (240, 210), (241, 208)];
/// A hull's evaluated combat numbers. Resonances are in the client's damage order:
/// EM, explosive, kinetic, thermal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HullProfile {
    pub shield_capacity: f64,
    pub shield_recharge_ms: f64,
    pub armor_hp: f64,
    pub hull_hp: f64,
    pub capacitor_capacity: f64,
    pub capacitor_recharge_ms: f64,
    pub shield_resonance: Damage,
    pub armor_resonance: Damage,
    pub hull_resonance: Damage,
    pub signature_radius: f64,
    pub scan_resolution: f64,
    pub max_target_range: f64,
    pub max_locked_targets: f64,
    pub cargo_capacity: f64,
    pub ore_hold_capacity: f64,
    /// Its sensor strengths, in `ELECTRONIC_ATTRIBUTES` order (an ECM's defence).
    pub sensor_strength: [f64; 4],
}
impl HullProfile {
    /// The numbers from `read` (an evaluated world or a type's base values). Every
    /// value must be finite and non-negative, and the two recharge times positive:
    /// the client divides by them (00109:1711).
    pub(crate) fn read(mut read: impl FnMut(u32) -> Result<f64>) -> Result<Self> {
        let mut resonances = |ids: [u32; 4]| -> Result<Damage> {
            Ok([read(ids[0])?, read(ids[1])?, read(ids[2])?, read(ids[3])?])
        };
        let shield_resonance = resonances(SHIELD_RESONANCE_ATTRIBUTES)?;
        let armor_resonance = resonances(ARMOR_RESONANCE_ATTRIBUTES)?;
        let hull_resonance = resonances(HULL_RESONANCE_ATTRIBUTES)?;
        let profile = Self {
            shield_capacity: read(SHIELD_CAPACITY_ATTRIBUTE)?,
            shield_recharge_ms: read(SHIELD_RECHARGE_ATTRIBUTE)?,
            armor_hp: read(ARMOR_HP_ATTRIBUTE)?,
            hull_hp: read(HP_ATTRIBUTE)?,
            capacitor_capacity: read(CAPACITOR_CAPACITY_ATTRIBUTE)?,
            capacitor_recharge_ms: read(CAPACITOR_RECHARGE_ATTRIBUTE)?,
            shield_resonance,
            armor_resonance,
            hull_resonance,
            signature_radius: read(SIGNATURE_RADIUS_ATTRIBUTE)?,
            scan_resolution: read(SCAN_RESOLUTION_ATTRIBUTE)?,
            max_target_range: read(MAX_TARGET_RANGE_ATTRIBUTE)?,
            max_locked_targets: read(MAX_LOCKED_TARGETS_ATTRIBUTE)?,
            cargo_capacity: read(crucysian_storage::item_moves::CARGO_CAPACITY_ATTRIBUTE)?,
            ore_hold_capacity: read(crucysian_storage::item_moves::ORE_HOLD_CAPACITY_ATTRIBUTE)?,
            sensor_strength: [
                read(ELECTRONIC_ATTRIBUTES[0].1)?,
                read(ELECTRONIC_ATTRIBUTES[1].1)?,
                read(ELECTRONIC_ATTRIBUTES[2].1)?,
                read(ELECTRONIC_ATTRIBUTES[3].1)?,
            ],
        };
        let scalars = [
            profile.shield_capacity,
            profile.armor_hp,
            profile.hull_hp,
            profile.capacitor_capacity,
            profile.signature_radius,
            profile.scan_resolution,
            profile.max_target_range,
            profile.max_locked_targets,
            profile.cargo_capacity,
            profile.ore_hold_capacity,
        ];
        let all = scalars.iter().chain(&profile.shield_resonance).chain(&profile.armor_resonance).chain(&profile.hull_resonance);
        ensure!(
            all.into_iter().all(|v| v.is_finite() && *v >= 0.0)
                && [profile.shield_recharge_ms, profile.capacitor_recharge_ms].iter().all(|v| v.is_finite() && *v > 0.0),
            "hull has unusable combat attributes"
        );
        Ok(profile)
    }
}

/// One seat's profile: its hull and motion, the pilot's own lock limit (the
/// character's `maxLockedTargets`, 192; the client takes the lower of the two,
/// 00964:705), its fitted modules, and the active effects it was evaluated with.
/// A seat with no pilot has no character limit and no modules.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CombatProfile {
    pub hull: HullProfile,
    pub character_max_locked_targets: f64,
    /// The pilot's `missileDamageMultiplier` (1 with no pilot).
    pub missile_damage_multiplier: f64,
    pub motion: Option<ShipMotion>,
    pub modules: BTreeMap<u64, ModuleProfile>,
    pub heat: HeatProfile,
    /// The `(module, effect)` pairs whose modifiers this profile includes.
    pub active: Vec<(u64, u32)>,
    /// The other ships' modules whose effects on this ship it includes.
    pub incoming: Vec<u64>,
}
impl CombatProfile {
    /// A hull with no pilot (dummies): its own limit is the only one.
    pub(crate) fn unpiloted(hull: HullProfile) -> Self {
        let character_max_locked_targets = hull.max_locked_targets;
        Self {
            hull,
            character_max_locked_targets,
            missile_damage_multiplier: 1.0,
            motion: None,
            modules: BTreeMap::new(),
            heat: HeatProfile::default(),
            active: Vec::new(),
            incoming: Vec::new(),
        }
    }
}
/// An effect another ship's module runs on this one (incoming
/// effects): the module's item and type, the effect, and its pilot's world, which
/// the module's values are read from on the worker.
#[derive(Clone)]
pub(crate) struct Incoming {
    pub item: u64,
    pub type_id: u32,
    pub effect: u32,
    pub source: IncomingSource,
}
#[derive(Clone)]
pub(crate) enum IncomingSource {
    World(Arc<DogmaWorld>),
    Entity(Arc<CombatProfile>),
}
impl IncomingSource {
    fn attribute(&self, item: u64, attribute: u32) -> Result<f64> {
        match self {
            Self::World(world) => world.attribute(item, attribute),
            Self::Entity(profile) => Ok(profile.modules.get(&item).and_then(|module| module.effect.as_ref())
                .context("entity source effect disappeared")?.value(attribute)),
        }
    }
}
impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incoming").field("item", &self.item).field("effect", &self.effect).finish_non_exhaustive()
    }
}

/// A fitted module's evaluated numbers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleProfile {
    pub item: u64,
    pub type_id: u32,
    pub flag: u32,
    pub online: bool,
    /// Its activatable default effect, if it has one.
    pub effect: Option<ModuleEffect>,
    /// The charge loaded in its slot as storage holds it, and when it is ready.
    pub charge: Option<ChargeProfile>,
    pub ready_at: Option<i64>,
    pub heat: ModuleHeat,
}
/// A module's default effect with the numbers a cycle reads, evaluated on the module.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleEffect {
    pub effect: u32,
    /// `effectName` (Activate and Deactivate name the effect, 00109:2031-2086).
    pub name: Box<[u8]>,
    /// None: the effect cannot be run (`EffectNotActivatible`).
    pub program: Option<Arc<EffectProgram>>,
    pub duration_ms: f64,
    pub capacitor_need: f64,
    pub range: f64,
    pub falloff: f64,
    pub tracking: f64,
    pub reactivation_delay_ms: f64,
    pub disallow_early_deactivation: bool,
    /// It runs one cycle for each press of its button.
    pub single_cycle: bool,
    /// Neither the module nor what it has loaded works in empire space.
    pub empire_banned: bool,
    /// How long after this cloak drops its ship cannot lock.
    pub targeting_delay_ms: f64,
    /// `optimalSigRadius` and `chargeRate` (turrets).
    pub optimal_signature_radius: f64,
    pub charge_rate: f64,
    /// Damage supplied by a turret with no configured ammunition groups.
    pub intrinsic_damage: Option<Damage>,
    pub mining: Option<MiningKind>,
    /// The module's values of every attribute the program's events read.
    pub values: Vec<(u32, f64)>,
}
impl ModuleEffect {
    pub(crate) fn value(&self, attribute: u32) -> f64 {
        self.values.iter().find(|(a, _)| *a == attribute).map_or(0.0, |(_, v)| *v)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MiningKind {
    Ore,
    DeepCore,
    Ice,
    Gas,
}

impl MiningKind {
    /// Ice and gas each take their harvester, mercoxit a deep core miner, other ore
    /// either laser.
    pub(crate) fn accepts(self, group: u32) -> bool {
        match group {
            GROUP_ICE => self == Self::Ice,
            GROUP_MERCOXIT => self == Self::DeepCore,
            GROUP_GAS_CLOUD => self == Self::Gas,
            _ => matches!(self, Self::Ore | Self::DeepCore),
        }
    }
}
/// A loaded charge: its type and quantity, and the values a cycle reads.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChargeProfile {
    /// The charge's item in the module's slot.
    pub item: u64,
    pub type_id: u32,
    pub quantity: u64,
    pub capacitor_bonus: f64,
    pub damage: Damage,
    /// The supported asteroid group and yield multiplier of a mining crystal.
    pub mining_specialty: Option<(u32, f64)>,
    /// Present for a crystal: it is not used up by a shot, and may wear.
    pub crystal: Option<Crystal>,
    /// Present for a missile in a launcher (`useMissiles`): what it flies as.
    pub missile: Option<Arc<MissileProfile>>,
}
/// A missile charge as its launcher fires it: the charge's own default
/// effect, which decides whether the launcher needs a target and what a cycle does
/// (`missileLaunching` 9, `LaunchMissile()`; 00877:1204-1214), its ball's size and
/// motion, its flight time and whether it is aimed, and its explosion's numbers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MissileProfile {
    pub program: Arc<EffectProgram>,
    pub radius: f64,
    pub mass: f64,
    pub agility: f64,
    pub max_velocity: f64,
    pub flight_ms: f64,
    pub aimed: bool,
    pub explosion_radius: f64,
    pub explosion_velocity: f64,
    pub reduction_factor: f64,
    pub reduction_sensitivity: f64,
    pub hp: f64,
    /// The radius in which a deployed probe keeps ships from entering warp.
    pub field_range: f64,
}
impl MissileProfile {
    /// A missile flies at what it is aimed at, a friend-or-foe one at what it picks;
    /// an interdiction probe stays where it is put. Nothing else is launched (bombs).
    pub(crate) fn launchable(&self) -> bool {
        self.program.targeted() || self.program.does(Event::LaunchFof) || self.is_probe()
    }
    pub(crate) fn is_probe(&self) -> bool { self.field_range > 0.0 && self.max_velocity == 0.0 }
}
/// A crystal's wear: whether it wears at all, the per-shot chance and
/// damage, its hit points and the damage it has now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Crystal {
    pub wears: bool,
    pub chance: f64,
    pub damage_per_shot: f64,
    pub hp: f64,
    pub damage: f64,
}

/// A profile as a worker hands it to the system task: the numbers, the world they
/// were read from (the next update compares against it) and the attribute changes
/// since `previous` that the pilot's godma is told.
pub(crate) struct ProfileUpdate {
    pub profile: Arc<CombatProfile>,
    pub world: Arc<DogmaWorld>,
    pub changes: Vec<DogmaAttributeDelta>,
}

/// The pilot's ship evaluated with `active` modules running and `incoming`
/// effects on it, read into a profile. An active effect's modifiers on its own
/// ship and pilot go into this world; those on its target go into the target's,
/// through the target's `incoming`: there the source module is an item of its own
/// with no location and no required skills, whose values are the module's
/// evaluated ones, so the target's stacking rules apply as to any modifier. A world
/// holds one pilot and every effect in it is that pilot's (`expand_effect`'s
/// ownership rule), so the item is entered under the target's pilot: with no
/// location and no skills, none of that pilot's own plans select it, and a target
/// plan reads no character. `previous` is
/// the world of the profile it replaces, if any: the ship's and its modules' values
/// that differ go into `changes` (the capacitor and shield charge are the seat's
/// own samples, never from here).
pub(crate) fn pilot_profile(
    base: &Arc<DogmaWorld>,
    snapshot: &DockedDogmaSnapshot,
    catalogs: &CatalogBundle,
    active: &[(u64, u32)],
    incoming: &[Incoming],
    previous: Option<&DogmaWorld>,
) -> Result<ProfileUpdate> {
    let (ship, character) = (snapshot.profile.ship_item_id, snapshot.profile.character_id);
    let mut programs = Vec::with_capacity(active.len());
    for &(module, effect) in active {
        let item = snapshot.ship_items.iter().find(|i| i.item.id == module).context("active module not fitted")?;
        let Compiled::Program(program) = compile_activation(catalogs, effect, u32::try_from(item.item.type_id)?)? else {
            anyhow::bail!("active effect {effect} is not runnable");
        };
        programs.push((module, program));
    }
    let mut change = FittingChange::default();
    for (module, program) in &programs {
        let plans = program.modifiers_on(false);
        if !plans.is_empty() {
            let environment = EffectEnvironment { item: *module, character, ship: Some(ship), target: None, other: None };
            change.add_effects.push((environment, program.effect, EffectKind::Active, plans));
        }
    }
    for effect in incoming {
        let Compiled::Program(program) = compile_activation(catalogs, effect.effect, effect.type_id)? else {
            anyhow::bail!("incoming effect {} is not runnable", effect.effect);
        };
        let plans = program.modifiers_on(true);
        if plans.is_empty() {
            continue;
        }
        let mut values = plans
            .iter()
            .map(|p| Ok((p.source_attribute, effect.source.attribute(effect.item, p.source_attribute)?)))
            .collect::<Result<Vec<_>>>()?;
        values.sort_by_key(|(attribute, _)| *attribute);
        values.dedup_by_key(|(attribute, _)| *attribute);
        let kind = catalogs.types.classify(u64::from(effect.type_id))?;
        change.add_items.push(DogmaItemFacts {
            item_id: effect.item,
            type_id: effect.type_id,
            owner_id: character,
            fitted_location: None,
            group_id: kind.group_id,
            category_id: kind.category_id,
            required_skills: BTreeSet::new(),
            instance_attributes: values,
        });
        let environment = EffectEnvironment { item: effect.item, character, ship: None, target: Some(ship), other: None };
        change.add_effects.push((environment, program.effect, EffectKind::Active, plans));
    }
    // Prop mods need no rule of their own: the speed factor is divided by the
    // ship's mass in the data (every ship's `massFactor`, effect 1171:
    // `CurrentShip..Afterburner->speedBoostFactorCalc PostDiv mass`, expressions
    // 3509 and 5087), so the module's `massAddition` reaches the factor through the
    // world's own dependencies (the mass rule, found in the data).
    let world = if change.add_effects.is_empty() { Arc::clone(base) } else { Arc::new(base.with_fitting(&change)?) };
    let mut profile = read_pilot(&world, snapshot, catalogs, active.to_vec())?;
    profile.incoming = incoming.iter().map(|i| i.item).collect();
    // A charge refresh can reuse the same immutable fitted world. Only the
    // profile needs reading when there are no new attributes to compare.
    let changes = match previous.filter(|old| !std::ptr::eq(*old, world.as_ref())) {
        Some(previous) => differences(previous, &world, snapshot)?,
        None => Vec::new(),
    };
    Ok(ProfileUpdate { profile: Arc::new(profile), world, changes })
}
/// The ship's and its modules' values one world has and the other does not.
fn differences(before: &DogmaWorld, after: &DogmaWorld, snapshot: &DockedDogmaSnapshot) -> Result<Vec<DogmaAttributeDelta>> {
    let items = std::iter::once(snapshot.profile.ship_item_id).chain(snapshot.ship_items.iter().map(|i| i.item.id));
    let mut deltas = Vec::new();
    for item in items {
        if !(before.contains(item) && after.contains(item)) {
            continue;
        }
        let mut attributes = before.affected_attributes(item);
        attributes.extend(after.affected_attribute_ids(item));
        attributes.sort_unstable();
        attributes.dedup();
        for attribute_id in attributes {
            // The seat's own values, which the pilot is told of as they change.
            if matches!(attribute_id, CHARGE_ATTRIBUTE | SHIELD_CHARGE_ATTRIBUTE | DAMAGE_ATTRIBUTE) {
                continue;
            }
            let (old_value, new_value) = (before.attribute(item, attribute_id)?, after.attribute(item, attribute_id)?);
            if old_value.to_bits() != new_value.to_bits() {
                deltas.push(DogmaAttributeDelta { item_id: item, attribute_id, old_value, new_value });
            }
        }
    }
    Ok(deltas)
}
/// The profile of a pilot's ship from its evaluated world.
fn read_pilot(world: &DogmaWorld, snapshot: &DockedDogmaSnapshot, catalogs: &CatalogBundle, active: Vec<(u64, u32)>) -> Result<CombatProfile> {
    let (ship, character) = (snapshot.profile.ship_item_id, snapshot.profile.character_id);
    let read = |attribute| world.attribute(ship, attribute);
    let motion = ShipMotion::read(read)?;
    let mut modules = BTreeMap::new();
    for item in &snapshot.ship_items {
        let Some(state) = crate::dogma_service::module_state(snapshot, item.item.id) else { continue };
        let type_id = u32::try_from(item.item.type_id)?;
        let module = |attribute| world.attribute(item.item.id, attribute);
        let loaded = snapshot.ship_items.iter().find(|c| c.flag_id == item.flag_id && c.item.id != item.item.id);
        let loaded_type = loaded.map(|c| u32::try_from(c.item.type_id)).transpose()?;
        let effect = match default_activation(catalogs, type_id)? {
            None => None,
            Some(effect) => {
                // The script in a warp disruption field generator decides what it does,
                // under the generator's own effect name (00877:1204-1214).
                let run = match loaded_type {
                    Some(script) if effect == WARP_FIELD_EFFECT => default_activation(catalogs, script)?.unwrap_or(effect),
                    _ => effect,
                };
                let program = match compile_activation(catalogs, run, type_id)? {
                    Compiled::Program(program) => Some(program),
                    Compiled::Unsupported => None,
                };
                let policy = catalogs.effects.activation_policy(run).context("effect policy missing")?;
                let empire_banned = match loaded_type.map(|charge| catalogs.dogma.type_override(charge, DISALLOW_IN_EMPIRE_SPACE)).transpose()?.flatten() {
                    Some(banned) => banned,
                    None => module(DISALLOW_IN_EMPIRE_SPACE)?,
                } != 0.0;
                let optional = |attribute: Option<u32>| attribute.map_or(Ok(0.0), &module);
                let intrinsic_damage = if program.as_ref().is_some_and(|program| {
                    program.events().any(|event| matches!(event, Event::Attack { .. }))
                }) {
                    intrinsic_turret_damage(catalogs, type_id, &module)?
                } else {
                    None
                };
                let mining = if program.as_ref().is_some_and(|program| program.at_end.contains(&Event::Mine)) {
                    let mut required = Vec::with_capacity(REQUIRED_SKILL_ATTRIBUTES.len());
                    for attribute in REQUIRED_SKILL_ATTRIBUTES {
                        required.extend(catalogs.dogma.type_override(type_id, attribute)?);
                    }
                    Some(if required.contains(&ICE_HARVESTING_SKILL) {
                        MiningKind::Ice
                    } else if required.contains(&DEEP_CORE_MINING_SKILL) {
                        MiningKind::DeepCore
                    } else if required.contains(&GAS_CLOUD_HARVESTING_SKILL) {
                        MiningKind::Gas
                    } else {
                        MiningKind::Ore
                    })
                } else {
                    None
                };
                // An ECM's strengths are read with its events' attributes.
                let values = match &program {
                    Some(program) => {
                        let ecm = program.policy.electronic_chance.then_some(ELECTRONIC_ATTRIBUTES.map(|(a, _)| a));
                        let mining = program.at_end.contains(&Event::Mine)
                            .then_some(crate::dogma_service::activation::SPECIALTY_MINING_AMOUNT_ATTRIBUTE);
                        program.read_attributes().chain(ecm.into_iter().flatten()).chain(mining)
                            .map(|a| Ok((a, module(a)?))).collect::<Result<_>>()?
                    }
                    None => Vec::new(),
                };
                Some(ModuleEffect {
                    effect,
                    name: catalogs.dogma.effect_name(effect)?.context("effect name missing")?.as_bytes().into(),
                    duration_ms: optional(policy.duration)?,
                    capacitor_need: optional(policy.discharge)?,
                    range: optional(policy.range)?,
                    falloff: optional(policy.falloff)?,
                    tracking: optional(policy.tracking)?,
                    reactivation_delay_ms: module(REACTIVATION_DELAY_ATTRIBUTE)?,
                    disallow_early_deactivation: module(DISALLOW_EARLY_DEACTIVATION_ATTRIBUTE)? != 0.0,
                    single_cycle: module(DISALLOW_REPEATING_ACTIVATION)? != 0.0,
                    empire_banned,
                    targeting_delay_ms: module(CLOAKING_TARGETING_DELAY)?,
                    optimal_signature_radius: module(OPTIMAL_SIGNATURE_RADIUS_ATTRIBUTE)?,
                    charge_rate: module(CHARGE_RATE_ATTRIBUTE)?,
                    intrinsic_damage,
                    mining,
                    values,
                    program,
                })
            }
        };
        let launcher = effect.as_ref().is_some_and(|e| e.effect == EFFECT_USE_MISSILES);
        let charge = loaded
            .map(|c| -> Result<ChargeProfile> {
                let value = |attribute| world.attribute(c.item.id, attribute);
                let charge_type = u32::try_from(c.item.type_id)?;
                let missile = if launcher { read_missile(catalogs, charge_type, value)?.map(Arc::new) } else { None };
                let harmless = missile.is_some() && value(MISSILE_NEVER_DOES_DAMAGE)? != 0.0;
                let ore_group = value(CRYSTAL_ORE_GROUP)? as u32;
                let mining_specialty = if ore_group == 0 {
                    None
                } else {
                    Some((ore_group, value(CRYSTAL_YIELD_MULTIPLIER)?))
                };
                let crystal = match catalogs.dogma.type_override(charge_type, CRYSTALS_GET_DAMAGED_ATTRIBUTE)? {
                    None => None,
                    Some(_) => Some(Crystal {
                        wears: value(CRYSTALS_GET_DAMAGED_ATTRIBUTE)? != 0.0,
                        chance: value(CRYSTAL_VOLATILITY_CHANCE_ATTRIBUTE)?,
                        damage_per_shot: value(CRYSTAL_VOLATILITY_DAMAGE_ATTRIBUTE)?,
                        hp: value(HP_ATTRIBUTE)?,
                        damage: value(DAMAGE_ATTRIBUTE)?,
                    }),
                };
                Ok(ChargeProfile {
                    item: c.item.id,
                    type_id: charge_type,
                    crystal,
                    missile,
                    quantity: c.item.quantity,
                    capacitor_bonus: value(CAPACITOR_BONUS_ATTRIBUTE)?,
                    damage: if harmless { [0.0; 4] } else { read_weapon_damage(value)? },
                    mining_specialty,
                })
            })
            .transpose()?;
        modules.insert(item.item.id, ModuleProfile {
            item: item.item.id,
            type_id,
            flag: item.flag_id,
            online: state.online,
            effect,
            charge,
            ready_at: state.ready_at,
            heat: ModuleHeat::read(catalogs, type_id, state.damage, module)?,
        });
    }
    Ok(CombatProfile {
        hull: HullProfile::read(read)?,
        character_max_locked_targets: world.attribute(character, MAX_LOCKED_TARGETS_ATTRIBUTE)?,
        missile_damage_multiplier: world.attribute(character, MISSILE_DAMAGE_MULTIPLIER_ATTRIBUTE)?,
        motion: Some(motion),
        modules,
        heat: HeatProfile::read(read, |attribute| world.attribute(character, attribute), &snapshot.skills)?,
        active,
        incoming: Vec::new(),
    })
}
fn read_weapon_damage(value: impl Fn(u32) -> Result<f64>) -> Result<Damage> {
    let mut damage = [0.0; 4];
    for (amount, attribute) in damage.iter_mut().zip(CHARGE_DAMAGE_ATTRIBUTES) {
        *amount = value(attribute)?;
    }
    Ok(damage)
}

fn intrinsic_turret_damage(
    catalogs: &CatalogBundle,
    type_id: u32,
    value: impl Fn(u32) -> Result<f64>,
) -> Result<Option<Damage>> {
    let damage = read_weapon_damage(value)?;
    if !damage.iter().any(|amount| *amount > 0.0) {
        return Ok(None);
    }
    for attribute in crate::fitting::charges::CHARGE_GROUPS {
        if catalogs.dogma.type_override(type_id, attribute)?.is_some_and(|group| group > 0.0) {
            return Ok(None);
        }
    }
    Ok(Some(damage))
}

/// A launcher's loaded charge as a missile: its default effect's program and its
/// evaluated flight numbers (skills reach them through the world). The ball's
/// radius and mass are the type row's, as a hull's are (`ship_instance`). None
/// when the charge's effect cannot be run.
pub(crate) fn read_missile(catalogs: &CatalogBundle, charge_type: u32, value: impl Fn(u32) -> Result<f64>) -> Result<Option<MissileProfile>> {
    let Some(effect) = default_activation(catalogs, charge_type)? else { return Ok(None) };
    let Compiled::Program(program) = compile_activation(catalogs, effect, charge_type)? else { return Ok(None) };
    let columns = catalogs.types.columns(u64::from(charge_type))?;
    Ok(Some(MissileProfile {
        program,
        radius: columns.radius,
        mass: columns.mass,
        agility: value(AGILITY_ATTRIBUTE)?,
        max_velocity: value(MAX_VELOCITY_ATTRIBUTE)?,
        flight_ms: value(EXPLOSION_DELAY_ATTRIBUTE)?,
        aimed: value(AIMED_LAUNCH_ATTRIBUTE)? != 0.0,
        explosion_radius: value(AOE_CLOUD_SIZE_ATTRIBUTE)?,
        explosion_velocity: value(AOE_VELOCITY_ATTRIBUTE)?,
        reduction_factor: value(AOE_DAMAGE_REDUCTION_FACTOR_ATTRIBUTE)?,
        reduction_sensitivity: value(AOE_DAMAGE_REDUCTION_SENSITIVITY_ATTRIBUTE)?,
        hp: value(HP_ATTRIBUTE)?,
        field_range: value(WARP_FIELD_RANGE)?,
    }))
}
