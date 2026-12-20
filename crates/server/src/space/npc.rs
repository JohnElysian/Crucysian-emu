//! Immutable entity templates prepared before a system owner starts.
use super::{combat::{CombatProfile, HullProfile, heat::ModuleHeat, profile::{self, ChargeProfile, ModuleEffect, ModuleProfile}}, loot::{Loot, LootCatalog, Salvage, Subject}, loss::DebrisType, statics::OWNER_SYSTEM};
use crate::dogma_service::{self as dogma, CatalogBundle, EnvironmentItem, activation::{Compiled, EffectProgram, Event, compile_activation}};
use anyhow::{Context, Result, ensure};
use crucysian_domain::text::name_key;
use crucysian_storage::{Storage, customs::Forbidden, space::NpcTypeRow};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Copy)]
pub(super) struct Settings {
    pub spawn_max: u32,
    pub system_max: usize,
    pub sentry_range: f64,
    pub concord_delays: [u64; 6],
    pub concord_hold: u64,
    pub wave_max: u32,
}
impl Settings {
    pub(super) fn new(limits: &crucysian_domain::limits::ServerLimits) -> Result<Self> {
        ensure!(limits.npc_spawn_max > 0 && limits.npc_max_per_system >= limits.npc_spawn_max as usize
            && limits.sentry_engage_range_m.is_finite() && limits.sentry_engage_range_m > 0.0
            && limits.wave_max > 0, "invalid NPC limits");
        Ok(Self {
            spawn_max: limits.npc_spawn_max, system_max: limits.npc_max_per_system,
            sentry_range: limits.sentry_engage_range_m,
            concord_delays: limits.concord_response_delay_seconds,
            concord_hold: limits.concord_hold_seconds, wave_max: limits.wave_max,
        })
    }
}

pub(super) const CONCORD: u64 = 1_000_125;
/// CONCORD's frigate, cruiser and battleship.
pub(super) const OFFICER: u32 = 3863;
pub(super) const CAPTAIN: u32 = 3885;
pub(super) const COMMANDER: u32 = 11125;
pub(super) const JAM: u32 = 3710;
pub(super) const SCRAM: u32 = 3713;
pub(super) const WEB: u32 = 3714;
/// `entityCapacitorDrain`: CONCORD's energy drain.
pub(super) const DRAIN: u32 = 1872;
/// `entityTargetJam`: a pirate's ECM.
pub(super) const ENTITY_JAM: u32 = 1871;
/// Build 360229 only displays an entity as hostile at 1 or higher (00433:1716).
const ENTITY_BRACKET_COLOUR: u32 = 798;
/// A pirate's electronic warfare and its own repairs, with the attribute that says how
/// likely each is to be used once per its own cycle time (`npcUsageChanceAttributeID`
/// and `npcActivationChanceAttributeID`, cache 800005). A repair's is the chance that it
/// is put off (01750, 800004: "Chance that an entity will delay ...").
const PIRATE_EFFECTS: [(u32, u32); 7] =
    [(563, 504), (575, 512), (ENTITY_JAM, 930), (DRAIN, 931), (1878, 932), (1877, 933), (1879, 935)];
const REPAIRS: [(u32, u32); 8] =
    [(876, 639), (2192, 1006), (2193, 1007), (2194, 1008), (878, 638), (2195, 1009), (2196, 1010), (2197, 1011)];
