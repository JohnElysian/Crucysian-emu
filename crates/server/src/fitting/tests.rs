//! Real-catalog tests of the fitting rules and planners. Opt-in and ignored by default: they load the catalogs from the
//! working universe and the installed client (about 5 s in a debug build), and
//! stage fits in memory on a real pilot's prepared dogma state. The
//! database is opened read-only (`Storage::open_read_only`) and never written; a
//! running server may hold it.
//!
//! Run (the universe must be at the current schema):
//! `cargo +1.100.1-x86_64-pc-windows-gnu test -p crucysian-server --offline fitting::tests -- --ignored --test-threads=1`
//!
//! The universe is `runtime/crucysian.sqlite` and the client `../Client`, both beside
//! `Emulator`; `CRUCYSIAN_REAL_DB` names another universe. The pilot is the docked
//! character with the most skills (a GM with every skill, as `/allskills` gives),
//! or `CRUCYSIAN_REAL_PILOT` (a docked character ID).
use super::*;
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_type_catalog::CharacterTypeCatalog,
    dogma_service::{DogmaCatalogs, DogmaDependencies, DogmaWorldCache},
    dogma_static::DogmaStaticCatalog,
    skill_catalog::SkillCatalog,
};
use anyhow::{bail, ensure};
use crucysian_storage::{
    Item, StorageLimits,
    dogma::DockedDogmaSnapshot,
    fitting::ModuleState,
};
use std::{path::PathBuf, sync::OnceLock};

/// Types used below (static_cache_600004 rows, attributes from static_cache_800006).
const APOCALYPSE: u32 = 642; // 8 high (8 turret, 2 launcher hardpoints), 3 rig slots, rig size 3
const RAVEN: u32 = 638; // 8 high (4 turret, 6 launcher hardpoints)
const RIFTER: u32 = 587; // 4 high slots
const CAPSULE: u32 = 670;
const LEGION: u32 = 29986;
const MEGA_PULSE_LASER: u32 = 462; // group 53, chargeGroup1 86, chargeSize 3, capacity 1
const CRUISE_LAUNCHER: u32 = 13320; // group 506, chargeGroup1 386, capacity 1
const MULTIFREQUENCY_L: u32 = 262; // crystal, chargeSize 3
const SCOURGE_CRUISE: u32 = 203; // volume 0.05: 20 to a launcher
const DAMAGE_CONTROL: u32 = 2046; // group 60, maxGroupFitted 1
const TRITANIUM: u32 = 34;
const IRIS_PROBE_LAUNCHER: u32 = 2083; // canFitShipGroup1 1022
const LARGE_RIG_CHEAP: u32 = 25736; // rigSize 3, upgradeCost 50
const LARGE_RIG_COSTLY: u32 = 26338; // rigSize 3, upgradeCost 300
const SMALL_RIG: u32 = 27068; // rigSize 1
const LEGION_DEFENSIVE: u32 = 29964; // subSystemSlot 126, fitsToShipType 29986
const HIGH: u32 = 27;
const LOW: u32 = 11;
const RIG: u32 = 92;
const SUBSYSTEM: u32 = 125;
/// Staged items are numbered from here, far above any allocated item ID.
const STAGED_ITEMS: u64 = 1 << 50;

struct Real {
    _storage: Storage,
    dogma: DogmaService,
    pilot: Arc<PreparedDockedDogma>,
}
static REAL: OnceLock<std::result::Result<Real, String>> = OnceLock::new();
fn real() -> Result<&'static Real> {
    REAL.get_or_init(|| load().map_err(|error| format!("{error:#}"))).as_ref().map_err(|error| anyhow::anyhow!("{error}"))
}

#[test]
#[ignore = "loads the working universe's verified Crucible catalogs read-only"]
fn npc_catalog_and_harmless_snowballs_use_real_crucible_data() -> Result<()> {
    let real = real()?;
    let deps = real.dogma.dependencies();
    let pack=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../private/catalogs/dungeons-360229-v2.json");
    let catalog=crate::missions::catalog::Catalog::load(&pack,&real._storage)?;
    crate::space::verify_npc_catalog(&real._storage, &deps.catalogs, &catalog)?;
    let agent=crucysian_storage::missions::Agent{id:3012040,corporation:1000035,faction:Some(500001),station:60003895,system:30001405,level:1,distribution:false};
    assert_eq!(catalog.offer(agent,1,None)?.mission,1182);
    assert_eq!(catalog.offer(crucysian_storage::missions::Agent{level:4,..agent},1,None)?.mission,3044);
    let mut agents = crate::agent_service::AgentCatalog::prepare(Arc::clone(&deps.baseline))?;
    crate::agent_location_catalog::install_period_agent_locations(
        &deps.baseline, &mut agents, &pack.with_file_name("agent-locations.json"),
        crate::agent_location_catalog::PeriodAgentLocationPolicy::ReviewedCrucibleAgentLocationsV1,
    )?;
    crate::missions::verify_distribution(&real._storage, &catalog, &agents)?;
    let mut stage = Stage::hull(real, RIFTER);
    let launcher = stage.module(19660, HIGH, true);
    stage.charge(30221, HIGH, 1, false);
    let staged = stage.prepared(real)?;
    let update = crate::space::combat::profile::pilot_profile(&staged.world, &staged.snapshot, &deps.catalogs, &[], &[], None)?;
    let charge = update.profile.modules[&launcher].charge.as_ref().unwrap();
    assert_eq!(charge.damage, [0.0; 4]);
    let missile = charge.missile.as_ref().context("snowball cannot launch")?;
    assert_eq!(missile.flight_ms, 100_000.0);
    assert!(!missile.program.policy.offensive);
    Ok(())
}
fn load() -> Result<Real> {
    let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let database = std::env::var_os("CRUCYSIAN_REAL_DB").map_or_else(|| project.join("runtime/crucysian.sqlite"), PathBuf::from);
    let client = project.join("../Client");
    let (pilot, account, high_water) = {
        let read = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let pilot: i64 = match std::env::var("CRUCYSIAN_REAL_PILOT") {
            Ok(id) => id.parse()?,
            Err(_) => read.query_row(
                "SELECT c.id FROM characters c JOIN character_runtime r ON r.character_id=c.id WHERE r.station_id IS NOT NULL
                 ORDER BY (SELECT count(*) FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=c.id AND m.flag_id=7) DESC, c.id LIMIT 1",
                [],
                |r| r.get(0),
            )?,
        };
        let account: i64 = read.query_row("SELECT account_id FROM characters WHERE id=?1", [pilot], |r| r.get(0))?;
        let high_water: i64 = read.query_row("SELECT high_water FROM simulation_clock_state WHERE singleton=1", [], |r| r.get(0))?;
        (u64::try_from(pilot)?, u64::try_from(account)?, high_water)
    };
    let storage = Storage::open_read_only(&database, StorageLimits::defaults(4))?;
    let wrecks = crate::space::loss::WreckCatalog::load(&storage)?;
    ensure!(wrecks.for_hull(RAVEN)? != wrecks.for_hull(CAPSULE)?, "Raven and capsule wreck mappings were not distinguished");
    let profile = crate::bulk_publication::test_client_profile(&storage)?;
    let proof = Arc::new(crate::bulk_publication::verify_native_bulk(
        &storage,
        &client,
        Arc::clone(&profile),
    )?);
    let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
    let types = Arc::new(InventoryTypeCatalog::prepare(Arc::clone(&baseline))?);
    let dogma_static = Arc::new(DogmaStaticCatalog::prepare(Arc::clone(&baseline), Arc::clone(&types))?);
    let skill_rules = SkillCatalog::prepare(Arc::clone(&baseline), Arc::clone(&types), Arc::clone(&dogma_static))?
        .training_rules_with_subscription(true)?;
    let strings: Arc<[Vec<u8>]> = profile.marshal_table().into();
    let limits = Limits::default();
    let anchor = high_water.max(i64::try_from(crate::clock::filetime_now()?)?);
    let deps = DogmaDependencies {
        catalogs: CatalogBundle::prepare(&baseline, Arc::clone(&types), Arc::clone(&dogma_static))?,
        character_types: Arc::new(CharacterTypeCatalog::prepare(Arc::clone(&baseline), Arc::clone(&types))?),
        baseline,
        skill_rules,
        clock: Arc::new(crucysian_domain::simulation_clock::SimulationClock::new(anchor)?),
        descriptor: Arc::new(InventoryDescriptorService::new(Arc::clone(&strings), limits)?),
        strings,
        wire_limits: limits,
        worlds: DogmaWorldCache::default(),
        kept: Default::default(),
    };
    let dogma = DogmaService::new(storage.clone(), BlockingWork::new(2)?, deps, crucysian_domain::limits::ServerLimits::default().container_items)?;
    let profile = storage.character_state_snapshot(account, pilot)?;
    ensure!(profile.is_docked(), "the real-catalog pilot {pilot} must be docked");
    let pilot = dogma.fitting_state(&profile)?;
    Ok(Real { _storage: storage, dogma, pilot })
}

