//! `/raven` and `/apoc`: a fitted hull built in the GM's station hangar.
//! The fit is chosen by data: an ordered candidate list per rack, each checked with
//! the same fitting rules against the world the GM would have aboard, onlined in
//! flag order with the online rules and loaded with the charge rules; a candidate
//! that fails refuses the kit before any items are written.
use super::{FitRefusal, charges, online::{self, OnlineRefusal}, plan, racks, rules::FitContext};
use crate::dogma_service::{DogmaCatalogs, DogmaWorld, FittingChange};
use anyhow::{Result, ensure};
use crucysian_domain::flags;
use crucysian_storage::{
    Item, development_commands::ItemGrant, dogma::RookieShipCondition,
    fitting::{KitLoad, ParkedKit}, inventory::InventoryItem,
};
use std::collections::BTreeMap;

/// One candidate module and, if it takes one, the charge it is loaded with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub module: u32,
    pub charge: Option<u32>,
}
const fn bare(module: u32) -> Candidate {
    Candidate { module, charge: None }
}
const fn loaded(module: u32, charge: u32) -> Candidate {
    Candidate { module, charge: Some(charge) }
}
/// A hull and its candidates, highs then mediums then lows (static_cache_600004 rows).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HullFit {
    pub command: &'static str,
    /// The ship as the reply names it.
    pub name: &'static str,
    /// The refusal in space (root F-Q1 wording).
    pub dock_first: &'static str,
    pub hull: u32,
    pub candidates: &'static [Candidate],
    /// Every ammunition type it comes with, the loaded ones included.
    pub ammo: &'static [u32],
}
/// Raven 638: 6 x Cruise Missile Launcher I 13320 with Scourge Cruise Missile 203;
/// Large Shield Booster I 10838, 2 x Adaptive Invulnerability Field I 578, Large
/// Shield Extender I 3839, 2 x Cap Recharger I 1195; 2 x Ballistic Control System I
/// 12274, Damage Control I 2046, 2 x Power Diagnostic System I 1539. No rigs (they
/// are permanent).
pub(crate) const RAVEN: HullFit = HullFit {
    command: "/raven",
    name: "Raven",
    dock_first: "Dock first: /raven builds the ship in your station hangar.",
    hull: 638,
    candidates: &[
        loaded(13320, 203), loaded(13320, 203), loaded(13320, 203),
        loaded(13320, 203), loaded(13320, 203), loaded(13320, 203),
        bare(10838), bare(578), bare(578), bare(3839), bare(1195), bare(1195),
        bare(12274), bare(12274), bare(2046), bare(1539), bare(1539),
    ],
    // Mjolnir, Scourge, Inferno, Nova.
    ammo: &[202, 203, 204, 205],
};
/// `/raven torp`: the same Raven with 6 x Torpedo Launcher I 503 in place of the
/// cruise launchers, loaded with all four torpedoes: Mjolnir 2506 (EM), Inferno
/// 2510 (thermal), Scourge 267 (kinetic) and Nova 2508 (explosive), the Raven's
/// kinetic and thermal twice.
pub(crate) const RAVEN_TORPEDO: HullFit = HullFit {
    command: "/raven torp",
    name: "Torpedo Raven",
    dock_first: "Dock first: /raven torp builds the ship in your station hangar.",
    hull: 638,
    candidates: &[
        loaded(503, 2506), loaded(503, 2510), loaded(503, 267),
        loaded(503, 2508), loaded(503, 267), loaded(503, 2510),
        bare(10838), bare(578), bare(578), bare(3839), bare(1195), bare(1195),
        bare(12274), bare(12274), bare(2046), bare(1539), bare(1539),
    ],
    ammo: &[267, 2506, 2508, 2510],
};
/// Apocalypse 642: 8 x Mega Pulse Laser I 462 with Multifrequency L 262 (pulse,
/// because 8 Tachyons need 30,000 power); Heavy Capacitor Booster I 3576 with Cap
/// Booster 800 11289, 3 x Cap Recharger I 1195; Large Armor Repairer I 3538,
/// Energized Adaptive Nano Membrane I 11267, Armor Thermic Hardener I 11277, Armor
/// EM Hardener I 11301, Damage Control I 2046, 2 x Heat Sink I 2363.
pub(crate) const APOCALYPSE: HullFit = HullFit {
    command: "/apoc",
    name: "Apocalypse",
    dock_first: "Dock first: /apoc builds the ship in your station hangar.",
    hull: 642,
    candidates: &[
        loaded(462, 262), loaded(462, 262), loaded(462, 262), loaded(462, 262),
        loaded(462, 262), loaded(462, 262), loaded(462, 262), loaded(462, 262),
        loaded(3576, 11289), bare(1195), bare(1195), bare(1195),
        bare(3538), bare(11267), bare(11277), bare(11301), bare(2046), bare(2363), bare(2363),
    ],
    // Every Tech I crystal from Radio to Multifrequency, and the boosters.
    ammo: &[255, 256, 257, 258, 259, 260, 261, 262, 11289],
};
/// Light missiles for frigates, with passive shield buffer and active repair.
pub(crate) const CARACAL: HullFit = HullFit {
    command: "/caracal",
    name: "Caracal",
    dock_first: "Dock first to build a Caracal in your station hangar.",
    hull: 621,
    candidates: &[
        loaded(1875, 210), loaded(1875, 210), loaded(1875, 210), loaded(1875, 210), loaded(1875, 210),
        bare(12056), bare(10836), bare(3829), bare(2545), bare(1195),
        bare(12274), bare(1539),
    ],
    ammo: &[210],
};
/// Navy mission kits use the target build's hardpoints and 350 calibration.
/// Estamel's resist fields cover all four damage types. Stacking the second
/// gives the Caldari hulls extra protection while closing on distant gates.
/// Draclira's diagnostics and the capacitor circuits support the active tank.
pub(crate) const CARACAL_NAVY: HullFit = HullFit {
    command: "/caracal navy",
    name: "Caracal Navy Issue",
    dock_first: "Dock first to build a Caracal Navy Issue in your station hangar.",
    hull: 17634,
    candidates: &[
        // Six Navy rapid light launchers with Caldari Navy Scourge.
        loaded(16061, 27361), loaded(16061, 27361), loaded(16061, 27361),
        loaded(16061, 27361), loaded(16061, 27361), loaded(16061, 27361),
        // Gistum A-Type 10MN and medium booster, Estamel's fields, Chelm's cap recharger.
        bare(18672), bare(19185), bare(14767), bare(14767), bare(16605),
        bare(14690), bare(14690), bare(14690), bare(15110),
        bare(31378), bare(31372), bare(31372),
    ],
    ammo: &[27361],
};
pub(crate) const RAVEN_NAVY: HullFit = HullFit {
    command: "/raven navy",
    name: "Raven Navy Issue",
    dock_first: "Dock first to build a Raven Navy Issue in your station hangar.",
    hull: 17636,
    candidates: &[
        // Seven of Estamel's cruise launchers with Caldari Navy Scourge.
        loaded(14678, 27395), loaded(14678, 27395), loaded(14678, 27395), loaded(14678, 27395),
        loaded(14678, 27395), loaded(14678, 27395), loaded(14678, 27395),
        // Gist X-Type 100MN and XL booster, Estamel's fields, Chelm's cap rechargers.
        bare(18676), bare(19198), bare(14767), bare(14767), bare(16605), bare(16605),
        bare(14690), bare(14690), bare(14690), bare(15110), bare(15110),
        bare(26374), bare(25948), bare(25948),
    ],
    ammo: &[27395],
};
/// A Rifter and the target publication's decorative launcher and charge.
pub(crate) const SNOWBALLS: HullFit = HullFit {
    command: "/snowballs",
    name: "Snowball Rifter",
    dock_first: "Dock first to build the snowball frigate in your station hangar.",
    hull: 587,
    candidates: &[loaded(19660, 30221)],
    ammo: &[30221],
};
/// Spares of each ammunition type: an even share of the cargo hold, the rest in the
/// station hangar.
const SPARE_CHARGES: u64 = 5_000;