/// `entityEquipmentMin` and `Max`, and `entityLootCountMin` and `Max`.
const EQUIPMENT: [u32; 2] = [456, 457];
const LOOT_STACKS: [u32; 2] = [250, 251];
/// A CONCORD ship locks at least this fast. The Commander's own 60 takes 15 seconds
/// to lock a battleship and 37 a frigate, and the fight is over before it fires.
const CONCORD_SCAN_RESOLUTION: f64 = 1000.0;
const CONCORD_GROUP: u32 = 301;
/// `const.groupPoliceDrone`, `groupFactionDrone` and `groupCustomsOfficial`.
const POLICE_GROUP: u32 = 182;
const NAVY_GROUP: u32 = 288;
const CUSTOMS_GROUP: u32 = 446;
/// How the names of each faction's police, navy and customs ships begin.
const FORCE_NAMES: [(u64, [&str; 3]); 7] = [
    (500_001, ["Caldari Police", "Caldari Navy", "Caldari Customs"]),
    (500_002, ["Minmatar Security", "Republic Fleet", "Minmatar Customs"]),
    (500_003, ["Amarr Surveillance", "Imperial Navy", "Amarr Customs"]),
    (500_004, ["Gallente Police", "Federation Navy", "Gallente Customs"]),
    (500_006, ["CONCORD SWAT", "DED Army", "CONCORD Customs"]),
    (500_007, ["Ammatar Surveillance", "Ammatar Navy", "Ammatar Customs"]),
    (500_008, ["Khanid Surveillance", "Khanid Navy", "Khanid Customs"]),
];
/// `contrabandScanChance`, `contrabandDetectionChance` and `entityFactionLoss`.
const SCAN_CHANCE: u32 = 725;
const DETECTION_CHANCE: u32 = 723;
const FACTION_LOSS: u32 = 562;
/// `const.groupWreck`, and how hard a wreck is to salvage (`accessDifficulty`).
const WRECK_GROUP: u32 = 186;
const ACCESS_DIFFICULTY: u32 = 901;
const SENTRY_GROUP: u32 = 99;
use crate::missions::catalog::{DEFENCE_GROUP, installation_group};
const TURRET: u32 = 10;
pub(super) const ENTITY_LAUNCHER: u32 = 569;
const ENTITY_MISSILE: u32 = 507;
const FLY_RANGE: u32 = 416;
/// `entityCruiseSpeed`: the speed an entity flies at when not chasing.
const CRUISE_SPEED: u32 = 508;
/// `entityChaseMaxDistance`: how far beyond its orbit a target may be before the
/// entity chases it at full speed.
const CHASE_DISTANCE: u32 = 665;
const ATTACK_RANGE: u32 = 247;
const OVERVIEW_HULL: u32 = 1766;
/// `entityKillBounty` (01750:1363): the ISK CONCORD pays for the kill.
const KILL_BOUNTY: u32 = 481;
// Entity missile modifiers in cache 800004. The default multiplier is one.
const MISSILE_MULTIPLIERS: [(u32, u32); 4] = [(37, 645), (281, 646), (654, 858), (653, 859)];
const PIRATE_FACTIONS: [&str; 5] = ["Angel Cartel", "Blood Raider", "Guristas", "Sansha", "Serpentis"];

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Request {
    Spawn { subject: String, mix: bool, fleet: bool },
    Wave(u32),
    Concord,
    Clear,
    ClearWrecks,
    Nuke,
    Teleport(String),
    Speed(f64),
    Boom,
}

pub(super) struct NpcType {
    pub id: u32,
    pub group: u32,
    pub name: String,
    pub owner: Option<u64>,
    pub pirate: bool,
    pub faction: Option<&'static str>,
    pub tier: usize,
    pub asteroid: bool,
    pub radius: f32,
    pub mass: f64,
    pub agility: f32,
    pub speed: f32,
    /// Its cruise speed as a fraction of `speed` (1 without a cruise speed).
    pub cruise: f32,
    /// How far beyond `orbit` a target makes it chase at full speed (0: never).
    pub chase: f32,
    pub orbit: f32,
    pub acquire: f64,
    pub profile: CombatProfile,
    pub wreck: DebrisType,
    pub stationary: bool,
    /// How likely each of its effects is to be used per its own cycle time; one not
    /// here always is.
    pub chances: BTreeMap<u32, f64>,
    pub loot: Loot,
    /// The kill's bounty in hundredths of ISK (0: none).
    pub bounty_minor: i64,
    /// How likely a customs officer is to search a ship, and to find each stack of
    /// contraband in it.
    pub scan_chance: f64,
    pub detection: f64,
    /// What its faction's standing loses to whoever destroys it.
    pub faction_loss: f64,
}

/// One faction's ships that keep its law: a frigate, cruiser and battleship of its
/// police and of its navy, and the two customs ships at its gates.
#[derive(Default)]
pub(super) struct Forces {
    pub police: Vec<Arc<NpcType>>,
    pub navy: Vec<Arc<NpcType>>,
    pub customs: Vec<Arc<NpcType>>,
}