#[test]
#[ignore = "release timing with the installed Crucible catalogs"]
fn with_fitting_timing_on_a_raven() -> Result<()> {
    let real = real()?;
    let mut stage = Stage::hull(real, RAVEN);
    let deps = real.dogma.dependencies();
    for skill in &mut stage.snapshot.skills.skills {
        skill.level = 5;
        skill.skill_points = deps.skill_rules.grant_points(skill.type_id, 5)? as f64;
    }
    for flag in HIGH..HIGH + 6 {
        stage.module(CRUISE_LAUNCHER, flag, true);
        stage.charge(SCOURGE_CRUISE, flag, 20, false);
    }
    for (offset, module) in [10838, 578, 578, 3839, 1195, 1195].into_iter().enumerate() {
        stage.module(module, *flags::MEDIUM_SLOTS.start() + offset as u32, true);
    }
    for (offset, module) in [12274, 12274, DAMAGE_CONTROL, 1539].into_iter().enumerate() {
        stage.module(module, LOW + offset as u32, true);
    }
    let prepared = stage.prepared(real)?;
    let profile = &prepared.snapshot.profile;
    let (module, effects) = plan::fitted_entry(&deps.catalogs, profile.character_id, profile.ship_item_id,
        stage.next + 1, 1539, vec![(plan::IS_ONLINE, 1.0)], true, None)?;
    let change = crate::dogma_service::FittingChange { add_items: vec![module], add_effects: effects, ..Default::default() };
    let mut times = Vec::new();
    for _ in 0..51 {
        let start = std::time::Instant::now();
        std::hint::black_box(prepared.world.with_fitting(&change)?);
        times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    eprintln!("Raven with {} level-V skills, 51 with_fitting derivations: median {:.3} ms, p95 {:.3} ms, max {:.3} ms",
        stage.snapshot.skills.skills.len(), times[25], times[48], times[50]);

    // Measure the real loss planner separately from the storage fixture. Give
    // each replacement capsule a new identity, as an actual loss can do.
    let planner = real.dogma.combat_loss_planner();
    let mut capsule = Stage::hull(real, CAPSULE).snapshot;
    capsule.skills = prepared.snapshot.skills.clone();
    capsule.profile.context_revision += 1;
    let mut loss_times = Vec::new();
    for offset in 1..=21 {
        let item = stage.next + offset;
        capsule.profile.ship_item_id = item;
        capsule.ship.item.id = item;
        let start = std::time::Instant::now();
        std::hint::black_box(planner(&prepared.snapshot, &capsule)?);
        loss_times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    loss_times.sort_by(f64::total_cmp);
    eprintln!("Raven-to-capsule dogma planning, 21 derivations: median {:.3} ms, p95 {:.3} ms, max {:.3} ms",
        loss_times[10], loss_times[19], loss_times[20]);
    Ok(())
}

/// A fit staged in memory on the real pilot: their skills, implants and boosters
/// aboard a hull of `ship_type` with what the test fits, and items in their hangar.
#[derive(Clone)]
struct Stage {
    snapshot: DockedDogmaSnapshot,
    hangar: Vec<InventoryItem>,
    next: u64,
}
impl Stage {
    fn hull(real: &Real, ship_type: u32) -> Self {
        let mut snapshot = real.pilot.snapshot.clone();
        snapshot.profile.ship_type_id = u64::from(ship_type);
        snapshot.ship.item.type_id = u64::from(ship_type);
        snapshot.ship_items.clear();
        snapshot.module_states.clear();
        snapshot.banks.clear();
        Self { snapshot, hangar: Vec::new(), next: STAGED_ITEMS }
    }
    fn station(&self) -> u64 {
        self.snapshot.profile.station_id.expect("a docked pilot")
    }
    fn item(&mut self, type_id: u32, location: u64, flag: u32, quantity: u64, singleton: bool) -> InventoryItem {
        self.next += 1;
        let owner_id = self.snapshot.profile.character_id;
        InventoryItem {
            item: Item { id: self.next, type_id: u64::from(type_id), owner_id, location_id: location, quantity },
            flag_id: flag,
            encoded_singleton: u64::from(singleton),
        }
    }
    /// A module in `flag`, online or not.
    fn module(&mut self, type_id: u32, flag: u32, online: bool) -> u64 {
        let ship = self.snapshot.profile.ship_item_id;
        let item = self.item(type_id, ship, flag, 1, true);
        let id = item.item.id;
        self.snapshot.ship_items.push(item);
        self.snapshot.module_states.push(ModuleState {
            module_id: id,
            online,
            online_since: online.then_some(1),
            damage: 0.0,
            ready_at: None,
            revision: 1,
        });
        id
    }
    /// A charge beside the module in `flag`.
    fn charge(&mut self, type_id: u32, flag: u32, quantity: u64, crystal: bool) -> u64 {
        let ship = self.snapshot.profile.ship_item_id;
        let item = self.item(type_id, ship, flag, quantity, crystal);
        let id = item.item.id;
        self.snapshot.ship_items.push(item);
        id
    }
    /// A stack in the station hangar.
    fn stack(&mut self, type_id: u32, quantity: u64) -> u64 {
        let station = self.station();
        let item = self.item(type_id, station, flags::HANGAR, quantity, false);
        let id = item.item.id;
        self.hangar.push(item);
        id
    }
    fn bank(&mut self, master: u64, slaves: &[u64]) {
        self.snapshot.banks.extend(slaves.iter().map(|slave| (*slave, master)));
        self.snapshot.banks.sort_by_key(|(slave, master)| (*master, *slave));
    }
    /// The pilot's prepared state with this fit: the snapshot in its stored order
    /// and the world built from it.
    fn prepared(&self, real: &Real) -> Result<PreparedDockedDogma> {
        let mut snapshot = self.snapshot.clone();
        snapshot.ship_items.sort_by_key(|i| (i.flag_id, i.item.id));
        snapshot.module_states.sort_by_key(|s| s.module_id);
        let deps = real.dogma.dependencies();
        let catalogs = DogmaCatalogs {
            baseline: &deps.baseline,
            types: &deps.catalogs.types,
            character_types: &deps.character_types,
            dogma: &deps.catalogs.dogma,
            metadata: &deps.catalogs.metadata,
            effects: &deps.catalogs.effects,
            expressions: &deps.catalogs.expressions,
        };
        let world = Arc::new(crate::dogma_service::prepare_embarked_world(&snapshot, catalogs)?);
        Ok(PreparedDockedDogma { snapshot, charges: real.pilot.charges.clone(), world })
    }
    fn plan(&self, real: &Real, request: FitRequest) -> Result<std::result::Result<Plan, FitRefusal>> {
        let prepared = self.prepared(real)?;
        let deps = real.dogma.dependencies();
        let planner = Planner {
            catalogs: &deps.catalogs,
            requirements: real.dogma.requirements(),
            store: self,
            at: deps.clock.now()?,
            limits: Limits::default(),
        };
        plan_request(&planner, &prepared, &request)
    }
    /// One item of `type_id` from the hangar into `flag`.
    fn fit(&mut self, real: &Real, type_id: u32, flag: u32) -> Result<std::result::Result<Plan, FitRefusal>> {
        let item = self.stack(type_id, 1);
        let station = self.station();
        self.plan(real, FitRequest::Fit { items: vec![(item, station)], flag })
    }
    fn refusal(&mut self, real: &Real, type_id: u32, flag: u32) -> Result<FitRefusal> {
        match self.fit(real, type_id, flag)? {
            Ok(_) => bail!("type {type_id} into flag {flag} was not refused"),
            Err(refusal) => Ok(refusal),
        }
    }
}
impl FittingStore for Stage {
    fn fitting_items(&self, character: u64, ids: Vec<u64>) -> Result<Vec<InventoryItem>> {
        let all = self.hangar.iter().chain(&self.snapshot.ship_items);
        Ok(all.filter(|i| ids.contains(&i.item.id) && i.item.owner_id == character).cloned().collect())
    }
    fn stack_of_type(&self, character: u64, location: u64, flag: u32, type_id: u64) -> Result<Option<u64>> {
        Ok(self
            .hangar
            .iter()
            .filter(|i| i.item.owner_id == character && i.item.location_id == location && i.flag_id == flag)
            .find(|i| i.item.type_id == type_id && i.encoded_singleton == 0)
            .map(|i| i.item.id))
    }
    fn module_damage(&self, _: u64) -> Result<f64> {
        Ok(0.0)
    }
    fn reserve_item_ids(&self, count: usize) -> Result<Vec<u64>> {
        Ok((1..=count as u64).map(|n| STAGED_ITEMS * 2 + n).collect())
    }
}
fn steps(plan: &Plan) -> &[FitStep] {
    &plan.commit.steps
}
fn loads(plan: &Plan) -> Vec<(u32, u64)> {
    steps(plan)
        .iter()
        .filter_map(|step| match step {
            FitStep::LoadCharge { flag, quantity, .. } => Some((*flag, *quantity)),
            _ => None,
        })
        .collect()
}
fn notices(plan: &Plan) -> usize {
    plan.trailing.iter().filter(|event| event.name == "OnRemoteMessage").count()
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn the_fitting_rules_refuse_with_the_clients_keys_and_parameters() -> Result<()> {
    let real = real()?;
    // R3: a capsule takes nothing.
    assert_eq!(Stage::hull(real, CAPSULE).refusal(real, MEGA_PULSE_LASER, HIGH)?, FitRefusal::Capsule);
    let apocalypse = Stage::hull(real, APOCALYPSE);
    // R4, R5.
    assert_eq!(apocalypse.clone().refusal(real, TRITANIUM, HIGH)?, FitRefusal::NotHardware { type_id: TRITANIUM });
    assert_eq!(apocalypse.clone().refusal(real, MEGA_PULSE_LASER, LOW)?, FitRefusal::WrongRack);
    // R6: a Rifter has four high slots.
    let refused = Stage::hull(real, RIFTER).refusal(real, MEGA_PULSE_LASER, HIGH + 4)?;
    assert_eq!(refused, FitRefusal::SlotNotPresent { ship_type: RIFTER });
    // R7.
    let mut occupied = apocalypse.clone();
    occupied.module(MEGA_PULSE_LASER, HIGH, false);
    assert_eq!(occupied.refusal(real, MEGA_PULSE_LASER, HIGH)?, FitRefusal::SlotOccupied);
    // R9: a probe launcher fits only the groups it lists.
    let refused = apocalypse.clone().refusal(real, IRIS_PROBE_LAUNCHER, HIGH)?;
    assert_eq!(refused, FitRefusal::NotThatShip { type_id: IRIS_PROBE_LAUNCHER, ship_type: APOCALYPSE });
    // R10: one Damage Control.
    let mut damage_control = apocalypse.clone();
    damage_control.module(DAMAGE_CONTROL, LOW, false);
    let refused = damage_control.refusal(real, DAMAGE_CONTROL, LOW + 1)?;
    assert_eq!(refused, FitRefusal::TooManyByGroup { ship_type: APOCALYPSE, type_id: DAMAGE_CONTROL, group: 60, limit: 1, fitted: 1 });
    // R11, R12: a Raven takes 4 turrets and 6 launchers; an Apocalypse's ninth
    // turret finds no slot.
    let mut turrets = Stage::hull(real, RAVEN);
    for flag in HIGH..HIGH + 4 {
        turrets.module(MEGA_PULSE_LASER, flag, false);
    }
    assert_eq!(turrets.refusal(real, MEGA_PULSE_LASER, HIGH + 4)?, FitRefusal::NoTurretSlots { type_id: MEGA_PULSE_LASER });
    let mut launchers = Stage::hull(real, RAVEN);
    for flag in HIGH..HIGH + 6 {
        launchers.module(CRUISE_LAUNCHER, flag, false);
    }
    assert_eq!(launchers.refusal(real, CRUISE_LAUNCHER, HIGH + 6)?, FitRefusal::NoLauncherSlots { type_id: CRUISE_LAUNCHER });
    let mut full = apocalypse.clone();
    for flag in flags::HIGH_SLOTS {
        full.module(MEGA_PULSE_LASER, flag, false);
    }
    assert_eq!(full.refusal(real, MEGA_PULSE_LASER, flags::AUTO_FIT)?, FitRefusal::NoFreeSlots);
    // R14, R15: rig size; calibration 300 + 300 over 400.
    let refused = apocalypse.clone().refusal(real, SMALL_RIG, RIG)?;
    assert_eq!(refused, FitRefusal::RigSize { type_id: SMALL_RIG, ship_size: 3, rig_size: 1 });
    let mut calibrated = apocalypse.clone();
    calibrated.module(LARGE_RIG_COSTLY, RIG, false);
    assert_eq!(calibrated.refusal(real, LARGE_RIG_COSTLY, RIG + 1)?, FitRefusal::Calibration { type_id: LARGE_RIG_COSTLY });
    // R16: a subsystem fits its own hull and its own slot.
    let refused = apocalypse.clone().refusal(real, LEGION_DEFENSIVE, SUBSYSTEM + 1)?;
    assert_eq!(refused, FitRefusal::SubsystemShip { type_id: LEGION_DEFENSIVE, valid_ship: LEGION, ship_type: APOCALYPSE });
    let refused = Stage::hull(real, LEGION).refusal(real, LEGION_DEFENSIVE, SUBSYSTEM)?;
    assert_eq!(refused, FitRefusal::SubsystemSlot { type_id: LEGION_DEFENSIVE });
    // R8: the type's direct requirements the pilot lacks, as the client lists them.
    let mut unskilled = apocalypse.clone();
    unskilled.snapshot.skills.skills.clear();
    let prepared = apocalypse.prepared(real)?;
    let deps = real.dogma.dependencies();
    let rules = FitContext { catalogs: &deps.catalogs, requirements: real.dogma.requirements(), snapshot: &unskilled.snapshot };
    let required: Vec<u32> = real.dogma.requirements().direct(MEGA_PULSE_LASER)?.into_iter().map(|(skill, _)| skill).collect();
    let mut skills = [0; 3];
    skills[..required.len().min(3)].copy_from_slice(&required[..required.len().min(3)]);
    assert_eq!(
        rules.check_fit(&prepared.world, MEGA_PULSE_LASER, HIGH, |_| false, |_| 0)?,
        Err(FitRefusal::Skills { type_id: MEGA_PULSE_LASER, skills, count: required.len().min(3) as u8 })
    );
    // R2: in space nothing is fitted.
    let mut in_space = apocalypse.clone();
    in_space.snapshot.profile.station_id = None;
    let rules = FitContext { catalogs: &deps.catalogs, requirements: real.dogma.requirements(), snapshot: &in_space.snapshot };
    assert_eq!(rules.check_fit(&prepared.world, MEGA_PULSE_LASER, HIGH, |_| false, |_| 0)?, Err(FitRefusal::InSpace));
    // R17: a type whose effects do not compile is refused, never fitted without them.
    let broken = deps.catalogs.types.facts().iter().find(|facts| {
        facts.category_id == crate::dogma_service::CATEGORY_MODULE
            && racks::rack_of_type(&deps.catalogs.dogma, facts.type_id).ok() == Some(Some(Rack::Low))
            && deps.catalogs.compile_type(facts.type_id).is_err()
    });
    if let Some(broken) = broken {
        let refused = apocalypse.clone().refusal(real, broken.type_id, LOW)?;
        assert!(matches!(refused, FitRefusal::FitFailed { .. } | FitRefusal::Skills { .. } | FitRefusal::NotThatShip { .. }), "{refused:?}");
    }
    // R18, R19, R21: a rig is destroyed, never unfitted; a charged module stays; a
    // subsystem only swaps.
    let mut rigged = apocalypse.clone();
    let rig = rigged.module(LARGE_RIG_CHEAP, RIG, false);
    let laser = rigged.module(MEGA_PULSE_LASER, HIGH, false);
    rigged.charge(MULTIFREQUENCY_L, HIGH, 1, true);
    let unfit = |items| FitRequest::Unfit { items, to: UnfitTarget::Hangar };
    assert_eq!(rigged.plan(real, unfit(vec![rig]))?.err(), Some(FitRefusal::RigManual));
    assert_eq!(rigged.plan(real, unfit(vec![laser]))?.err(), Some(FitRefusal::Charged));
    let mut legion = Stage::hull(real, LEGION);
    let subsystem = legion.module(LEGION_DEFENSIVE, SUBSYSTEM + 1, false);
    assert_eq!(legion.plan(real, unfit(vec![subsystem]))?.err(), Some(FitRefusal::CantUnfitSubsystem));
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn autofit_takes_the_lowest_free_slot_and_a_fit_is_planned_offline() -> Result<()> {
    let real = real()?;
    let mut stage = Stage::hull(real, APOCALYPSE);
    stage.module(MEGA_PULSE_LASER, HIGH, false);
    stage.module(MEGA_PULSE_LASER, HIGH + 1, false);
    let plan = stage.fit(real, MEGA_PULSE_LASER, flags::AUTO_FIT)?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    let [FitStep::Fit { flag, .. }] = steps(&plan) else { bail!("one fit step") };
    assert_eq!(*flag, HIGH + 2);
    assert!(plan.commit.offline.is_empty() && plan.commit.cleared_banks.is_empty() && plan.leading.is_empty());
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn unfitting_or_moving_a_banked_module_clears_its_bank_and_tells_the_client_first() -> Result<()> {
    let real = real()?;
    let mut stage = Stage::hull(real, APOCALYPSE);
    let lasers: Vec<u64> = (HIGH..HIGH + 3).map(|flag| stage.module(MEGA_PULSE_LASER, flag, true)).collect();
    stage.bank(lasers[0], &lasers[1..]);
    for request in [
        FitRequest::Unfit { items: vec![lasers[1]], to: UnfitTarget::Hangar },
        FitRequest::Fit { items: vec![(lasers[2], stage.snapshot.profile.ship_item_id)], flag: HIGH + 5 },
    ] {
        let plan = stage.plan(real, request)?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
        assert_eq!(plan.commit.cleared_banks, vec![lasers[0]]);
        assert_eq!(plan.leading.len(), 1);
        assert_eq!(plan.leading[0].name, "OnWeaponGroupDestroyed");
    }
    // An unbanked module clears nothing.
    let lone = stage.module(MEGA_PULSE_LASER, HIGH + 6, true);
    let plan = stage.plan(real, FitRequest::Unfit { items: vec![lone], to: UnfitTarget::Hangar })?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    assert!(plan.commit.cleared_banks.is_empty() && plan.leading.is_empty());
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn a_weapon_bank_loads_as_one_split_evenly() -> Result<()> {
    let real = real()?;
    // Four lasers in one bank and three crystals: the three lowest slots, and the
    // notice that some modules were left empty.
    let mut lasers = Stage::hull(real, APOCALYPSE);
    let ids: Vec<u64> = (HIGH..HIGH + 4).map(|flag| lasers.module(MEGA_PULSE_LASER, flag, true)).collect();
    lasers.bank(ids[0], &ids[1..]);
    let crystals = lasers.stack(MULTIFREQUENCY_L, 3);
    let load = |modules: Vec<u64>, charge_type: u32, sources: Vec<u64>| FitRequest::Load { modules, charge_type, sources, quantity: None };
    let plan = lasers.plan(real, load(vec![ids[0]], MULTIFREQUENCY_L, vec![crystals]))?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    assert_eq!(loads(&plan), vec![(HIGH, 1), (HIGH + 1, 1), (HIGH + 2, 1)]);
    assert_eq!(notices(&plan), 1);
    // A Raven bank of two launchers: 30 missiles split 15/15 (not full: the notice);
    // 50 fill both to 20 and leave 10; a full bank is refused as one.
    let mut raven = Stage::hull(real, RAVEN);
    let launchers: Vec<u64> = (HIGH..HIGH + 2).map(|flag| raven.module(CRUISE_LAUNCHER, flag, true)).collect();
    raven.bank(launchers[0], &launchers[1..]);
    let mut thirty = raven.clone();
    let stack = thirty.stack(SCOURGE_CRUISE, 30);
    let plan = thirty.plan(real, load(vec![launchers[0]], SCOURGE_CRUISE, vec![stack]))?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    assert_eq!((loads(&plan), notices(&plan)), (vec![(HIGH, 15), (HIGH + 1, 15)], 1));
    let mut fifty = raven.clone();
    let stack = fifty.stack(SCOURGE_CRUISE, 50);
    let plan = fifty.plan(real, load(vec![launchers[1]], SCOURGE_CRUISE, vec![stack]))?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    assert_eq!((loads(&plan), notices(&plan)), (vec![(HIGH, 20), (HIGH + 1, 20)], 0));
    let mut full = raven.clone();
    full.charge(SCOURGE_CRUISE, HIGH, 20, false);
    full.charge(SCOURGE_CRUISE, HIGH + 1, 20, false);
    let stack = full.stack(SCOURGE_CRUISE, 50);
    let refused = full.plan(real, load(vec![launchers[0]], SCOURGE_CRUISE, vec![stack]))?.err();
    assert_eq!(refused, Some(FitRefusal::NoCapacityInGroup));
    // Unbanked, a launcher simply fills.
    let mut lone = Stage::hull(real, RAVEN);
    let launcher = lone.module(CRUISE_LAUNCHER, HIGH, true);
    let stack = lone.stack(SCOURGE_CRUISE, 50);
    let plan = lone.plan(real, load(vec![launcher], SCOURGE_CRUISE, vec![stack]))?.map_err(|r| anyhow::anyhow!("{r:?}"))?;
    assert_eq!((loads(&plan), notices(&plan)), (vec![(HIGH, 20)], 0));
    Ok(())
}

/// Run 8 (4 Dec 2026): Make Active on the GM's `/raven` and `/apoc` hulls was
/// refused with "ship prime projection failed". Every assembled ship in the real
/// pilot's station hangar is previewed, planned and projected as the boarding
/// commit does (`ShipBoardingService`), so the cause carries its context.
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn the_real_pilots_hangar_ships_project_their_boarding_reply() -> Result<()> {
    use crucysian_storage::docked_ship_transitions::{BoardingPreview, DockedShipRequest, require_ship_skills};
    let real = real()?;
    let deps = real.dogma.dependencies();
    let profile = &real.pilot.snapshot.profile;
    let station = profile.station_id.context("a docked pilot")?;
    let ships: Vec<u64> = {
        let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let database = std::env::var_os("CRUCYSIAN_REAL_DB").map_or_else(|| project.join("runtime/crucysian.sqlite"), PathBuf::from);
        let read = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut statement = read.prepare(
            "SELECT i.id, i.type_id FROM items i JOIN item_metadata m ON m.item_id=i.id
             WHERE i.owner_id=?1 AND i.location_id=?2 AND m.flag_id=?3 AND m.encoded_singleton=1 AND i.id<>?4 ORDER BY i.id",
        )?;
        let rows = statement.query_map(
            rusqlite::params![profile.character_id as i64, station as i64, flags::HANGAR, profile.ship_item_id as i64],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        let mut ships = Vec::new();
        for row in rows {
            let (id, type_id) = row?;
            if deps.catalogs.types.classify(type_id as u64)?.category_id == 6 {
                ships.push(id as u64);
            }
        }
        ships
    };
    ensure!(!ships.is_empty(), "the pilot has no other assembled ship in the hangar");
    let limits = Limits { bytes: 33_554_432, nodes: 4_194_304, depth: 32, container_items: 1_048_576, shared: 4_194_304 };
    let mut failures = Vec::new();
    let (mut projected, mut refused) = (0, 0);
    for ship in ships {
        let attempt = || -> Result<bool> {
            let current = real._storage.character_state_snapshot(profile.account_id, profile.character_id)?;
            let request = DockedShipRequest {
                account_id: current.account_id,
                character_id: current.character_id,
                expected_context_revision: current.context_revision,
                expected_data_revision: current.data_revision,
                old_ship_id: current.ship_item_id,
                new_ship_id: ship,
                now_filetime: crate::clock::filetime_now()?,
                at_sim_time: deps.clock.now()?,
            };
            let BoardingPreview::Ready { before, after, .. } = real._storage.preview_docked_ship(request, Arc::clone(&deps.skill_rules))? else {
                bail!("skill settlement pending");
            };
            let required = real.dogma.requirements().direct(u32::try_from(after.profile.ship_type_id)?)?;
            if require_ship_skills(&before.skills, &required).is_err() {
                return Ok(false);
            }
            let (plan, world) = real.dogma.boarding_plan(&before, &after).context("boarding plan")?;
            let mut after = *after;
            for state in &mut after.module_states {
                if plan.offline_modules.contains(&state.module_id) {
                    state.online = false;
                }
            }
            let prepared = PreparedDockedDogma { snapshot: after, charges: real.pilot.charges.clone(), world };
            let state = crate::dogma_service::project_ship_state(&prepared, request.at_sim_time, limits).context("ship state")?;
            crucysian_protocol::encode_legacy(&state, limits).context("ship state encoding")?;
            crate::dogma_service::project_ship_prime(&prepared, deps, request.at_sim_time, limits).context("ship prime")?;
            Ok(true)
        };
        match attempt() {
            Ok(true) => projected += 1,
            Ok(false) => refused += 1,
            Err(error) => failures.push(format!("ship {ship}: {error:#}")),
        }
    }
    ensure!(projected > 0, "no eligible assembled hulls were projected");
    eprintln!("{projected} eligible hulls projected, {refused} refused by the same skill check as boarding");
    ensure!(failures.is_empty(), "{}", failures.join("
"));
    Ok(())
}

/// Run 8 (4 Dec 2026): `/raven` took 22 ms and `/apoc` 14.8 ms. Times the kit
/// planner (`gm::plan_kit`, before the grant and fitting transaction) on
/// the real pilot. Run with `--release` for numbers that mean anything.
#[test]
#[ignore = "release timing with the installed Crucible catalogs"]
fn gm_kit_planning_timing() -> Result<()> {
    let real = real()?;
    let deps = real.dogma.dependencies();
    for spec in [&super::gm::CARACAL, &super::gm::CARACAL_NAVY, &super::gm::RAVEN_NAVY, &super::gm::RAVEN, &super::gm::RAVEN_TORPEDO, &super::gm::APOCALYPSE, &super::gm::SNOWBALLS] {
        let mut times = Vec::new();
        let (mut fitted, mut report) = (0, String::new());
        let at_sim = deps.clock.now()?;
        for _ in 0..21 {
            let mut timer = crate::phase_timer::PhaseTimer::start(String::new());
            let start = std::time::Instant::now();
            let kit = super::gm::plan_kit(deps, real.dogma.requirements(), &real.pilot.snapshot, spec, at_sim, &mut timer)?;
            times.push(start.elapsed().as_secs_f64() * 1e3);
            fitted = kit.fitting.fits.len() + kit.fitting.online.len();
            report = kit.report.text(spec);
            if matches!(spec.hull, 17634 | 17636) {
                assert_eq!(kit.fitting.fits.len(), spec.candidates.len(), "{report}");
                assert_eq!(kit.fitting.online.len(), spec.candidates.len() - 3, "{report}");
                assert_eq!(kit.fitting.loads.len(), if spec.hull == 17634 { 6 } else { 7 }, "{report}");
            }
            let cargo = &kit.fitting.cargo;
            assert_eq!(cargo.len(), spec.ammo.len(), "{} carries every ammo type: {report}", spec.command);
            for type_id in spec.ammo {
                let granted: u64 = kit.grants.iter().filter(|grant| grant.type_id == *type_id).map(|grant| u64::from(grant.quantity)).sum();
                assert!(granted >= 5_000, "{} {type_id}: {granted}", spec.command);
            }
            let mut held = 0.0;
            for &(source, spare) in cargo {
                held += deps.catalogs.types.columns(u64::from(kit.grants[source].type_id))?.volume * spare as f64;
            }
            assert!(held <= kit.fitting.cargo_capacity, "{} cargo {held}", spec.command);
            for &(source, spare) in cargo {
                let loaded: u64 = kit.fitting.loads.iter().filter(|load| load.source == source).map(|load| load.quantity).sum();
                assert_eq!(u64::from(kit.grants[source].quantity), loaded + spare);
            }
        }
        times.sort_by(f64::total_cmp);
        eprintln!("{} plan ({fitted} fit and online steps): median {:.3} ms, max {:.3} ms. {report}", spec.command, times[10], times[20]);
    }
    Ok(())
}

/// Run 8 (4 Dec 2026): `/apoc` skipped both Heat Sink I 2363 as ModuleFitFailed
/// (R17: an effect would not compile). Every module and charge of a GM kit compiles.
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn every_gm_kit_type_compiles() -> Result<()> {
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    // /gmships includes the Dagger. The absent skill type still belongs in
    // both fitting selectors and the boarding eligibility check.
    let dagger = 12036;
    let unavailable_skill = 12094;
    let facts = catalogs.metadata.world_type(&catalogs.types, &catalogs.dogma, dagger)?;
    assert!(facts.required_skills.contains(&unavailable_skill));
    assert!(real.dogma.requirements().direct(dagger)?.contains(&(unavailable_skill, 1)));
    let mut failures = Vec::new();
    for spec in [&super::gm::CARACAL, &super::gm::CARACAL_NAVY, &super::gm::RAVEN_NAVY, &super::gm::RAVEN, &super::gm::RAVEN_TORPEDO, &super::gm::APOCALYPSE, &super::gm::SNOWBALLS] {
        for type_id in spec.candidates.iter().flat_map(|c| std::iter::once(c.module).chain(c.charge)).chain(spec.ammo.iter().copied()) {
            if let Err(error) = catalogs.compile_type(type_id) {
                failures.push(format!("{} {type_id}: {error:#}", spec.command));
            }
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("
"));
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn a_boarded_ships_banks_travel_in_its_ship_state() -> Result<()> {
    use crucysian_protocol::{Value, decode, encode_legacy};
    let real = real()?;
    let mut stage = Stage::hull(real, APOCALYPSE);
    let lasers: Vec<u64> = (HIGH..HIGH + 2).map(|flag| stage.module(MEGA_PULSE_LASER, flag, true)).collect();
    stage.bank(lasers[0], &lasers[1..]);
    let prepared = stage.prepared(real)?;
    let limits = Limits::default();
    let graph = crate::dogma_service::project_ship_state(&prepared, real.dogma.dependencies().clock.now()?, limits)?;
    let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
    let Value::Tuple(parts) = &graph.nodes[graph.root] else { bail!("shipState") };
    let Value::Dict(banks) = &graph.nodes[parts[2]] else { bail!("wbData") };
    assert_eq!(banks.len(), 1);
    assert!(matches!(graph.nodes[banks[0].0], Value::Int(master) if master as u64 == lasers[0]));
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn docked_login_primes_a_fitted_ship_by_its_own_id() -> Result<()> {
    use crucysian_protocol::{Value, decode, encode_legacy};

    let real = real()?;
    let mut stage = Stage::hull(real, APOCALYPSE);
    let laser = stage.module(MEGA_PULSE_LASER, HIGH, true);
    let crystal = stage.charge(MULTIFREQUENCY_L, HIGH, 1, true);
    let booster = stage.module(3576, 19, true);
    stage.charge(11289, 19, 4, false);
    let prepared = stage.prepared(real)?;
    let ship = i64::try_from(prepared.snapshot.profile.ship_item_id)?;
    let deps = real.dogma.dependencies();
    let limits = Limits::default();
    let mut timer = crate::phase_timer::PhaseTimer::start(String::new());
    let graph = crate::dogma_service::project_all_info_for(
        &prepared, deps, deps.clock.now()?, true, false, limits, &mut timer,
    )?;
    let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
    let Value::Instance { state, .. } = graph.nodes[graph.root] else { bail!("GetAllInfo result"); };
    let Value::Dict(fields) = &graph.nodes[state] else { bail!("GetAllInfo fields"); };
    let &(_, locations) = fields.iter()
        .find(|(key, _)| matches!(&graph.nodes[*key], Value::Bytes(name) if name == b"locationInfo"))
        .context("locationInfo")?;
    let Value::Dict(locations) = &graph.nodes[locations] else { bail!("docked locations"); };
    let [(location, batches)] = locations.as_slice() else { bail!("one primed location"); };
    assert_eq!(graph.nodes[*location], Value::Int(ship));
    let Value::List(batches) = &graph.nodes[*batches] else { bail!("location info batches"); };
    let [batch] = batches.as_slice() else { bail!("one fitted ship batch"); };
    let Value::Dict(items) = &graph.nodes[*batch] else { bail!("ship items"); };
    // The target resolves the hull by this equal key before its unordered walk.
    assert!(items.iter().any(|(key, _)| graph.nodes[*key] == graph.nodes[*location]));
    for item in [laser, crystal, booster] {
        assert!(items.iter().any(|(key, _)| graph.nodes[*key] == Value::Int(item as i64)));
    }
    assert!(items.iter().any(|(key, _)| {
        matches!(&graph.nodes[*key], Value::Tuple(ids) if ids.len() == 3
            && graph.nodes[ids[0]] == Value::Int(ship)
            && graph.nodes[ids[1]] == Value::Int(19)
            && graph.nodes[ids[2]] == Value::Int(11289))
    }));
    Ok(())
}

/// Real activatable effects compile to what their data says. The
/// types are each effect's lowest published default holder (static_cache_800007).
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn activation_programs_compile_from_the_real_data() -> Result<()> {
    use crate::dogma_service::{
        EnvironmentItem::Ship,
        activation::{Compiled, EffectProgram, Event, compile_activation, default_activation},
    };
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    let program = |effect: u32, type_id: u32| -> Result<Arc<EffectProgram>> {
        ensure!(default_activation(catalogs, type_id)? == Some(effect), "type {type_id} does not default to {effect}");
        match compile_activation(catalogs, effect, type_id)? {
            Compiled::Program(program) => Ok(program),
            Compiled::Unsupported => bail!("effect {effect} on {type_id} unsupported"),
        }
    };
    // Small Shield Booster I 399: shieldCharge (264) += shieldBonus (68) at the start.
    let booster = program(4, 399)?;
    assert_eq!((booster.at_start.as_slice(), booster.at_end.as_slice()), ([Event::Increment { env: Ship, attribute: 264, by: 68 }].as_slice(), [].as_slice()));
    assert_eq!((booster.policy.duration, booster.policy.discharge, booster.policy.warp_safe), (Some(73), Some(6), true));
    // Small Armor Repairer I 523: armorDamage (266) -= armorDamageAmount (84) at the end.
    let repairer = program(27, 523)?;
    assert_eq!(repairer.at_end, [Event::Decrement { env: Ship, attribute: 266, by: 84 }]);
    // A laser 450: Attack(damageMultiplier 64), targeted and offensive, effects.Laser.
    let laser = program(10, 450)?;
    assert_eq!(laser.at_start, [Event::Attack { multiplier: 64 }]);
    assert!(laser.targeted() && laser.policy.offensive && laser.policy.guid.as_deref() == Some(b"effects.Laser".as_slice()));
    assert_eq!((laser.policy.range, laser.policy.falloff, laser.policy.tracking), (Some(54), Some(158), Some(160)));
    // The afterburner 438: maxVelocity PostMul and mass ModAdd, both on the ship.
    let afterburner = program(1253, 438)?;
    let targets: Vec<(u32, i8)> = afterburner.modifiers.iter().map(|p| (p.target_attribute, p.association)).collect();
    assert_eq!(targets, [(4, 2), (37, 4)]);
    assert!(afterburner.at_start.is_empty() && !afterburner.modifies_target());
    // A hardener 11277 (modifiers only); a cap booster 577 (PowerBoost); a web 526
    // and a neutralizer 533 reach their target; a missile 202 launches.
    assert!(!program(2098, 11277)?.modifiers.is_empty());
    assert_eq!(program(48, 577)?.at_start, [Event::PowerBoost]);
    assert!(program(586, 526)?.modifies_target());
    assert!(program(2303, 533)?.modifies_target());
    assert_eq!(program(9, 202)?.at_start, [Event::LaunchMissile]);
    // A launcher's own effect does nothing: its charge decides (00877:1204-1214).
    assert!(program(101, 499)?.events().next().is_none());
    // Ore lasers past their target checks (`miningLaser`): Miner I 483, Miner II 482,
    // a strip miner 17482, a deep core laser 12108 and an ice harvester 16278; and
    // a mining drone 1202 (`mining`). Mine at each cycle's end.
    for (effect, laser) in [(67, 483), (67, 482), (67, 17482), (67, 12108), (67, 16278), (17, 1202)] {
        let miner = program(effect, laser)?;
        assert!(miner.at_start.is_empty() && miner.at_end == [Event::Mine] && miner.targeted());
    }
    assert_eq!(program(2726, 25266)?.at_end, [Event::Mine]);
    // Those whose data says nothing of what they do, and the operands that take nothing.
    assert_eq!(program(3250, 530)?.at_start, [Event::Leech { by: 90 }]);
    let pulse = program(38, 1547)?;
    assert_eq!((pulse.at_start.as_slice(), pulse.read_attributes().collect::<Vec<_>>()), ([Event::Pulse].as_slice(), vec![114, 116, 117, 118]));
    assert_eq!(program(2255, 24348)?.at_start, [Event::Tractor]);
    assert_eq!(program(2757, 25861)?.at_end, [Event::Salvage]);
    assert_eq!(program(104, 1810)?.at_start, [Event::LaunchFof]);
    assert!(program(3380, 4248)?.modifies_self() && program(3380, 4248)?.does(Event::WarpField));
    let cloak = program(607, 11370)?;
    assert!(cloak.endless() && cloak.modifies_self() && !cloak.policy.warp_safe && program(980, 11578)?.policy.warp_safe);
    Ok(())
}

/// An afterburner running adds its mass and
/// multiplies the hull's speed by `1 + speedFactor x speedBoostFactor x calc /
/// mass`, mass after the module's own `massAddition` (the division is the data's
/// own `massFactor`, effect 1171); the pilot is told both.
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn a_running_afterburner_speeds_the_profile_by_the_mass_rule() -> Result<()> {
    use crate::space::combat::profile::pilot_profile;
    const AFTERBURNER: u32 = 438;
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    let mut stage = Stage::hull(real, RIFTER);
    let module = stage.module(AFTERBURNER, 19, true);
    let prepared = stage.prepared(real)?;
    let idle = pilot_profile(&prepared.world, &prepared.snapshot, catalogs, &[], &[], None)?;
    let running = pilot_profile(&prepared.world, &prepared.snapshot, catalogs, &[(module, 1253)], &[], Some(&idle.world))?;
    let (before, after) = (idle.profile.motion.context("motion")?, running.profile.motion.context("motion")?);
    let world = &prepared.world;
    let mass = before.mass + world.attribute(module, 796)?;
    let factor = 1.0 + world.attribute(module, 20)? * world.attribute(module, 567)? * catalogs.dogma.type_base_or_default(AFTERBURNER, 576)?.context("calc")? / mass;
    assert!((after.mass - mass).abs() < 1e-6, "{} vs {mass}", after.mass);
    assert!((after.max_velocity - before.max_velocity * factor).abs() < 1e-6, "{} vs {}", after.max_velocity, before.max_velocity * factor);
    assert!(after.max_velocity > before.max_velocity && factor < 10.0, "factor {factor}");
    let changed: Vec<(u64, u32)> = running.changes.iter().map(|d| (d.item_id, d.attribute_id)).collect();
    let ship = prepared.snapshot.profile.ship_item_id;
    assert!(changed.contains(&(ship, 4)) && changed.contains(&(ship, 37)), "{changed:?}");
    assert_eq!(running.profile.active, [(module, 1253)]);
    Ok(())
}

/// Incoming effects: a running Stasis Webifier I (526, effect
/// 586 `decreaseTargetSpeed`) on one pilot's ship lands in the target's profile
/// through the target's `incoming`: its `maxVelocity` falls by the web's evaluated
/// `speedFactor` (20, a percentage), the target's pilot is told, and the web's own
/// world takes none of it.
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn a_web_on_another_ship_slows_its_profile() -> Result<()> {
    use crate::space::combat::{Incoming, profile::pilot_profile};
    const WEB: u32 = 526;
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    let mut source = Stage::hull(real, RIFTER);
    let web = source.module(WEB, 19, true);
    let source = source.prepared(real)?;
    let running = pilot_profile(&source.world, &source.snapshot, catalogs, &[(web, 586)], &[], None)?;
    let source_ship = source.snapshot.profile.ship_item_id;
    assert_eq!(running.world.attribute(source_ship, 37)?, source.world.attribute(source_ship, 37)?);
    let mut target = Stage::hull(real, RAVEN);
    target.next = STAGED_ITEMS << 1;
    let target = target.prepared(real)?;
    let idle = pilot_profile(&target.world, &target.snapshot, catalogs, &[], &[], None)?;
    let incoming = Incoming { item: web, type_id: WEB, effect: 586,
        source: crate::space::combat::profile::IncomingSource::World(Arc::clone(&running.world)) };
    let webbed = pilot_profile(&target.world, &target.snapshot, catalogs, &[], &[incoming], Some(&idle.world))?;
    let factor = 1.0 + running.world.attribute(web, 20)? / 100.0;
    let (before, after) = (idle.profile.motion.context("motion")?.max_velocity, webbed.profile.motion.context("motion")?.max_velocity);
    assert!(factor < 1.0 && (after - before * factor).abs() < 1e-6, "{before} -> {after}, factor {factor}");
    assert_eq!(webbed.profile.incoming, [web]);
    let ship = target.snapshot.profile.ship_item_id;
    assert!(webbed.changes.iter().any(|d| d.item_id == ship && d.attribute_id == 37), "{:?}", webbed.changes);
    Ok(())
}

/// A launcher's profile carries its loaded missile as the data has
/// it (Scourge Cruise Missile 203: missileLaunching 9, aimed, at least 3,750 m/s for 20 s,
/// a 300 m ball of 1,250 kg and agility 1,000, cloud at most 300 m at 69 m/s or more,
/// 4.5/5.5), and
/// the pilot's missile damage multiplier.
#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn a_launchers_profile_carries_its_missile() -> Result<()> {
    use crate::dogma_service::activation::Event;
    use crate::space::combat::profile::pilot_profile;
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    let mut stage = Stage::hull(real, RAVEN);
    let launcher = stage.module(CRUISE_LAUNCHER, HIGH, true);
    stage.charge(SCOURGE_CRUISE, HIGH, 20, false);
    let prepared = stage.prepared(real)?;
    let profile = pilot_profile(&prepared.world, &prepared.snapshot, catalogs, &[], &[], None)?.profile;
    let module = profile.modules.get(&launcher).context("launcher profile")?;
    assert_eq!(module.effect.as_ref().map(|e| e.effect), Some(101));
    let charge = module.charge.as_ref().context("loaded charge")?;
    let missile = charge.missile.as_ref().context("missile profile")?;
    // 300 kinetic, raised by the pilot's skills and the hull's bonus.
    assert_eq!((charge.type_id, charge.quantity), (SCOURGE_CRUISE, 20));
    assert!(charge.damage[2] >= 300.0 && [0, 1, 3].iter().all(|i| charge.damage[*i] == 0.0), "{:?}", charge.damage);
    assert!(missile.program.targeted() && missile.program.at_start == [Event::LaunchMissile]);
    assert_eq!((missile.radius, missile.mass, missile.agility, missile.aimed), (300.0, 1_250.0, 1_000.0, true));
    assert!(missile.max_velocity >= 3_750.0 && missile.flight_ms >= 20_000.0, "{} m/s, {} ms", missile.max_velocity, missile.flight_ms);
    // The pilot's skills shrink the cloud and speed it up.
    assert!(missile.explosion_radius <= 300.0 && missile.explosion_velocity >= 69.0, "{missile:?}");
    assert_eq!((missile.reduction_factor, missile.reduction_sensitivity), (4.5, 5.5));
    assert!(profile.missile_damage_multiplier >= 1.0);
    Ok(())
}

#[test]
#[ignore = "loads the working universe's catalogs read-only and the installed client"]
fn an_overload_changes_its_module_and_every_one_compiles() -> Result<()> {
    use crate::dogma_service::activation::{Compiled, compile_activation, overload_effect};
    use crate::space::combat::profile::pilot_profile;
    const SHIELD_BOOSTER: u32 = 399;
    let real = real()?;
    let catalogs = &real.dogma.dependencies().catalogs;
    let mut overloadable = 0;
    for type_id in 1..=u32::from(u16::MAX) {
        let Ok(Some(effect)) = overload_effect(catalogs, type_id) else { continue };
        let Compiled::Program(program) = compile_activation(catalogs, effect, type_id)? else { bail!("overload {effect} on {type_id} unsupported") };
        ensure!(program.modifies_self() && !program.modifies_target(), "overload {effect} on {type_id} changes nothing of its own");
        overloadable += 1;
    }
    assert_eq!(overloadable, 1653);

    let mut stage = Stage::hull(real, RIFTER);
    let module = stage.module(SHIELD_BOOSTER, 19, true);
    let prepared = stage.prepared(real)?;
    let idle = pilot_profile(&prepared.world, &prepared.snapshot, catalogs, &[], &[], None)?.profile;
    let facts = &idle.modules[&module];
    let overload = facts.heat.overload.context("overload")?;
    assert!(facts.heat.hp == 40.0 && overload.absorption > 0.0 && overload.damage > 0.0 && overload.thermodynamics == 1);
    assert!(idle.heat.generation > 0.0 && idle.heat.racks.iter().all(|r| r.capacity == 100.0 && r.dissipation == 0.01 && r.slots > 0.0));
    assert!(idle.heat.repair_rate >= 10.0 && idle.heat.repair_cost > 0.0);
    let hot = pilot_profile(&prepared.world, &prepared.snapshot, catalogs, &[(module, overload.effect)], &[], None)?.profile;
    let (cold, hot) = (facts.effect.as_ref().context("effect")?, hot.modules[&module].effect.as_ref().context("effect")?.clone());
    assert!(hot.duration_ms < cold.duration_ms && hot.value(68) > cold.value(68), "{cold:?} {hot:?}");
    Ok(())
}