/// The report of what was fitted, onlined, loaded and skipped.
pub(crate) struct Report {
    fitted: usize,
    online: usize,
    charges: u64,
    /// Spare charges in the hold, and in the hangar.
    stowed: u64,
    stored: u64,
    skipped: Vec<String>,
}
impl Report {
    pub(crate) fn text(&self, spec: &HullFit) -> String {
        format!(
            "{} built in your station hangar: {} modules fitted, {} online, {} charges loaded. Spares: {SPARE_CHARGES} of each ammo type ({} in its cargo, {} in your item hangar). Board it with Make Active.",
            spec.name, self.fitted, self.online, self.charges, self.stowed, self.stored
        )
    }
}

pub(crate) struct KitPlan {
    pub grants: Vec<ItemGrant>,
    pub fitting: ParkedKit,
    pub report: Report,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum KitRefusal {
    #[error("Train the required ship and equipment skills or use /allskills, then run the command again.")]
    Skills,
    #[error("Fitting requirements were refused for {0}")]
    Incomplete(String),
}

/// Plan the new hull against the pilot's skills and the same fitting world that
/// accepts ordinary fits. The writer turns grant positions into real item IDs.
pub(crate) fn plan_kit(
    deps: &crate::dogma_service::DogmaDependencies,
    requirements: &crate::type_requirements::TypeRequirements,
    snapshot: &crucysian_storage::dogma::DockedDogmaSnapshot,
    spec: &HullFit,
    at_sim: i64,
    timer: &mut crate::phase_timer::PhaseTimer,
) -> Result<KitPlan> {
    let character = snapshot.profile.character_id;
    let station = snapshot.profile.docked_station()?;
    let ctx = FitContext { catalogs: &deps.catalogs, requirements, snapshot };
    let equipment = spec.candidates.iter().flat_map(|candidate| {
        std::iter::once(candidate.module).chain(candidate.charge)
    }).chain(spec.ammo.iter().copied());
    for type_id in std::iter::once(spec.hull).chain(equipment).collect::<std::collections::BTreeSet<_>>() {
        if ctx.missing_skills(type_id)?.is_some() {
            return Err(KitRefusal::Skills.into());
        }
    }
    // The draft IDs are outside the game's item allocation range and only live
    // in this dogma world. The persisted plan uses grant indices.
    let ship = i64::MAX as u64 - spec.candidates.len() as u64;
    let hull = InventoryItem {
        item: Item { id: ship, type_id: u64::from(spec.hull), owner_id: character, location_id: station, quantity: 1 },
        flag_id: flags::HANGAR,
        encoded_singleton: 1,
    };
    let mut grants = vec![ItemGrant { type_id: spec.hull, quantity: 1, assembled: true }];

    let mut after = snapshot.clone();
    after.profile.ship_item_id = ship;
    after.profile.ship_type_id = u64::from(spec.hull);
    after.profile.ship_location_id = station;
    after.ship = hull;
    after.ship_items.clear();
    after.module_states.clear();
    after.banks.clear();
    after.ship_condition = RookieShipCondition::pristine();
    let catalogs = DogmaCatalogs {
        baseline: &deps.baseline,
        types: &deps.catalogs.types,
        character_types: &deps.character_types,
        dogma: &deps.catalogs.dogma,
        metadata: &deps.catalogs.metadata,
        effects: &deps.catalogs.effects,
        expressions: &deps.catalogs.expressions,
    };
    let mut world: DogmaWorld = crate::dogma_service::prepare_embarked_world(&after, catalogs)?;
    timer.mark("prepare");
    let ctx = FitContext { catalogs: &deps.catalogs, requirements, snapshot: &after };
    let mut fitted: Vec<(u32, usize, Candidate)> = Vec::new();
    let mut report = Report { fitted: 0, online: 0, charges: 0, stowed: 0, stored: 0, skipped: Vec::new() };
    let skip = |report: &mut Report, type_id: u32, why: &str| report.skipped.push(format!("{type_id} ({why})"));
    for &candidate in spec.candidates {
        let index = grants.len();
        let module = ship + index as u64;
        grants.push(ItemGrant { type_id: candidate.module, quantity: 1, assembled: true });
        let Some(rack) = racks::rack_of_type(&deps.catalogs.dogma, candidate.module)? else {
            skip(&mut report, candidate.module, "ItemNotHardware");
            continue;
        };
        let slots = world.attribute(ship, racks::slot_count_attribute(rack))?;
        let occupied = |flag| fitted.iter().any(|m| m.0 == flag);
        let Some(flag) = racks::autofit_flag(rack, slots, occupied) else {
            skip(&mut report, candidate.module, "NoFreeShipSlots");
            continue;
        };
        let group_count = |group: u32| {
            fitted.iter()
                .filter(|(_, _, fitted)| deps.catalogs.types.classify(u64::from(fitted.module)).is_ok_and(|f| f.group_id == group))
                .count() as i64
        };
        if let Err(refusal) = ctx.check_fit(&world, candidate.module, flag, occupied, group_count)? {
            skip(&mut report, candidate.module, refusal_key(refusal));
            continue;
        }
        let (facts, effects) = plan::fitted_entry(
            &deps.catalogs, character, ship, module, candidate.module,
            plan::module_instance(false, 0.0), false, None,
        )?;
        world = world.into_fitted(&FittingChange { add_items: vec![facts], add_effects: effects, ..FittingChange::default() })?;
        fitted.push((flag, index, candidate));
        report.fitted += 1;
    }
    timer.mark("fit");

    let mut online = Vec::new();
    fitted.sort_by_key(|m| m.0);
    for &(_, index, candidate) in &fitted {
        let (module, type_id) = (ship + index as u64, candidate.module);
        let compiled = deps.catalogs.compile_type(type_id)?;
        if !compiled.iter().any(|e| e.effect_id == crate::dogma_service::EFFECT_ONLINE) {
            continue;
        }
        if let Some(refusal) = online::fitting_refusal(&ctx, &world, module, type_id, |group| {
            let mut count = 0;
            for &index in &online {
                let grant: &ItemGrant = &grants[index];
                if deps.catalogs.types.classify(u64::from(grant.type_id))?.group_id == group {
                    count += 1;
                }
            }
            Ok(count)
        })? {
            let key = match refusal {
                OnlineRefusal::TooDamaged => "ModuleTooDamagedToBeOnlined",
                OnlineRefusal::Skills { .. } => "OnlineHasSkillPrerequisites",
                OnlineRefusal::Cpu { .. } => "NotEnoughCpu",
                OnlineRefusal::Power { .. } => "NotEnoughPower",
                OnlineRefusal::GroupOnline => "GroupOnlineLimit",
                _ => "online refused",
            };
            skip(&mut report, type_id, key);
            continue;
        }
        let environment = crate::dogma_service::EffectEnvironment {
            item: module, character, ship: Some(ship), target: None, other: None,
        };
        let change = plan::online_change(&deps.catalogs, &world, environment, type_id, true, 0.0)?;
        world = world.into_fitted(&change)?;
        online.push(index);
        report.online += 1;
    }
    timer.mark("online");

    let cargo_capacity = world.attribute(ship, crate::dogma_service::CAPACITY_ATTRIBUTE)?;
    ensure!(cargo_capacity.is_finite() && cargo_capacity >= 0.0, "invalid kit cargo capacity");
    let mut room = cargo_capacity;
    let mut reloads = BTreeMap::<u32, Vec<(u32, u64, bool)>>::new();
    for &(flag, _, candidate) in &fitted {
        let Some(charge_type) = candidate.charge else { continue };
        let charge = deps.catalogs.types.classify(u64::from(charge_type))?;
        ensure!(charge.category_id == crate::dogma_service::CATEGORY_CHARGE, "kit load is not a charge");
        let crystal = deps.catalogs.types.is_crystal_group(charge.group_id);
        let volume = deps.catalogs.types.columns(u64::from(charge_type))?.volume;
        let slot_capacity = match charges::charge_capacity(&deps.catalogs, candidate.module, charge_type, charge.group_id)? {
            Ok(capacity) => capacity,
            Err(refusal) => {
                skip(&mut report, charge_type, refusal_key(refusal));
                continue;
            }
        };
        let quantity = charges::units_per_slot(slot_capacity, volume, crystal);
        if quantity > 0 {
            reloads.entry(charge_type).or_default().push((flag, quantity, crystal));
        } else {
            skip(&mut report, charge_type, "NotEnoughChargeSpace");
        }
    }

    // A laser keeps its crystal, so the hold takes no more crystals than lasers.
    let crystals = reloads.values().flatten().filter(|(_, _, crystal)| *crystal).count() as u64;
    let mut ammo = Vec::with_capacity(spec.ammo.len());
    for &type_id in spec.ammo {
        let group = deps.catalogs.types.classify(u64::from(type_id))?.group_id;
        let volume = deps.catalogs.types.columns(u64::from(type_id))?.volume;
        ensure!(volume.is_finite() && volume > 0.0, "invalid spare charge volume");
        let wanted = if deps.catalogs.types.is_crystal_group(group) { crystals } else { SPARE_CHARGES };
        ammo.push((type_id, volume, wanted));
    }
    // The least bulky first, so what it leaves of its share goes to the others.
    ammo.sort_by(|a, b| (a.1 * a.2 as f64).total_cmp(&(b.1 * b.2 as f64)));
    let mut loads = Vec::new();
    let mut cargo = Vec::new();
    for (index, &(type_id, volume, wanted)) in ammo.iter().enumerate() {
        let share = room / (ammo.len() - index) as f64;
        let stowed = wanted.min((share / volume).floor() as u64);
        room -= volume * stowed as f64;
        let slots = reloads.remove(&type_id).unwrap_or_default();
        let loaded: u64 = slots.iter().map(|(_, quantity, _)| quantity).sum();
        let source = grants.len();
        if loaded + stowed > 0 {
            grants.push(ItemGrant { type_id, quantity: u32::try_from(loaded + stowed)?, assembled: false });
        }
        loads.extend(slots.into_iter().map(|(flag, quantity, crystal)| KitLoad { source, flag, quantity, crystal }));
        if stowed > 0 {
            cargo.push((source, stowed));
        }
        let stored = SPARE_CHARGES - stowed;
        if stored > 0 {
            grants.push(ItemGrant { type_id, quantity: u32::try_from(stored)?, assembled: false });
        }
        report.charges += loaded;
        report.stowed += stowed;
        report.stored += stored;
    }
    ensure!(reloads.is_empty(), "{} loads a charge its ammo does not list", spec.command);
    timer.mark("charges");
    if !report.skipped.is_empty() {
        return Err(KitRefusal::Incomplete(report.skipped.join(", ")).into());
    }
    Ok(KitPlan {
        grants, report,
        fitting: ParkedKit {
            base_data_revision: snapshot.profile.data_revision, at_sim,
            fits: fitted.into_iter().map(|(flag, index, _)| (index, flag)).collect(),
            online, loads, cargo, cargo_capacity,
        },
    })
}

/// The client message key a refusal sends, as the reply names it.
fn refusal_key(refusal: FitRefusal) -> &'static str {
    match refusal {
        FitRefusal::Skills { .. } => "FittingHasSkillPrerequisites",
        FitRefusal::NotThatShip { .. } => "CantFitModuleToThatShip",
        FitRefusal::TooManyByGroup { .. } => "CantFitTooManyByGroup",
        FitRefusal::NoTurretSlots { .. } => "NotEnoughTurretSlots",
        FitRefusal::NoLauncherSlots { .. } => "NotEnoughLauncherSlots",
        FitRefusal::SlotNotPresent { .. } => "SlotNotPresent",
        FitRefusal::SlotOccupied => "SlotAlreadyOccupied",
        FitRefusal::FitFailed { .. } => "ModuleFitFailed",
        FitRefusal::WrongRack => "InvalidItemForSlot",
        _ => "refused",
    }
}