#[derive(Default)]
pub(super) struct NpcCatalog {
    types: BTreeMap<u32, Arc<NpcType>>,
    names: Vec<(u32, String, String)>,
    pub pirates: Vec<Arc<NpcType>>,
    encounter_ships: BTreeMap<(&'static str,usize),Vec<Arc<NpcType>>>,
    pub belt_rats: BTreeMap<&'static str, Vec<Arc<NpcType>>>,
    pub faction_owners: BTreeMap<u64, u64>,
    pub forces: BTreeMap<u64, Forces>,
    /// What each faction forbids.
    contraband: BTreeMap<u64, Arc<Forbidden>>,
    /// What salvaging each wreck type is like, and the container its contents stay in.
    pub salvage: BTreeMap<u32, Salvage>,
}

/// An entity's cruise speed as a fraction of its full speed, in (0, 1].
fn cruise_fraction(cruise: f64, speed: f64) -> f32 {
    if cruise > 0.0 && speed > 0.0 { (cruise / speed).min(1.0) as f32 } else { 1.0 }
}
fn value(catalogs: &CatalogBundle, ty: u32, attribute: u32) -> Result<f64> {
    Ok(catalogs.dogma.type_base_or_default(ty, attribute)?.unwrap_or(0.0))
}
/// A bounty in ISK as hundredths; nothing for a missing, negative or absurd value.
fn bounty_minor(isk: f64) -> i64 {
    if isk.is_finite() && isk > 0.0 && isk < 1.0e12 { (isk * 100.0).round() as i64 } else { 0 }
}
fn multiplier(catalogs: &CatalogBundle, ty: u32, attribute: u32) -> Result<f64> {
    Ok(catalogs.dogma.type_base_or_default(ty, attribute)?.unwrap_or(1.0))
}
fn damage(catalogs: &CatalogBundle, ty: u32, multiplier: f64) -> Result<[f64; 4]> {
    let mut result = [0.0; 4];
    for (value_out, attribute) in result.iter_mut().zip(profile::CHARGE_DAMAGE_ATTRIBUTES) {
        *value_out = value(catalogs, ty, attribute)? * multiplier;
    }
    Ok(result)
}

fn module(
    catalogs: &CatalogBundle,
    ty: u32,
    program: Arc<EffectProgram>,
    charge: Option<ChargeProfile>,
) -> Result<ModuleProfile> {
    let read = |attribute| value(catalogs, ty, attribute);
    let optional = |attribute: Option<u32>| attribute.map(read).transpose().map(|v| v.unwrap_or(0.0));
    let mut values = Vec::new();
    let strengths = profile::ELECTRONIC_ATTRIBUTES.map(|(strength, _)| strength);
    let strengths = strengths.into_iter().filter(|_| program.policy.electronic_chance);
    for attribute in program.read_attributes().chain(program.modifiers.iter().map(|plan| plan.source_attribute)).chain(strengths) {
        values.push((attribute, read(attribute)?));
    }
    let duration_ms = optional(program.policy.duration)?;
    ensure!(duration_ms.is_finite() && duration_ms > 0.0, "effect {} on {ty} has no cycle time", program.effect);
    let profile = ModuleEffect {
        effect: program.effect,
        name: program.name.clone(),
        duration_ms,
        capacitor_need: optional(program.policy.discharge)?,
        range: optional(program.policy.range)?,
        falloff: optional(program.policy.falloff)?,
        tracking: optional(program.policy.tracking)?,
        optimal_signature_radius: read(profile::OPTIMAL_SIGNATURE_RADIUS_ATTRIBUTE)?.max(1.0),
        charge_rate: 0.0,
        intrinsic_damage: None,
        mining: None,
        reactivation_delay_ms: 0.0,
        disallow_early_deactivation: false,
        single_cycle: false,
        empire_banned: false,
        targeting_delay_ms: 0.0,
        values,
        program: Some(program),
    };
    Ok(ModuleProfile { item: 0, type_id: ty, flag: 0, online: true, effect: Some(profile), charge, ready_at: None, heat: ModuleHeat::default() })
}

/// CONCORD and the customs have the same few effects to hold a ship with.
fn keeps_law(group: u32) -> bool { matches!(group, CONCORD_GROUP | CUSTOMS_GROUP) }

fn arm(catalogs: &CatalogBundle, row: &NpcTypeRow, effect: u32) -> Result<Option<ModuleProfile>> {
    let Compiled::Program(program) = compile_activation(catalogs, effect, row.id)? else { return Ok(None) };
    let mut program = program.as_ref().clone();
    let charge = match effect {
        TURRET => Some(ChargeProfile {
            item: 0, type_id: row.id, quantity: 1, capacitor_bonus: 0.0,
            damage: damage(catalogs, row.id, 1.0)?, mining_specialty: None, crystal: None, missile: None,
        }),
        ENTITY_LAUNCHER => {
            let id = value(catalogs, row.id, ENTITY_MISSILE)? as u32;
            if id == 0 || catalogs.types.classify(u64::from(id)).is_err() {
                return Ok(None);
            }
            let Some(mut missile) = profile::read_missile(catalogs, id, |attr| value(catalogs, id, attr))? else { return Ok(None) };
            if !missile.program.events().any(|event| *event == Event::LaunchMissile) {
                return Ok(None);
            }
            for (attribute, factor_attribute) in MISSILE_MULTIPLIERS {
                let factor = multiplier(catalogs, row.id, factor_attribute)?;
                match attribute {
                    37 => missile.max_velocity *= factor,
                    281 => missile.flight_ms *= factor,
                    654 => missile.explosion_radius *= factor,
                    653 => missile.explosion_velocity *= factor,
                    _ => unreachable!(),
                }
            }
            if missile.flight_ms <= 0.0 || missile.max_velocity <= 0.0 || missile.mass <= 0.0 {
                return Ok(None);
            }
            program.policy.guid = missile.program.policy.guid.clone();
            Some(ChargeProfile {
                item: 0, type_id: id, quantity: 1, capacitor_bonus: 0.0,
                damage: if value(catalogs, id, profile::MISSILE_NEVER_DOES_DAMAGE)? > 0.0 { [0.0; 4] }
                    else { damage(catalogs, id, multiplier(catalogs, row.id, profile::MISSILE_DAMAGE_MULTIPLIER_ATTRIBUTE)?)? },
                mining_specialty: None, crystal: None, missile: Some(Arc::new(missile)),
            })
        }
        _ => {
            if keeps_law(row.group) {
                // The three CONCORD chances are certain in this publication.
                program.policy.range_chance = false;
                program.policy.electronic_chance = false;
                program.policy.propulsion_chance = false;
            }
            // An entity's own effect acts on itself: its hull is the module.
            for event in program.at_start.iter_mut().chain(&mut program.at_end) {
                if let Event::Increment { env, .. } | Event::Decrement { env, .. } = event && *env == EnvironmentItem::SelfItem {
                    *env = EnvironmentItem::Ship;
                }
            }
            None
        }
    };
    if program.policy.duration.is_none() && effect == ENTITY_LAUNCHER {
        program.policy.duration = Some(506);
    }
    let duration = program.policy.duration.map(|attribute| value(catalogs, row.id, attribute)).transpose()?.unwrap_or(0.0);
    // The target has moving entities with targetAttack and a zero shot period.
    // They can still be placed and targeted. They have no runnable turret.
    if !duration.is_finite() || duration <= 0.0 { return Ok(None); }
    let mut module = module(catalogs, row.id, Arc::new(program), charge)?;
    if let Some(missile) = module.charge.as_ref().and_then(|charge| charge.missile.as_ref()) {
        let numbers = module.effect.as_mut().expect("armed launcher");
        numbers.range = missile.max_velocity * missile.flight_ms / 1000.0;
        numbers.falloff = 0.0;
    }
    Ok(Some(module))
}

impl NpcCatalog {
    pub(super) fn load(storage: &Storage, catalogs: &CatalogBundle) -> Result<Self> {
        let (rows, factions) = storage.npc_catalog_rows()?;
        let wrecks = storage.combat_wreck_types()?;
        let wrecks = wrecks.iter().filter(|row| row.group_id == WRECK_GROUP)
            .map(|row| (row.name.as_str(), row.type_id)).collect::<BTreeMap<_, _>>();
        let fallback = *wrecks.get("Wreck").context("generic wreck missing")?;
        let mut catalog = Self::default();
        catalog.faction_owners.extend(factions.iter().map(|(id, _, owner)| (*id, *owner)));
        let mut drops = LootCatalog::load(storage, catalogs)?;
        for (name, wreck) in &wrecks {
            catalog.salvage.insert(*wreck, drops.salvage(name, value(catalogs, *wreck, ACCESS_DIFFICULTY)?));
        }
        let mut skipped = 0;
        let mut missing_weapons = 0;
        for row in rows {
            let speed = value(catalogs, row.id, dogma::MAX_VELOCITY_ATTRIBUTE)?;
            // The sentry group also contains a mobile carrier (27765).
            // Preserve its movement and the GM ship catalog.
            let installation = installation_group(row.group) && speed <= 0.0;
            let stationary = row.group == SENTRY_GROUP || installation;
            if !stationary && (!row.graphic || speed <= 0.0) { continue; }
            let effects = catalogs.dogma.effects_for_type(row.id)?;
            if !installation && !effects.iter().any(|effect| matches!(effect.effect_id, TURRET | ENTITY_LAUNCHER)) { continue; }
            let build = (|| -> Result<NpcType> {
                let columns = catalogs.types.columns(u64::from(row.id))?;
                ensure!(columns.radius > 0.0 && (stationary || columns.mass > 0.0), "invalid entity geometry");
                let group = name_key(&row.group_name);
                let faction = PIRATE_FACTIONS.into_iter().find(|name| group.contains(&name_key(name)));
                let owner = if row.group == CONCORD_GROUP { Some(CONCORD) } else {
                    factions.iter().filter(|(_, name, _)| {
                        let key = name_key(name);
                        group.contains(&key) || faction.is_some_and(|prefix| key.starts_with(&name_key(prefix)))
                    }).max_by_key(|(_, name, _)| name.len()).map(|(_, _, owner)| *owner)
                };
                let pirate = group.starts_with("asteroid ") || group.starts_with("deadspace ")
                    || ["commander", "officer", "sleeper", "incursion", "rogue drone"].iter().any(|name| group.contains(name));
                let tier = if group.contains("battlecruiser") { 3 } else if group.contains("destroyer") { 1 }
                    else if group.contains("battleship") { 4 } else if group.contains("cruiser") { 2 }
                    else { match value(catalogs, row.id, OVERVIEW_HULL)? as u32 { 26 => 2, 27 => 4, 420 => 1, 419 => 3, _ => 0 } };
                let mut reach: f64 = 0.0;
                let mut modules = BTreeMap::new();
                let mut chances = BTreeMap::new();
                for effect in effects.iter().map(|effect| effect.effect_id) {
                    if installation && row.group != DEFENCE_GROUP { continue; }
                    // Battery profiles also list a dummy targetAttack with
                    // no damage. Never start its empty, hours-long cycle.
                    if row.group == DEFENCE_GROUP && effect == TURRET
                        && damage(catalogs, row.id, 1.0)?.iter().all(|v| *v == 0.0) { continue; }
                    let weapon = matches!(effect, TURRET | ENTITY_LAUNCHER);
                    if !weapon && keeps_law(row.group) {
                        if !matches!(effect, JAM | SCRAM | WEB | DRAIN) { continue; }
                    } else if !weapon {
                        let of = |(_, attribute): &(u32, u32)| value(catalogs, row.id, *attribute);
                        let chance = if let Some(used) = PIRATE_EFFECTS.iter().find(|(id, _)| *id == effect) { of(used)? }
                            else if let Some(delayed) = REPAIRS.iter().find(|(id, _)| *id == effect) { 1.0 - of(delayed)? }
                            else { continue };
                        if chance <= 0.0 { continue; }
                        chances.insert(effect, chance);
                    }
                    match arm(catalogs, &row, effect)? {
                        Some(module) => {
                            let numbers = module.effect.as_ref().expect("armed module");
                            if weapon || keeps_law(row.group) { reach = reach.max(numbers.range + numbers.falloff); }
                            modules.insert(u64::from(effect), module);
                        }
                        None => missing_weapons += 1,
                    }
                }
                let read = |attribute| value(catalogs, row.id, attribute);
                let mut hull = HullProfile::read(|attribute| {
                    let v = read(attribute)?;
                    Ok(match attribute {
                        dogma::SHIELD_RECHARGE_ATTRIBUTE | dogma::CAPACITOR_RECHARGE_ATTRIBUTE => v.max(1.0),
                        dogma::SIGNATURE_RADIUS_ATTRIBUTE if v <= 0.0 => columns.radius,
                        dogma::MAX_LOCKED_TARGETS_ATTRIBUTE => v.max(1.0),
                        _ => v,
                    })
                })?;
                if row.group == CONCORD_GROUP { hull.scan_resolution = hull.scan_resolution.max(CONCORD_SCAN_RESOLUTION); }
                let range = read(ATTACK_RANGE)?;
                let acquire = if stationary && range <= 0.0 { reach } else { range };
                hull.max_target_range = hull.max_target_range.max(acquire).max(reach).max(1.0);
                let orbit = read(FLY_RANGE)?;
                let orbit = if orbit <= 0.0 { 500.0 } else { orbit };
                let orbit = if reach > 0.0 && orbit >= reach { reach * 0.9 } else { orbit };
                let size = match tier { 0 | 1 => "Small", 2 | 3 => "Medium", _ => "Large" };
                let size = if group.contains("officer") { "Officer" } else if group.contains("commander") { "Commander" } else { size };
                let family = if row.group == CONCORD_GROUP { Some("CONCORD") } else {
                    faction.map(|faction| match faction {
                        "Angel Cartel" => "Angel",
                        "Sansha" => "Sansha",
                        other => other,
                    })
                };
                let ty = family.and_then(|name| wrecks.get(format!("{name} {size} Wreck").as_str()).copied()).unwrap_or(fallback);
                let wreck = DebrisType { type_id: ty, radius: catalogs.types.columns(u64::from(ty))?.radius as f32 };
                let loot = drops.of(&Subject {
                    name: &row.name, group: &group, tier,
                    equipment: [read(EQUIPMENT[0])?, read(EQUIPMENT[1])?], stacks: [read(LOOT_STACKS[0])?, read(LOOT_STACKS[1])?],
                });
                let mut profile = CombatProfile::unpiloted(hull);
                profile.modules = modules;
                Ok(NpcType {
                    id: row.id, group: row.group, name: row.name.clone(), owner,
                    pirate, faction, tier, asteroid: group.starts_with("asteroid "),
                    radius: columns.radius as f32, mass: columns.mass, speed: speed as f32,
                    agility: match read(dogma::AGILITY_ATTRIBUTE)? { v if v > 0.0 => v as f32, _ => 1.0 },
                    cruise: cruise_fraction(read(CRUISE_SPEED)?, speed),
                    chase: read(CHASE_DISTANCE)?.max(0.0) as f32,
                    orbit: orbit as f32, acquire, profile, wreck, stationary, chances, loot,
                    bounty_minor: bounty_minor(read(KILL_BOUNTY)?),
                    scan_chance: read(SCAN_CHANCE)?, detection: read(DETECTION_CHANCE)?, faction_loss: read(FACTION_LOSS)?,
                })
            })();
            let ty = match build {
                Ok(ty) => Arc::new(ty),
                Err(error) if row.group == SENTRY_GROUP || matches!(row.id, OFFICER | CAPTAIN | COMMANDER) => return Err(error.context(format!("required entity {}", row.id))),
                Err(_) => { skipped += 1; continue; }
            };
            if ty.asteroid && let Some(faction) = ty.faction {
                let name = name_key(&row.group_name);
                if !["commander", "officer", "hauler"].iter().any(|kind| name.contains(kind)) {
                    catalog.belt_rats.entry(faction).or_default().push(Arc::clone(&ty));
                }
            }
            if !ty.stationary {
                catalog.names.push((ty.id, ty.name.clone(), name_key(&ty.name)));
                // Some armed story actors, including the Guristas Battleship
                // Vessel, have a bounty but a neutral overview bracket. Keep
                // their actual type available outside hostile spawn pools.
                if ty.pirate && value(catalogs, ty.id, ENTITY_BRACKET_COLOUR)? >= 1.0
                    && ty.profile.modules.values().any(|m| m.charge.as_ref().is_some_and(|c| c.damage.iter().any(|v| *v > 0.0))) {
                    let group=name_key(&row.group_name);
                    if let Some(faction)=ty.faction && group.starts_with("deadspace ") && ty.bounty_minor>0
                        && !["commander","officer","hauler","overseer","structure"].iter().any(|s|group.contains(s)) {
                        catalog.encounter_ships.entry((faction,ty.tier)).or_default().push(Arc::clone(&ty));
                    }
                    catalog.pirates.push(Arc::clone(&ty));
                }
            }
            catalog.types.insert(ty.id, ty);
        }
        for id in [OFFICER, CAPTAIN, COMMANDER] {
            ensure!(catalog.types.contains_key(&id), "required entity {id} missing");
        }
        for id in [1194, 3739, 3740, 3741, 3742, 3743] {
            ensure!(catalog.types.get(&id).is_some_and(|ty| ty.profile.modules.contains_key(&u64::from(TURRET))), "required gate sentry weapon {id} missing");
        }
        for ships in catalog.encounter_ships.values_mut(){
            ships.sort_by_key(|ship|(ship.bounty_minor,ship.id));
        }
        catalog.contraband = storage.contraband()?;
        catalog.raise_forces();
        eprintln!("NPC catalog: {} moving types, {} armed pirates, {skipped} unusable types, {missing_weapons} unsupported weapon records", catalog.names.len(), catalog.pirates.len());
        Ok(catalog)
    }

    /// Each faction's forces, by their ships' names: of the police and navy those with
    /// more than guns, and of the customs the lightest and the heaviest.
    fn raise_forces(&mut self) {
        let of = |group: u32, name: &str| {
            let mut ships: Vec<_> = self.types.values().filter(|ty| ty.group == group && ty.name.starts_with(name)).cloned().collect();
            ships.sort_by(|a, b| a.profile.hull.hull_hp.total_cmp(&b.profile.hull.hull_hp));
            ships
        };
        let fighters = |mut ships: Vec<Arc<NpcType>>| { ships.retain(|ty| ty.profile.modules.len() > 1); ships };
        self.forces = FORCE_NAMES.into_iter().map(|(faction, [police, navy, customs])| {
            let customs = of(CUSTOMS_GROUP, customs);
            let customs = customs.first().into_iter().chain(customs.iter().skip(1).next_back()).cloned().collect();
            (faction, Forces { police: fighters(of(POLICE_GROUP, police)), navy: fighters(of(NAVY_GROUP, navy)), customs })
        }).collect();
    }
    /// What a faction forbids, if anything.
    pub(super) fn forbidden(&self, faction: u64) -> Option<&Arc<Forbidden>> { self.contraband.get(&faction) }

    pub(super) fn get(&self, id: u32) -> Option<Arc<NpcType>> { self.types.get(&id).cloned() }
    pub(super) fn encounter_type(&self, faction:&'static str, tier:usize, level:u8, seed:u64)->Option<Arc<NpcType>>{
        let ceiling=[12_000i64,65_000,210_000,925_000,1_600_000][usize::from(level-1)]*100;
        for rank in (0..=tier).rev(){
            if let Some(pool)=self.encounter_ships.get(&(faction,rank)){
                let n=pool.partition_point(|t|t.bounty_minor<=ceiling);
                if n>0{return Some(Arc::clone(&pool[seed as usize%n]))}
            }
        }
        let mut matching=self.belt_rats.get(faction)?.iter().filter(|t|t.tier<=tier&&t.bounty_minor>0&&t.bounty_minor<=ceiling);
        let count=matching.clone().count();
        matching.nth(seed as usize%count.max(1)).cloned()
    }
    #[cfg(test)]
    pub(super) fn insert_fixture(&mut self, ty: Arc<NpcType>) { self.types.insert(ty.id, ty); }
    #[cfg(test)]
    pub(super) fn raise_fixture(&mut self, faction: u64, owner: u64, forces: Forces, contraband: Forbidden) {
        self.faction_owners.insert(faction, owner);
        self.forces.insert(faction, forces);
        self.contraband.insert(faction, Arc::new(contraband));
    }
    pub(super) fn exact(&self, input: &str) -> bool {
        let key = name_key(input.trim());
        self.names.iter().any(|(id, _, name)| input.trim().parse::<u32>() == Ok(*id) || *name == key)
    }
    pub(super) fn find(&self, input: &str) -> Option<Arc<NpcType>> {
        self.get(crate::development_catalog::best_ship(&self.names, input)?.0)
    }
    pub(super) fn owner(&self, ty: &NpcType, faction: Option<u64>) -> u64 {
        ty.owner.or_else(|| matches!(ty.group, POLICE_GROUP | NAVY_GROUP | CUSTOMS_GROUP).then(|| faction.and_then(|id| self.faction_owners.get(&id).copied())).flatten()).unwrap_or(OWNER_SYSTEM)
    }
}

#[cfg(test)]
pub(crate) fn verify_real_catalog(storage: &Storage, catalogs: &CatalogBundle, missions: &crate::missions::catalog::Catalog) -> Result<()> {
    let catalog = NpcCatalog::load(storage, catalogs)?;
    assert_eq!(value(catalogs, 32385, ENTITY_BRACKET_COLOUR)?, 0.0);
    assert!(catalog.get(32385).is_some());
    for ship in catalog.pirates.iter().chain(catalog.encounter_ships.values().flatten()) {
        ensure!(value(catalogs, ship.id, ENTITY_BRACKET_COLOUR)? >= 1.0,
            "neutral overview bracket in hostile pool for {}", ship.id);
    }
    for (faction, faction_id) in PIRATE_FACTIONS.into_iter().zip([500011, 500012, 500010, 500019, 500020]) {
        let owner = catalog.faction_owners.get(&faction_id).copied().context("no pirate owner")?;
        let deadspace = catalog.encounter_ships.iter().filter(|((name, _), _)| *name == faction)
            .flat_map(|(_, ships)| ships);
        let belts = catalog.belt_rats.get(faction).into_iter().flatten();
        for ship in deadspace.chain(belts) {
            ensure!(ship.faction == Some(faction) && ship.owner == Some(owner),
                "wrong faction or owner for {faction} ship {} ({})", ship.name, ship.id);
        }
        for (level,tiers) in [(1,&[0usize][..]),(2,&[0,1,2]),(3,&[1,2,3]),(4,&[2,3,4]),(5,&[3,4])] {
            for &tier in tiers {
                let t=catalog.encounter_type(faction,tier,level,37)
                    .with_context(||format!("no {faction} mission ship for L{level} tier {tier}"))?;
                ensure!(t.pirate && t.faction == Some(faction) && t.owner == Some(owner) && t.tier==tier && t.bounty_minor>0 && !t.profile.modules.is_empty(),
                    "unexpected {faction} L{level} tier {tier} ship {} tier {} owner {:?}",t.id,t.tier,t.owner);
            }
        }
    }
    let pirate = catalog.get(2370).context("Serpentis Initiate missing")?;
    assert_eq!(pirate.owner, Some(1_000_135));
    assert_eq!(pirate.orbit, 1375.0);
    assert_eq!(pirate.profile.modules[&10].effect.as_ref().unwrap().duration_ms, 2500.0);
    let sentry = catalog.get(3740).context("Caldari Sentry Gun missing")?;
    let turret = &sentry.profile.modules[&10];
    assert_eq!(turret.effect.as_ref().unwrap().duration_ms, 2500.0);
    assert_eq!(turret.charge.as_ref().unwrap().damage.iter().sum::<f64>() * turret.effect.as_ref().unwrap().value(64), 440.0);
    let thief = catalog.get(27801).context("Petty Thief missing")?;
    let charge = thief.profile.modules[&569].charge.as_ref().unwrap();
    let missile = charge.missile.as_ref().unwrap();
    assert!((missile.max_velocity * missile.flight_ms / 1000.0 - 6750.0).abs() < 1e-6);
    assert!((charge.damage.iter().sum::<f64>() - 2.64).abs() < 1e-6);
    let captain = catalog.get(CAPTAIN).unwrap();
    // A pirate mends itself now and then, and leaves things of its own kind behind.
    let repair = pirate.profile.modules[&2195].effect.as_ref().unwrap();
    let program = repair.program.as_ref().unwrap();
    assert!(program.events().any(|event| matches!(event, Event::Decrement { env: EnvironmentItem::Ship, attribute: 266, .. })));
    assert_eq!((repair.duration_ms, repair.value(631), pirate.chances[&2195]), (10_000.0, 20.0, 0.85));
    let mut rng = crucysian_simulation::combat::CombatRng::new(7);
    let types: BTreeMap<_, _> = storage.loot_type_rows(&super::loot::GOODS)?.into_iter().map(|row| (row.id, row.name)).collect();
    let mut wrecks = |id| -> Vec<Vec<&str>> {
        let ty = catalog.get(id).unwrap();
        (0..50).map(|_| ty.loot.roll(&mut rng).iter().map(|(id, _)| types[id].as_str()).collect()).collect()
    };
    let common = wrecks(2370);
    assert!(common.iter().any(Vec::is_empty) && common.iter().any(|wreck| !wreck.is_empty()));
    assert!(wrecks(13603).iter().all(|wreck| wreck.contains(&"Estamel Tharchon's Tag")));
    assert!(wrecks(13579).iter().all(|wreck| wreck.iter().any(|name| name.starts_with("Dread Guristas ") && name.ends_with(" Tag"))));
    assert!(wrecks(27758).iter().all(|wreck| !wreck.is_empty()));
    assert!([3740, CAPTAIN].into_iter().all(|id| wrecks(id).iter().all(Vec::is_empty)));
    for ty in [OFFICER, CAPTAIN] {
        for effect in [JAM, SCRAM, WEB, DRAIN] {
            assert!(catalog.get(ty).unwrap().profile.modules.contains_key(&u64::from(effect)), "CONCORD {ty} missing effect {effect}");
        }
    }
    assert!(catalog.get(COMMANDER).unwrap().profile.hull.scan_resolution >= CONCORD_SCAN_RESOLUTION);
    // Each faction's police and navy come as a frigate, cruiser and battleship, its
    // customs in pairs that hold ships and find contraband.
    for (faction, forces) in &catalog.forces {
        assert_eq!((forces.police.len(), forces.navy.len(), forces.customs.len()), (3, 3, 2), "{faction}");
        assert!(forces.navy.iter().all(|ty| ty.faction_loss > 0.0), "{faction}");
        for ty in &forces.customs {
            assert!(ty.scan_chance > 0.0 && (0.5..=1.0).contains(&ty.detection) && ty.profile.modules.contains_key(&u64::from(TURRET)) && ty.profile.modules.len() > 1, "{}", ty.name);
        }
        for ty in forces.police.iter().chain(&forces.navy).chain(&forces.customs) {
            assert_eq!(Some(&catalog.owner(ty, Some(*faction))), catalog.faction_owners.get(faction), "{}", ty.name);
        }
    }
    // Slaves are seized anywhere in Caldari space, toxic waste from 0.4.
    let caldari = catalog.forbidden(500_001).unwrap();
    let slaves = caldari[&3721];
    assert_eq!((slaves.standing_loss, slaves.fine_minor), (0.2, 375_000.0));
    assert_eq!((slaves.seized_from, caldari[&3729].seized_from), (-1.0, 0.4));
    let drain = captain.profile.modules[&u64::from(DRAIN)].effect.as_ref().unwrap();
    assert_eq!((drain.duration_ms, drain.range, drain.value(90)), (5000.0, 200_000.0, 100_000.0));
    assert!(catalog.find("FON Frigate 1").is_some_and(|ty| ty.id == 23277));
    assert!(catalog.exact("FON Frigate 1"));
    assert_eq!(catalog.names.len(), 2995, "moving entity set was truncated");
    super::system::tests::encounters::verify_installations(Arc::new(catalog), missions)?;
    Ok(())
}
