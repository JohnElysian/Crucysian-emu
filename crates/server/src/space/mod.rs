//! Space: solar systems a pilot can fly in. One owner task per loaded system holds
//! its ballpark (system.rs); fixed contents are prepared once and shared
//! (statics.rs); destiny payloads are built in the client's shapes (wire.rs).
//!
//! The client's way in, which this serves: undocking is the station `Exit` ->
//! `PerformSessionChange('undock', ship.Undock(shipID, ignoreContraband,
//! onlineModules=...))` (00090:595-707); the session change to the solar system
//! makes michelle add a ballpark (00318:74-84), bind `Moniker('beyonce',
//! solarsystemID)` (00318:596-597) and call `beyonce.GetFormations()` (00318:228);
//! it then expects `DoDestinyUpdate` with a SetState (00318:748-806) and sends its
//! movement as `Cmd*` calls on the bound ballpark. Docking is
//! `PerformSessionChange('dock', bp.CmdDock, stationID, shipID)` (00803:4587-4593),
//! sent once the ship is within 2,500 m of the station (00803:5850-5861). A
//! stargate jump is `PerformSessionChange('Jump', bp.CmdStargateJump, fromGateID,
//! toGateID, session.shipid)` once within 2,500 m of the gate (00803:4644-4671).
pub(crate) mod bounties;
#[cfg(feature = "day-test")]
pub mod exercise;
mod cargo;
mod customs;
pub(crate) mod combat;
pub(crate) mod loss;
mod loot;
mod keeper;
pub(crate) use keeper::Keeper;
mod mining;
mod npc;
mod saves;
pub mod performance;
pub(crate) use npc::Request as NpcRequest;
#[cfg(test)]
pub(crate) use npc::verify_real_catalog as verify_npc_catalog;
pub(crate) mod statics;
pub(crate) mod system;
mod travel;
pub(crate) mod wire;

use crate::{
    bindings::{BallparkBinding, BoundService, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    broadcast::PreparedBroadcast,
    chat::ChatContextScopes,
    docked_relocation_service::{DockedRelocationService, SpaceCapture, SpaceStep},
    dogma_service::DogmaService,
    login::LoginSession,
    outbound::OutboundHub,
    phase_timer::PhaseTimer,
    service_registry::{HandlerFuture, PreSessionChange, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, ids, insurance::InsuranceQuotePublication, limits::ServerLimits, simulation_clock::SimulationClock,
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_simulation::destiny::{Ball, FLAG_INTERACTIVE, FLAG_MASSIVE, Vector};
use crucysian_storage::{CharacterStateSnapshot, Storage, combat_checkpoint::Checkpoint, space::SpaceMove};
use statics::{SceneryTypes, StaticsCache, SystemStatics, UndockCatalog};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use system::{Command, DummySpec, INTERACTION_RANGE, JumpRefusal, Order, Place, ProfileJob, ProfileSink, ShipEntry, SystemConfig};
use tokio::sync::{mpsc, oneshot};
use wire::ShipSlim;

/// The methods `beyonce` answers unbound; everything else is on the bound ballpark.
/// `const.minAutoPilotWarpInDistance` (01750:2897).
const AUTOPILOT_WARP_IN_RANGE: f64 = 15_000.0;
pub const BEYONCE_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject", "GetFormations"];
/// The client's refusals, from its own message table (1000001) and English text
/// (resLocalization en-us): "Please get within {maxdist} meters of the stargate to
/// jump." (message 1329, body 259222; the autopilot catches it by name and closes
/// in, 00041:211); "You need to be within {maxdist} meters of the station to dock
/// with it. Current distance is {currdist} meters." (1328, body 259224); "You
/// cannot do that while warping." (1565, raised bare by the client itself,
/// 00803:5211); "Can't navigate while jumping" (1567).
const NOT_CLOSE_ENOUGH_TO_JUMP: &str = "NotCloseEnoughToJump";
const NOT_CLOSE_ENOUGH_TO_DOCK: &str = "NotCloseEnoughToDock";
const SHIP_IN_WARP: &str = "ShipInWarp";
const SHIP_JUMPING: &str = "ShipJumping";
/// Warp factor per unit of base warp speed x multiplier: the client shows warp
/// speed as base * multiplier * 3 AU/s (00460:1264) and the target's warp cruises at
/// factor * 0.1 AU/s (0x10020a54-0x10020a65), so factor = 30 * base * multiplier.
const WARP_FACTOR_PER_SPEED: f64 = 30.0;
/// JumpOut.DelayedHide waits 880 simulation milliseconds before hiding the ship
/// (00541:65–98). Keep the old client scene for that part of the departure.
const JUMP_OUT_PLAYBACK: i64 = 880 * 10_000;
/// Bound-object cache kind for the ballpark (unique among bindings.rs kinds).
pub(crate) const BALLPARK_CACHE_KIND: u8 = 41;

type SystemSenders = Mutex<HashMap<u64, mpsc::Sender<Command>>>;

pub struct SpaceService {
    /// This service, for the blocking steps it hands to workers and systems.
    me: std::sync::Weak<SpaceService>,
    storage: Storage,
    work: BlockingWork,
    hub: Arc<OutboundHub>,
    dogma: Arc<DogmaService>,
    wrecks: loss::WreckCatalog,
    /// What the insurers hold hulls to be worth; None without an insurance catalog.
    insurance: Option<Arc<InsuranceQuotePublication>>,
    wars: Arc<crate::wars::WarBook>,
    ores: mining::OreCatalog,
    npcs: Arc<npc::NpcCatalog>,
    pub(crate) mission_catalog: std::sync::OnceLock<Arc<crate::missions::catalog::Catalog>>,
    npc_settings: npc::Settings,
    clock: Arc<SimulationClock>,
    pub(crate) performance: Arc<performance::Meter>,
    transitions: Arc<DockedRelocationService>,
    statics: Arc<StaticsCache>,
    systems: Arc<SystemSenders>,
    checkpoints: saves::Queue,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    commands: usize,
    ships: usize,
    /// Containers one system holds (`space_containers`).
    containers: usize,
    idle: Duration,
}

impl SpaceService {
    pub(crate) async fn npc_command(&self, pilot: &CharacterStateSnapshot, request: &NpcRequest)
        -> Result<std::result::Result<String, UserErrorArgs>> {
        use system::NpcOperation as Action;
        use UserErrorArgs::Reason;
        if !pilot.is_in_space() { return Ok(Err(Reason("Use this in space."))); }
        let action = match request {
            NpcRequest::Spawn { subject, mix, fleet } => match self.prepare_spawns(subject, *mix, *fleet) {
                Ok(types) => Action::Spawn { types, warp: *fleet },
                Err(reason) => return Ok(Err(reason)),
            },
            NpcRequest::Wave(count) => {
                if !(1..=self.npc_settings.wave_max).contains(count) || (*count as usize) >= self.npc_settings.system_max {
                    return Ok(Err(Reason("Wave count is outside the configured range.")));
                }
                let mut waves = Vec::new();
                for stage in 0..*count {
                    let pool = self.npcs.pirates.iter().filter(|ty| ty.asteroid && ty.tier == (stage as usize).min(4)).collect::<Vec<_>>();
                    if pool.is_empty() { return Ok(Err(Reason("The NPC catalog has no pirates for that wave."))); }
                    waves.push((0..stage + 2).map(|_| Arc::clone(pool[pick_index(pool.len())])).collect());
                }
                Action::Waves(waves)
            }
            NpcRequest::Concord => Action::Concord,
            NpcRequest::Clear => Action::Clear,
            NpcRequest::ClearWrecks => Action::ClearWrecks,
            NpcRequest::Nuke => Action::Nuke,
            NpcRequest::Speed(scale) => Action::Speed(*scale),
            NpcRequest::Boom => Action::Boom,
            NpcRequest::Teleport(input) => {
                let (database, system, input) = (self.storage.clone(), pilot.solar_system_id, input.clone());
                let Some(target) = self.work.submit(move || database.space_target_id(system, &input))?.await?? else {
                    return Ok(Err(Reason("No matching target in this system. Use /solar SYSTEM for another system.")));
                };
                Action::Teleport(target)
            }
        };
        let ship_id = pilot.ship_item_id;
        Ok(self.pilot_command(pilot, move |reply| Command::Npc { ship_id, action, reply }).await?
            .unwrap_or(Err("Use this in space.")).map_err(Reason))
    }

    pub(crate) fn npc_spawn_limit(&self) -> u32 {
        self.npc_settings.spawn_max
    }

    /// Blocking on a system's first use: a belt rock's type and position, when
    /// `ball` names one at a belt of `system_id`.
    pub(crate) fn belt_asteroid_blocking(&self, system_id: u64, ball: i64) -> Result<Option<(u32, [f64; 3])>> {
        if !ids::is_belt_asteroid(ball) {
            return Ok(None);
        }
        let system = self.statics.system(system_id)?;
        self.ores.locate(&system, ball)
    }

    fn prepare_spawns(&self, input: &str, mix: bool, fleet: bool) -> std::result::Result<Vec<Arc<npc::NpcType>>, UserErrorArgs> {
        use UserErrorArgs::Reason;
        // A complete NPC name such as FON Frigate 1 takes precedence over a
        // trailing quantity. A known numeric type takes precedence as well.
        let (subject, count) = if !fleet && (!mix || input.parse::<u32>().is_err()) && self.npcs.exact(input) {
            (input, 1)
        } else if let Ok(count) = input.parse::<u32>() {
            ("", count)
        } else if let Some((subject, tail)) = input.rsplit_once(' ') && let Ok(count) = tail.parse::<u32>() {
            (subject, count)
        } else { (input, if fleet { 5 } else { 1 }) };
        if !(1..=self.npc_settings.spawn_max).contains(&count) {
            return Err(UserErrorArgs::CountRange { subject: "NPC count", max: self.npc_settings.spawn_max });
        }
        if fleet {
            let mut factions = self.npcs.pirates.iter().filter(|ty| ty.asteroid && ty.tier == 4)
                .filter_map(|ty| ty.faction).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
            let key = crucysian_domain::text::name_key(subject);
            if !key.is_empty() { factions.retain(|name| {
                let faction = crucysian_domain::text::name_key(name);
                faction.contains(&key) || key.starts_with(&faction)
            }); }
            if factions.is_empty() { return Err(Reason("Unknown pirate faction.")); }
            let faction = factions[pick_index(factions.len())];
            let pool = self.npcs.pirates.iter().filter(|ty| ty.asteroid && ty.faction == Some(faction)).collect::<Vec<_>>();
            let capital = pool.iter().copied().filter(|ty| ty.tier == 4).collect::<Vec<_>>();
            let mut result = vec![Arc::clone(capital[pick_index(capital.len())])];
            let escort = pool.iter().copied().filter(|ty| ty.tier < 4).collect::<Vec<_>>();
            if count > 1 && escort.is_empty() { return Err(Reason("That pirate faction has no escort types.")); }
            for stage in 1..count {
                let tier = (stage as usize - 1) % 4;
                let candidates = escort.iter().copied().filter(|ty| ty.tier == tier).collect::<Vec<_>>();
                let choices = if candidates.is_empty() { &escort } else { &candidates };
                result.push(Arc::clone(choices[pick_index(choices.len())]));
            }
            return Ok(result);
        }
        if !subject.is_empty() {
            let ty = self.npcs.find(subject).ok_or(Reason("No matching NPC ship."))?;
            return Ok(vec![ty; count as usize]);
        }
        // Unnamed spawns are belt rats, as `/wave` uses: the full pirate list also
        // holds incursion, officer, commander and sleeper types built for fleets.
        let pool = self.npcs.pirates.iter().filter(|ty| ty.asteroid).collect::<Vec<_>>();
        if pool.is_empty() { return Err(Reason("The NPC catalog has no armed pirate ships.")); }
        if !mix { return Ok(vec![Arc::clone(pool[pick_index(pool.len())]); count as usize]); }
        let mut available = pool.clone();
        Ok((0..count).map(|_| {
            if available.is_empty() {
                available.extend_from_slice(&pool);
            }
            let index = pick_index(available.len());
            Arc::clone(available.swap_remove(index))
        }).collect())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        hub: Arc<OutboundHub>,
        dogma: Arc<DogmaService>,
        clock: Arc<SimulationClock>,
        transitions: Arc<DockedRelocationService>,
        insurance: Option<Arc<InsuranceQuotePublication>>,
        wars: Arc<crate::wars::WarBook>,
        undock_catalog: &std::path::Path,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        server_limits: &ServerLimits,
        max_sessions: usize,
    ) -> Result<Arc<Self>> {
        let catalog = Arc::new(UndockCatalog::load(undock_catalog)?);
        let deps = dogma.boarding_dependencies();
        let scenery = Arc::new(SceneryTypes::load(&deps.catalogs.types, &deps.catalogs.dogma)?);
        let wrecks = loss::WreckCatalog::load(&storage)?;
        let ores = mining::OreCatalog::load(&deps.catalogs.types)?;
        let npcs = Arc::new(npc::NpcCatalog::load(&storage, &deps.catalogs)?);
        let npc_settings = npc::Settings::new(server_limits)?;
        let space = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            statics: Arc::new(StaticsCache::new(storage.clone(), catalog, scenery)),
            storage,
            work,
            hub,
            dogma,
            wrecks,
            insurance,
            wars,
            ores,
            npcs,
            mission_catalog: std::sync::OnceLock::new(),
            npc_settings,
            clock,
            performance: Arc::default(),
            transitions,
            systems: Arc::default(),
            checkpoints: saves::Queue::default(),
            strings,
            limits,
            commands: server_limits.space_commands_for(max_sessions),
            ships: server_limits.space_ships_for(max_sessions),
            containers: server_limits.space_containers,
            idle: Duration::from_secs(server_limits.space_idle_seconds.max(1)),
        });
        Ok(space)
    }

    /// The simulation tick a newly loaded system starts at: whole seconds of the
    /// simulation clock since this process started.
    fn first_tick(&self) -> Result<i32> {
        let elapsed = self.clock.now()? - self.clock.anchor();
        Ok(i32::try_from(elapsed / 10_000_000 + 1).unwrap_or(i32::MAX))
    }
    /// Blocking: a system's statics (prepared on first use) and its owner task.
    fn system_blocking(&self, system_id: u64) -> Result<(Arc<SystemStatics>, mpsc::Sender<Command>)> {
        let statics = self.statics.system(system_id)?;
        if let Ok(tx) = self.running_system(system_id) && !tx.is_closed() {
            return Ok((statics, tx));
        }
        let debris = self.load_debris(system_id)?;
        let ore_generation = mining::generation(self.clock.now()?);
        let rocks = self.ores.layout(&statics, self.storage.belt_depletion(system_id, ore_generation)?)?;
        let mut systems = self
            .systems
            .lock()
            .map_err(|_| anyhow!("space systems unavailable"))?;
        if let Some(tx) = systems.get(&system_id)
            && !tx.is_closed()
        {
            return Ok((statics, tx.clone()));
        }
        let (tx, rx) = mpsc::channel(self.commands.max(1));
        system::spawn(
            SystemConfig {
                statics: Arc::clone(&statics),
                debris,
                rocks,
                ore_generation,
                container_capacity: self.containers,
                hub: Arc::clone(&self.hub) as Arc<dyn system::UpdateSink>,
                limits: self.limits,
                first_tick: self.first_tick()?,
                ship_capacity: self.ships,
                npcs: Arc::clone(&self.npcs),
                npc_settings: self.npc_settings,
                idle: self.idle,
                clock: Arc::clone(&self.clock),
                performance: Arc::clone(&self.performance),
                seed: getrandom::u64()?,
                profiles: Arc::new(ProfileWorker { space: self.me.clone(), owner: tx.downgrade() }),
                wars: Arc::clone(&self.wars),
            },
            rx,
            Arc::downgrade(&self.systems),
        )?;
        systems.insert(system_id, tx.clone());
        Ok((statics, tx))
    }
    /// Send a command to a system's owner, restarting it if it had gone idle.
    fn send_blocking(&self, system_id: u64, command: Command) -> Result<()> {
        let (_, tx) = self.system_blocking(system_id)?;
        match tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(command)) => {
                // Another caller may have replaced the closed owner. Resolve
                // through the registry so both callers find the same owner.
                let (_, tx) = self.system_blocking(system_id)?;
                tx.try_send(command)
                    .map_err(|_| anyhow!("solar system {system_id} unavailable"))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                bail!("solar system {system_id} command queue is full")
            }
        }
    }

    /// A ship already in a running park needs no database or blocking
    /// worker to reach its owner. A cold or retiring owner follows the
    /// usual preparation path, keeping the same bounded inbox policy.
    async fn flight_command(&self, system_id: u64, command: Command) -> Result<()> {
        let command = match self.running_system(system_id) {
            Ok(tx) => match tx.try_send(command) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    bail!("solar system {system_id} command queue is full")
                }
                Err(mpsc::error::TrySendError::Closed(command)) => command,
            },
            Err(_) => command,
        };
        let space = self.self_arc()?;
        self.work.submit(move || space.send_blocking(system_id, command))?.await?
    }

    /// Send a command to a system's owner only if it is running (a result for a
    /// system that has gone idle concerns nobody).
    fn send_existing(&self, system_id: u64, command: Command) -> Result<()> {
        let tx = self.systems.lock().map_err(|_| anyhow!("space systems unavailable"))?.get(&system_id).cloned();
        match tx {
            Some(tx) => tx.try_send(command).map_err(|_| anyhow!("solar system {system_id} did not take the command")),
            None => Ok(()),
        }
    }
    /// A profile job, on a worker: the pilot's current state, if it
    /// still flies that ship in space, evaluated with the job's running modules.
    fn profile_blocking(&self, job: &ProfileJob) -> Result<Option<combat::ProfileUpdate>> {
        let profile = self.storage.character_state_snapshot(job.account, job.character)?;
        if profile.ship_item_id != job.ship || !profile.is_in_space() || profile.solar_system_id != job.system_id {
            return Ok(None);
        }
        self.dogma.space_profile(&profile, &job.active, &job.incoming, job.previous.as_deref()).map(Some)
    }

    /// The ship a pilot flies into space, from its evaluated attributes.
    fn ship_entry(
        &self,
        profile: &CharacterStateSnapshot,
        position: Vector,
        heading: Option<Vector>,
        timer: &mut PhaseTimer,
    ) -> Result<ShipEntry> {
        let crate::dogma_service::SpaceShipFacts { motion, modules, seat } = self.dogma.space_ship_facts(profile)?;
        timer.mark("dogma");
        // The client divides by mass * agility and sizes collisions by radius:
        // a zero there makes its ship's speed NaN.
        ensure!(
            [motion.mass, motion.agility, motion.radius, motion.max_velocity]
                .iter()
                .all(|v| v.is_finite() && *v > 0.0),
            "ship has no usable motion"
        );
        let facts = self.storage.corporation_session_facts(profile.character_id)?;
        let crucysian_storage::aggression::PilotLaw { security, aggression, kill_rights, standings } =
            self.storage.read_law(profile.character_id, self.clock.now()?)?;
        timer.mark("corporation facts");
        let name = self.storage.ship_display_name(profile.ship_item_id)?;
        timer.mark("ship name");
        let velocity = heading.map_or([0.0; 3], |d| {
            [d[0] * motion.max_velocity, d[1] * motion.max_velocity, d[2] * motion.max_velocity]
        });
        let mut ball = Ball::free(
            i64::try_from(profile.ship_item_id)?,
            motion.radius as f32,
            motion.mass,
            motion.max_velocity as f32,
            motion.agility as f32,
            position,
            velocity,
            FLAG_MASSIVE | FLAG_INTERACTIVE,
        );
        ball.corporation = i32::try_from(facts.corporation).unwrap_or(0);
        ball.alliance = facts.alliance.and_then(|a| i32::try_from(a).ok()).unwrap_or(0);
        Ok(ShipEntry {
            ball,
            account: profile.account_id,
            context_revision: profile.context_revision,
            aggression,
            kill_rights,
            standings,
            slim: ShipSlim {
                item_id: profile.ship_item_id,
                type_id: u32::try_from(profile.ship_type_id)?,
                character_id: profile.character_id,
                corporation_id: facts.corporation,
                alliance_id: facts.alliance,
                war_faction_id: facts.war_faction,
                security,
                name,
                modules,
            },
            seat,
            warp_factor: ((WARP_FACTOR_PER_SPEED * motion.base_warp_speed * motion.warp_speed_multiplier)
                .round() as i64)
                .max(1),
        })
    }

    /// `ship.Undock`: leave the pilot's station for its solar system, with a warning to
    /// confirm first for one who carries contraband.
    pub(crate) async fn undock(&self, session: &LoginSession, ship_id: u64, ignore_contraband: bool) -> Result<ServiceReply> {
        let profile = session
            .selected_character()?
            .context("no selected character")?;
        let Some(station) = profile.station_id else {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        };
        if ship_id != profile.ship_item_id {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let space = self.self_arc()?;
        let prepared = Arc::clone(&profile);
        let prepared_entry = self
            .work
            .submit(move || -> Result<std::result::Result<_, UserError>> {
                // An over-fitted hull may not leave.
                if let Some(refusal) = crate::fitting::undock_refusal(&space.dogma, &prepared)? {
                    return Ok(Err(refusal));
                }
                let (statics, _) = space.system_blocking(prepared.solar_system_id)?;
                if !ignore_contraband && let Some(warning) = space.contraband_warning(statics.rows.faction_id, ship_id)? {
                    return Ok(Err(warning));
                }
                let facts = statics
                    .stations
                    .get(&station)
                    .with_context(|| format!("station {station} is not in its system's map"))?;
                let mut timer = PhaseTimer::start(format!("undock preparation for {}", prepared.character_id));
                let entry = space.ship_entry(&prepared, facts.undock_point, Some(facts.undock_direction), &mut timer)?;
                timer.finish();
                let mut entry = entry;
                let goal_direction = facts.undock_direction;
                entry.ball.speed_fraction = 1.0;
                entry.ball.mode = crucysian_simulation::destiny::Mode::Goto;
                entry.ball.goal = [
                    facts.undock_point[0] + goal_direction[0] * crucysian_simulation::destiny::DIRECTION_DISTANCE,
                    facts.undock_point[1] + goal_direction[1] * crucysian_simulation::destiny::DIRECTION_DISTANCE,
                    facts.undock_point[2] + goal_direction[2] * crucysian_simulation::destiny::DIRECTION_DISTANCE,
                ];
                Ok(Ok((entry, prepared.solar_system_id, facts.undock_point)))
            })?
            .await??;
        let (entry, system_id, point) = match prepared_entry {
            Ok(entry) => entry,
            Err(refusal) => return Ok(ServiceReply::user_error(refusal)),
        };
        let space = self.self_arc()?;
        let step: SpaceStep = Box::new(move |profile, _| {
            let mut entry = entry;
            entry.context_revision = profile.context_revision;
            space.enter_blocking(system_id, entry, None)
        });
        self.transitions.undock(session, station, point, step).await
    }
    /// Put a ship into a system's park; `through_gate` names the gate it came by.
    fn enter_blocking(&self, system_id: u64, ship: ShipEntry, through_gate: Option<u64>) -> Result<()> {
        let (reply, done) = oneshot::channel();
        self.send_blocking(system_id, Command::Enter { ship, through_gate, reply })?;
        done.blocking_recv().map_err(|_| anyhow!("solar system stopped"))?
    }
    /// Take a ship out of a system's park, returning its last state; `through_gate`
    /// names the gate of a committed jump.
    fn leave_blocking(&self, system_id: u64, ship_id: u64, through_gate: Option<u64>) -> Result<Option<Checkpoint>> {
        let (reply, done) = oneshot::channel();
        self.send_blocking(system_id, Command::Leave { ship_id, through_gate, reply })?;
        done.blocking_recv().map_err(|_| anyhow!("solar system stopped"))
    }
    fn locate_blocking(&self, system_id: u64, ship_id: u64) -> Result<Option<Ball>> {
        let (reply, done) = oneshot::channel();
        self.send_blocking(system_id, Command::Locate { ship_id, reply })?;
        done.blocking_recv().map_err(|_| anyhow!("solar system stopped"))
    }
    /// Where `ball` is, if the pilot of `ship_id` can see it.
    pub(crate) fn seen_blocking(&self, system_id: u64, ship_id: u64, ball: i64) -> Result<Option<Vector>> {
        let (reply, done) = oneshot::channel();
        self.send_blocking(system_id, Command::Seen { ship_id, ball, reply })?;
        done.blocking_recv().map_err(|_| anyhow!("solar system stopped"))
    }
    /// The place a pilot's own or corporation's bookmark marks in the pilot's system:
    /// the body it names, or its spot.
    async fn bookmarked(&self, profile: &CharacterStateSnapshot, bookmark: i64) -> Result<Option<Place>> {
        let (storage, system_id) = (self.storage.clone(), profile.solar_system_id);
        let owners = [profile.character_id, profile.corporation_id];
        self.work.submit(move || {
            let Some(place) = storage.bookmark_place(bookmark, owners)? else { return Ok(None) };
            if u64::try_from(place.location_id) != Ok(system_id) { return Ok(None); }
            Ok(Some(if place.item_id == place.location_id {
                Place::Spot([place.x, place.y, place.z])
            } else {
                Place::Ball(place.item_id)
            }))
        })?.await?
    }

    /// `beyonce.CmdDock`: dock at a station of the pilot's system once in reach.
    async fn dock(
        &self,
        session: &LoginSession,
        binding: &BallparkBinding,
        station: u64,
        ship_id: u64,
    ) -> Result<ServiceReply> {
        let profile = binding.context.profile_arc();
        if ship_id != profile.ship_item_id || !profile.is_in_space() {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let space = self.self_arc()?;
        let system_id = binding.system_id;
        if profile.solar_system_id != system_id {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        // A single owner command reads range, warp, cloak and aggression
        // from the same frame. Capture revalidates before any database move.
        let requested_at = self.clock.now()?;
        match self.pilot_command(&profile, move |reply| Command::CheckDock { ship_id, station, requested_at, reply }).await? {
            Some(Ok(Some(wait))) => tokio::time::sleep(wait).await,
            Some(Ok(None)) => {}
            Some(Err(reason)) => return reason.reply(),
            None => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
        }
        let departing = Arc::clone(&space);
        let capture: SpaceCapture = Box::new(move || departing.pause_departure(system_id, ship_id, Some(station)));
        let step: SpaceStep = Box::new(move |_, _| space.leave_blocking(system_id, ship_id, None).map(drop));
        self.transitions.dock(session, station, capture, step).await
    }

    /// `beyonce.CmdStargateJump(fromGateID, toGateID, shipID)`: through a gate of the
    /// pilot's system to its partner. The ship takes no more orders; the move commits
    /// through the one transition path; then the departure bubble sees it go
    /// (JumpOut), it leaves this park and appears, stopped, near the partner gate in
    /// the other (JumpIn and the gate's flash). If the transition does not commit,
    /// nothing was shown and the ship takes orders again.
    async fn jump(
        &self,
        session: &LoginSession,
        binding: &BallparkBinding,
        (from_gate, to_gate): (u64, u64),
        ship_id: u64,
    ) -> Result<ServiceReply> {
        let profile = binding.context.profile_arc();
        if ship_id != profile.ship_item_id || !profile.is_in_space() {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let space = self.self_arc()?;
        let system_id = binding.system_id;
        let character = profile.character_id;
        let requested_at = self.clock.now()?;
        let old_park = PreparedBroadcast::new(
            "OnSpecialFX",
            Arc::new(wire::jump_out_arguments(i64::try_from(ship_id)?, i64::try_from(from_gate)?)),
            session.proxy_node_id(),
            Arc::clone(&self.strings),
            self.limits,
        )?.encode(session.client_id(), session.account().id, self.limits)?;
        let prepare = || {
            let space = Arc::clone(&space);
            self.work.submit(move || -> Result<Option<Result<JumpPlan, JumpRefusal>>> {
                let mut timer = PhaseTimer::start(format!("jump preparation for {character}"));
                let (source, _) = space.system_blocking(system_id)?;
                let Some(gate) = source.gates.get(&from_gate).copied().filter(|g| g.destination.gate == to_gate)
                else {
                    return Ok(None);
                };
                // Usually warm: warping to the gate prepared it (prefetch_gate_destination).
                let (destination, _) = space.system_blocking(gate.destination.system)?;
                let arrival = *destination
                    .gates
                    .get(&to_gate)
                    .with_context(|| format!("stargate {to_gate} is not in its system's map"))?;
                timer.mark("statics");
                let random = random_units()?;
                let carried = match space.begin_transfer(system_id, ship_id, Some(gate), requested_at)? {
                    Ok(carried) => carried,
                    Err(refusal) => return Ok(Some(Err(refusal))),
                };
                timer.mark("begin");
                let position = arrival.arrival_point(f64::from(carried.ball.radius), random);
                timer.finish();
                Ok(Some(Ok(JumpPlan::new(carried, position, &destination))))
            })
        };
        let mut planned = prepare()?.await??;
        if let Some(Err(JumpRefusal::Settling(wait))) = &planned {
            // Leave the owner and worker free while the stock client finishes its
            // last warp update. Recheck position, custody and aggression afterwards.
            tokio::time::sleep(*wait).await;
            planned = prepare()?.await??;
        }
        let plan = match planned {
            None => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            Some(Err(JumpRefusal::TooFar(_))) => {
                return refusal(UserErrorCode::Named(NOT_CLOSE_ENOUGH_TO_JUMP), UserErrorArgs::Count {
                    name: "maxdist",
                    value: INTERACTION_RANGE as i64,
                });
            }
            Some(Err(JumpRefusal::InWarp | JumpRefusal::Settling(_))) => return refusal(UserErrorCode::Named(SHIP_IN_WARP), UserErrorArgs::None),
            Some(Err(JumpRefusal::Jumping)) => return refusal(UserErrorCode::Named(SHIP_JUMPING), UserErrorArgs::None),
            Some(Err(JumpRefusal::Criminal(time))) => return criminal_refusal("CantJumpGlobalCriminalFlag", time),
            Some(Err(JumpRefusal::Cloaked)) => return refusal(UserErrorCode::Named("CantJumpWhileCloaked"), UserErrorArgs::None),
            Some(Err(JumpRefusal::Missing)) => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            Some(Ok(plan)) => plan,
        };
        let movement = SpaceMove::Jump { from_gate, to_gate, system: plan.scopes.solar_system_id, position: plan.position };
        let mut reply = self.commit_transfer(session, system_id, plan, movement, Some((from_gate, to_gate))).await?;
        if reply.session_change.is_some() {
            let boundary = self.clock.now()?.saturating_add(JUMP_OUT_PLAYBACK);
            let playback = self.clock.instant_at(boundary).context("invalid jump display time")?
                .saturating_duration_since(std::time::Instant::now());
            reply.pre_session_change = Some(PreSessionChange { frame: old_park, playback });
        }
        Ok(reply)
    }

    /// Move an administrator's ship into another system through the same
    /// ordered transfer used by a gate. The arrival is clear of its first gate,
    /// or its sun in a system without gates.
    pub(crate) async fn relocate(
        &self, session: &LoginSession, profile: &CharacterStateSnapshot, target: &str,
    ) -> Result<ServiceReply> {
        let message = |reason| refusal(UserErrorCode::SlashError, UserErrorArgs::Reason(reason));
        if !profile.is_in_space() {
            return message("Undock before using /solar. Use /dsolar SYSTEM while docked.");
        }
        let system = match self.transitions.resolve_system(target) {
            Ok(system) => system,
            Err(crucysian_storage::Error::Invalid(_) | crucysian_storage::Error::NotFound) => {
                return message("No matching solar system. Use /solar SYSTEM or /solar SYSTEMID.");
            }
            Err(error) => return Err(error.into()),
        };
        let source = profile.solar_system_id;
        if system == source {
            return message("Your ship is already in that system. Use /tele OBJECT to move within it.");
        }
        let space = self.self_arc()?;
        let ship = profile.ship_item_id;
        let (statics, anchor, random) = self.work.submit(move || -> Result<_> {
            let (statics, _) = space.system_blocking(system)?;
            let anchor = statics.solar_arrival_anchor().context("destination has no gate or sun")?;
            Ok((statics, anchor, random_units()?))
        })?.await??;
        let plan = match self.prepare_tr_departure(source, ship).await? {
            Ok(carried) => {
                let position = statics::arrival_point(anchor, f64::from(carried.ball.radius), random);
                JumpPlan::new(carried, position, &statics)
            }
            Err(JumpRefusal::InWarp | JumpRefusal::Settling(_)) => return message("Finish the current warp before using /solar."),
            Err(JumpRefusal::Criminal(time)) => return criminal_refusal("CantJumpGlobalCriminalFlag", time),
            Err(JumpRefusal::Cloaked) => return refusal(UserErrorCode::Named("CantJumpWhileCloaked"), UserErrorArgs::None),
            Err(JumpRefusal::Jumping | JumpRefusal::Missing | JumpRefusal::TooFar(_)) => {
                return message("Your ship must be present and ready to transfer.");
            }
        };
        let movement = SpaceMove::Solar { actor_roles: session.roles(), system, position: plan.position };
        self.commit_transfer(session, source, plan, movement, None).await
    }

    fn begin_transfer(&self, system: u64, ship_id: u64, gate: Option<statics::GateFacts>, requested_at: i64)
        -> Result<std::result::Result<ShipEntry, JumpRefusal>>
    {
        let (reply, done) = oneshot::channel();
        self.send_blocking(system, Command::BeginJump { ship_id, gate, requested_at, reply })?;
        done.blocking_recv().context("solar system stopped")
    }

    async fn commit_transfer(
        &self, session: &LoginSession, system_id: u64, plan: JumpPlan,
        movement: SpaceMove, gates: Option<(u64, u64)>,
    ) -> Result<ServiceReply> {
        let JumpPlan { carried, position, scopes } = plan;
        let ship_id = u64::try_from(carried.ball.id)?;
        let (from_gate, to_gate) = gates.map_or((None, None), |(from, to)| (Some(from), Some(to)));
        let destination = scopes.solar_system_id;
        let space = self.self_arc()?;
        let arrival: SpaceStep = Box::new(move |profile, seat| {
            let mut arrival = carried.arrived_at(position);
            arrival.context_revision = profile.context_revision;
            arrival.seat = seat.context("jump combat seat missing")?;
            space.enter_blocking(destination, arrival, to_gate)
        });
        self.commit_departure(session, (system_id, ship_id), movement, scopes, from_gate, Some(arrival)).await
    }

    /// Seal, checkpoint, then remove the departing ship. A refused transition
    /// releases its departure hold so the ship can take normal orders again.
    async fn commit_departure(
        &self,
        session: &LoginSession,
        (system_id, ship_id): (u64, u64),
        movement: SpaceMove,
        scopes: ChatContextScopes,
        from_gate: Option<u64>,
        arrival: Option<SpaceStep>,
    ) -> Result<ServiceReply> {
        let stepped = Arc::new(AtomicBool::new(false));
        let space = self.self_arc()?;
        let step_ran = Arc::clone(&stepped);
        let departing = Arc::clone(&space);
        let capture: SpaceCapture = Box::new(move || departing.pause_departure(system_id, ship_id, None));
        let step: SpaceStep = Box::new(move |profile, seat| {
            space.leave_blocking(system_id, ship_id, from_gate)?;
            step_ran.store(true, Ordering::Release);
            if let Some(arrival) = arrival { arrival(profile, seat)?; }
            Ok(())
        });
        let result = self.transitions.transfer(session, movement, scopes, Some(capture), Some(step)).await;
        if !stepped.load(Ordering::Acquire) {
            let space = self.self_arc()?;
            self.work
                .submit(move || -> Result<()> {
                    // A failure after the commit left the ship in the other system
                    // (its next space entry places it there): only take it out of
                    // this park. Refused or contended before the commit: it stays
                    // and flies on.
                    let moved = space.storage.space_position(ship_id)?.is_none_or(|p| p.solar_system_id != system_id);
                    if moved {
                        space.leave_blocking(system_id, ship_id, from_gate).map(drop)
                    } else {
                        space.send_blocking(system_id, Command::CancelJump { ship_id })
                    }
                })?
                .await??;
        }
        result
    }

    /// A pilot already in space (logged in there) whose ship the system does not
    /// hold yet: it appears, at rest, where it was saved.
    fn ensure_present_blocking(&self, profile: &CharacterStateSnapshot) -> Result<()> {
        let mut timer = PhaseTimer::start(format!(
            "space entry for {} in {}",
            profile.character_id, profile.solar_system_id
        ));
        self.system_blocking(profile.solar_system_id)?;
        timer.mark("system");
        if self.locate_blocking(profile.solar_system_id, profile.ship_item_id)?.is_some() {
            timer.mark("already present");
            timer.finish();
            return Ok(());
        }
        timer.mark("locate");
        let saved = self
            .storage
            .space_position(profile.ship_item_id)?
            .filter(|p| p.solar_system_id == profile.solar_system_id)
            .context("ship in space has no saved position")?;
        timer.mark("saved position");
        let entry = self.ship_entry(profile, saved.position, None, &mut timer)?;
        self.enter_blocking(profile.solar_system_id, entry, None)?;
        timer.mark("enter");
        // A returning pilot must still get a ballpark if the journal is busy.
        // The native bookmark can retry any failed site admission.
        if let Err(error) = self.restore_encounter(profile, saved.position) {
            eprintln!("mission reentry for {} deferred: {error:#}", profile.character_id);
        }
        timer.mark("restore mission");
        timer.finish();
        Ok(())
    }

    /// A pilot warping to a stargate will likely jump: prepare the far system now,
    /// off that pilot's path, so the jump finds its statics and owner warm. Shared
    /// and cached like every system; nothing per pilot.
    fn prefetch_gate_destination(&self, system_id: u64, target: i64) -> Result<()> {
        let Some(destination) = u64::try_from(target).ok()
            .and_then(|id| self.statics.gate_destination(system_id, id)) else {
            return Ok(());
        };
        if self.running_system(destination).is_ok_and(|tx| !tx.is_closed()) {
            return Ok(());
        }
        let space = self.self_arc()?;
        // Fire and forget: the job runs to completion whether or not it is awaited.
        // Admission can be busy. The warp already succeeded, and the
        // actual jump always prepares its destination if still cold.
        let _ = self.work.submit(move || {
            if let Err(error) = space.system_blocking(destination) {
                eprintln!("space: system {destination} not prepared ahead of a jump: {error:#}");
            }
        });
        Ok(())
    }

    pub(crate) async fn change_membership(
        &self, profile: &CharacterStateSnapshot, previous: u64,
        guest: crate::docked_services::StationGuest,
    ) -> Result<()> {
        let Some(tx) = self.systems.lock().map_err(|_| anyhow!("space systems unavailable"))?
            .get(&profile.solar_system_id).cloned() else { return Ok(()) };
        let (reply, result) = oneshot::channel();
        tx.send(Command::Membership {
            ship: profile.ship_item_id, account: profile.account_id, previous,
            revision: profile.context_revision, guest, reply,
        }).await.map_err(|_| anyhow!("space ship ended"))?;
        result.await?
    }

    /// The pilot's session ended in space: save where the ship is and take it out.
    pub(crate) fn pilot_left_blocking(
        &self, closing: &CharacterStateSnapshot, profile: &CharacterStateSnapshot,
    ) -> Result<()> {
        if !profile.is_in_space() {
            return Ok(());
        }
        if let Some(mut checkpoint) = self.leave_blocking(profile.solar_system_id, profile.ship_item_id, None)? {
            // The membership writer can win the race with a disconnect. Only
            // the exact closing session and its guarded successor may reconcile.
            if checkpoint.context == closing.context_revision
                && crate::character_control::membership_successor(closing, profile)
                && checkpoint.character == profile.character_id
                && checkpoint.system == profile.solar_system_id
                && checkpoint.ship == profile.ship_item_id
            {
                checkpoint.context = profile.context_revision;
            }
            self.storage.save_combat_checkpoints(vec![checkpoint])?;
        }
        Ok(())
    }

    fn running_system(&self, system: u64) -> Result<mpsc::Sender<Command>> {
        self.systems.lock().map_err(|_| anyhow!("space systems unavailable"))?.get(&system).cloned()
            .context("solar system ended")
    }

    /// Called on the same worker that will plan and commit fitting. The system
    /// releases its due cycles after the resulting profile is applied.
    pub(crate) fn pause_fitting(&self, profile: &CharacterStateSnapshot) -> Result<CombatHold> {
        let tx = self.running_system(profile.solar_system_id)?;
        let (reply, done) = oneshot::channel();
        tx.blocking_send(Command::PauseFitting { ship_id: profile.ship_item_id, reply })
            .map_err(|_| anyhow!("space ship ended"))?;
        let sample = done.blocking_recv()?.context("space fitting is busy")?;
        let hold = CombatHold::new(tx, &sample);
        self.persist_combat_samples(vec![sample], false)?;
        Ok(hold)
    }

    fn pause_departure(&self, system: u64, ship: u64, station: Option<u64>) -> Result<Departure> {
        let tx = self.running_system(system)?;
        let (reply, done) = oneshot::channel();
        tx.blocking_send(Command::PauseDeparture { ship_id: ship, station, reply })
            .map_err(|_| anyhow!("space ship ended"))?;
        let (sample, seat) = done.blocking_recv()??;
        Ok(Departure { _hold: CombatHold::new(tx, &sample), sample, seat: Some(seat) })
    }

    fn persist_combat_samples(&self, samples: Vec<Checkpoint>, refresh: bool) -> Result<()> {
        use crucysian_storage::item_moves::MoveReceipt;
        let origins = samples.iter().filter(|sample| {
            refresh && sample.state.as_ref().is_some_and(|state| !state.slots.is_empty())
        }).map(|s| ((s.character, s.ship), s.system)).collect::<Vec<_>>();
        let crystals = self.storage.save_combat_checkpoints(samples)?;
        if crystals.is_empty() { return Ok(()); }
        let mut by_pilot = std::collections::BTreeMap::new();
        for crystal in crystals {
            by_pilot.entry((crystal.from_owner, crystal.from_location)).or_insert_with(Vec::new).push(crystal);
        }
        for ((character, ship_id), retired) in by_pilot {
            self.tell_moves(character, &MoveReceipt { retired, ..MoveReceipt::default() });
            if let Some(&(_, system)) = origins.iter().find(|(key, _)| *key == (character, ship_id)) {
                let _ = self.send_existing(system, Command::Refit { ship_id });
            }
        }
        Ok(())
    }

    /// Tell a pilot what happened to their items.
    fn tell_moves(&self, character: u64, receipt: &crucysian_storage::item_moves::MoveReceipt) {
        let deps = self.dogma.boarding_dependencies();
        match crate::item_move_service::move_events(receipt, &deps.descriptor, &deps.catalogs.types, self.limits) {
            Ok(events) => events.iter().for_each(|event| self.hub.notify_online(&[character], event)),
            Err(error) => eprintln!("space: inventory change for {character}: {error:#}"),
        }
    }

    /// Tell a pilot and its system what CONCORD (no faction) or a faction now thinks of
    /// it. Blocking: on the worker.
    fn tell_standing(&self, owner: &mpsc::Sender<Command>, character: u64, faction: Option<u64>, rating: f64) {
        let arguments = Arc::new(wire::standing_set(faction.unwrap_or(npc::CONCORD), character, rating));
        self.hub.notify_online(&[character], &Arc::new(crate::outbound::SelectedEvent { name: "OnStandingSet", arguments }));
        let _ = owner.blocking_send(match faction {
            None => Command::SecurityChanged { character, rating },
            Some(faction) => Command::StandingChanged { character, faction, rating },
        });
    }

    /// A module that heat used up goes offline, unless its pilot has left the ship.
    fn take_burnt_out(&self, module: system::BurntOut) -> Result<()> {
        let profile = self.storage.character_state_snapshot(module.account, module.character)?;
        if profile.ship_item_id != module.ship || !profile.is_in_space() {
            return Ok(());
        }
        self.dogma.fitting()?.take_offline(&profile, module.module)
    }

    fn bind_reply(
        &self,
        session: &LoginSession,
        binding: BallparkBinding,
    ) -> Result<(Graph, PendingBoundBatch<SessionBinding>)> {
        let bound = session.bound_objects();
        let reference = session.next_bound_reference_id(filetime_now()?)?;
        let pending = bound.reserve_cached(
            binding.cache_key(),
            Arc::new(SessionBinding::Ballpark(binding)),
            reference,
        )?;
        let batch = PendingBoundBatch::new(vec![pending])?;
        let mut graph = Graph { root: 0, nodes: vec![Value::None] };
        let result = graph.root;
        let (object, id) = batch.references().next().context("ballpark reference missing")?;
        let obj = graph.nodes.len();
        graph.nodes.push(Value::Bytes(object.to_string().into_bytes()));
        let id_node = graph.nodes.len();
        graph.nodes.push(Value::Int(i64::try_from(id)?));
        let overlay = build_reference(&graph, obj, None, id_node, &self.strings, self.limits, 8)?;
        graph.nodes.extend(overlay.nodes);
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
        encode_legacy(&graph, self.limits)?;
        Ok((graph, batch))
    }

    /// Send a command to the system of a pilot in space and await its reply. None
    /// when the pilot is docked.
    async fn pilot_command<T: Send + 'static>(
        &self,
        profile: &CharacterStateSnapshot,
        command: impl FnOnce(oneshot::Sender<T>) -> Command + Send + 'static,
    ) -> Result<Option<T>> {
        if !profile.is_in_space() {
            return Ok(None);
        }
        let space = self.self_arc()?;
        let system_id = profile.solar_system_id;
        let done = self
            .work
            .submit(move || -> Result<oneshot::Receiver<T>> {
                let (reply, done) = oneshot::channel();
                space.send_blocking(system_id, command(reply))?;
                Ok(done)
            })?
            .await??;
        Ok(Some(done.await.map_err(|_| anyhow!("solar system stopped"))?))
    }
    /// `/heal`: the pilot's ship to full. None when docked; false when
    /// its system does not hold the ship.
    pub(crate) async fn heal(&self, profile: &CharacterStateSnapshot) -> Result<Option<bool>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Heal { ship_id, reply }).await
    }
    /// `/god`: toggle the pilot's ship's invulnerability; the new state.
    pub(crate) async fn god(&self, profile: &CharacterStateSnapshot) -> Result<Option<Option<bool>>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::God { ship_id, reply }).await
    }
    /// `/dummy`: place one target of each `(type, name)` around the
    /// pilot's ship. Each type's profile is read here, off the system task. Returns
    /// how many were placed; None when docked.
    pub(crate) async fn spawn_dummies(
        &self,
        profile: &CharacterStateSnapshot,
        types: Vec<(u32, String)>,
    ) -> Result<Option<Option<usize>>> {
        if !profile.is_in_space() {
            return Ok(None);
        }
        let space = self.self_arc()?;
        let dummies = self
            .work
            .submit(move || -> Result<Vec<DummySpec>> {
                types
                    .into_iter()
                    .map(|(type_id, name)| {
                        let (motion, hull) = space.dogma.type_combat_facts(type_id)?;
                        ensure!(
                            [motion.mass, motion.agility, motion.radius, motion.max_velocity]
                                .iter()
                                .all(|v| v.is_finite() && *v > 0.0),
                            "ship type {type_id} has no usable motion"
                        );
                        let profile = Arc::new(combat::CombatProfile::unpiloted(hull));
                        let wreck = space.debris_type(space.wrecks.for_hull(type_id)?)?;
                        Ok(DummySpec { type_id, name, motion, profile, wreck })
                    })
                    .collect()
            })?
            .await??;
        let near = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::SpawnDummies { near, dummies, reply }).await
    }

    /// AddTarget: start a lock from the pilot's ship. None when docked.
    pub(crate) async fn lock(
        &self,
        profile: &CharacterStateSnapshot,
        target: i64,
    ) -> Result<Option<Result<combat::targeting::LockStart, combat::targeting::TargetRefusal>>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Lock { ship_id, target, reply }).await
    }
    /// RemoveTarget (`Some`) or ClearTargets (`None`). None when docked.
    pub(crate) async fn unlock(&self, profile: &CharacterStateSnapshot, target: Option<i64>) -> Result<Option<()>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Unlock { ship_id, target, reply }).await
    }
    /// GetTargets, or GetTargeters when `targeters`; empty when docked.
    pub(crate) async fn targets(&self, profile: &CharacterStateSnapshot, targeters: bool) -> Result<Vec<i64>> {
        let ship_id = profile.ship_item_id;
        let list = self.pilot_command(profile, move |reply| Command::Targets { ship_id, targeters, reply }).await?;
        Ok(list.unwrap_or_default())
    }

    pub(crate) async fn aggression(&self, profile: &CharacterStateSnapshot)
        -> Result<Option<Vec<crucysian_storage::aggression::Aggression>>>
    {
        let Some(tx) = self.systems.lock().map_err(|_| anyhow!("space systems unavailable"))?
            .get(&profile.solar_system_id).cloned() else { return Ok(None) };
        let (reply, done) = oneshot::channel();
        tx.send(Command::ReadAggression { ship_id: profile.ship_item_id, character: profile.character_id, reply })
            .await.map_err(|_| anyhow!("solar system stopped"))?;
        Ok(done.await?)
    }

    /// godma's `Activate` of a module's effect. None when docked.
    pub(crate) async fn activate(
        &self,
        profile: &CharacterStateSnapshot,
        module: u64,
        effect: Vec<u8>,
        target: Option<i64>,
        repeat: i64,
    ) -> Result<Option<Result<(), combat::activation::ActivationRefusal>>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Activate { ship_id, module, effect, target, repeat, reply }).await
    }
    /// godma's `Deactivate` of a module's effect. None when docked.
    pub(crate) async fn deactivate(
        &self,
        profile: &CharacterStateSnapshot,
        module: u64,
        effect: Vec<u8>,
    ) -> Result<Option<Result<(), combat::activation::ActivationRefusal>>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Deactivate { ship_id, module, effect, reply }).await
    }
    /// One of the pilot's heat buttons; the modules it concerned. None when docked.
    pub(crate) async fn heat(
        &self,
        profile: &CharacterStateSnapshot,
        module: u64,
        action: system::HeatAction,
    ) -> Result<Option<Result<Vec<u64>, combat::activation::ActivationRefusal>>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::Heat { ship_id, module, action, reply }).await
    }
    /// Start to mend a module with the repair paste in the hold. None when docked.
    pub(crate) async fn repair_module(
        &self,
        profile: &CharacterStateSnapshot,
        module: u64,
    ) -> Result<Option<Result<Vec<u64>, combat::activation::ActivationRefusal>>> {
        let (storage, character, ship) = (self.storage.clone(), profile.character_id, profile.ship_item_id);
        let paste = self.work.submit(move || storage.units_in_cargo(character, ship, system::REPAIR_PASTE))?.await??;
        self.heat(profile, module, system::HeatAction::Repair { paste }).await
    }
    /// Blocking: a grouping change of a ship in space. True
    /// when the system took it (or the pilot is docked: no system, nothing runs);
    /// false when a module it touches runs or loads (`check`).
    pub(crate) fn set_banks_blocking(
        &self,
        profile: &CharacterStateSnapshot,
        banks: crate::fitting::banks::WeaponBanks,
        affected: Vec<u64>,
        check: bool,
    ) -> Result<bool> {
        if !profile.is_in_space() {
            return Ok(true);
        }
        let (reply, done) = oneshot::channel();
        let ship_id = profile.ship_item_id;
        self.send_blocking(profile.solar_system_id, Command::SetBanks { ship_id, banks, affected, check, reply })?;
        done.blocking_recv().map_err(|_| anyhow!("solar system stopped"))
    }

    fn self_arc(&self) -> Result<Arc<SpaceService>> {
        self.me.upgrade().context("space service stopped")
    }
}

pub(crate) struct Departure {
    _hold: CombatHold,
    pub(crate) sample: Checkpoint,
    pub(crate) seat: Option<combat::SeatEntry>,
}

/// Created and dropped on a blocking worker. The release goes to the same owner
/// and carries its exact token, even when caller preparation fails.
pub(crate) struct CombatHold {
    tx: mpsc::Sender<Command>,
    ship_id: u64,
    token: u64,
    changed: bool,
    capacitor: Option<f64>,
}

impl CombatHold {
    fn new(tx: mpsc::Sender<Command>, sample: &Checkpoint) -> Self {
        Self { tx, ship_id: sample.ship, token: sample.sequence, changed: false, capacitor: None }
    }

    pub(crate) fn refit(&mut self, capacitor: Option<f64>) {
        self.changed = true;
        self.capacitor = capacitor;
    }
}

impl Drop for CombatHold {
    fn drop(&mut self) {
        let _ = self.tx.blocking_send(Command::FinishFitting { ship_id: self.ship_id, token: self.token, changed: self.changed, capacitor: self.capacitor });
    }
}

/// The space service's profile jobs: each on the bounded worker pool,
/// its result back to the system that asked.
struct ProfileWorker {
    space: std::sync::Weak<SpaceService>,
    owner: mpsc::WeakSender<Command>,
}
impl ProfileSink for ProfileWorker {
    fn persist(
        &self,
        operation: [u8; 16],
        event: Arc<crucysian_storage::space_events::SpaceEvent>,
        done: oneshot::Sender<system::EventAck>,
    ) {
        use crucysian_storage::{combat::LossDebris, space_events::{EventResult, SpaceEvent}};
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return };
        let work = space.work.clone();
        let _ = work.submit(move || {
            let character = event.character();
            let saved = match space.storage.record_space_event(operation, Arc::clone(&event)) {
                Ok(saved) => saved,
                Err(error) => {
                    eprintln!("space: event for {character} awaiting retry: {error:#}");
                    return;
                }
            };
            let ack = match (event.as_ref(), saved) {
                (SpaceEvent::MissionKill(kill), EventResult::MissionKill) =>
                    system::EventAck::mission(kill),
                (SpaceEvent::Bounty(_), EventResult::Bounty)
                | (SpaceEvent::Wreck(_), EventResult::Wreck(None)) => system::EventAck::Recorded,
                (SpaceEvent::Standing(loss), EventResult::Standing(rating)) =>
                    system::EventAck::Standing { faction: loss.faction, rating },
                (SpaceEvent::Wreck(wreck), EventResult::Wreck(Some(container))) => {
                    match space.standing_debris(LossDebris { container, empty: container.emptied }, wreck.position) {
                        Ok(standing) => system::EventAck::Wreck(Box::new(standing)),
                        Err(error) => {
                            eprintln!("space: wreck {} awaiting publication: {error:#}", container.item_id);
                            return;
                        }
                    }
                }
                _ => unreachable!("space event receipt must match its input"),
            };
            if done.send(ack).is_ok() {
                // A full command queue only delays the wake. Evolve also polls receipts.
                let _ = owner.try_send(Command::EventCommitted { character });
            }
        });
    }
    fn search_ship(&self, search: crucysian_storage::customs::CustomsSearch) {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return };
        let work = space.work.clone();
        let _ = work.submit(move || {
            let ship = search.ship;
            if let Err(error) = space.customs_search(&owner, search) { eprintln!("space: customs search of ship {ship}: {error:#}"); }
        });
    }
    fn search_again(&self, search: crucysian_storage::customs::CustomsSearch, found: Vec<crucysian_storage::customs::Smuggled>) {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return };
        let work = space.work.clone();
        let _ = work.submit(move || {
            if let Err(error) = space.customs_recheck(&owner, &search, &found) { eprintln!("space: customs search of ship {}: {error:#}", search.ship); }
        });
    }
    fn mine(&self, job: system::MiningJob) -> bool {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return false };
        let work = space.work.clone();
        work.submit(move || {
            let outcome = match space.storage.mine_asteroid(job.request) {
                Ok(result) => {
                    let inventory = result.cargo.as_ref().and_then(|item| space.stowed(item, result.previous_quantity));
                    Some(system::MiningOutcome { result, inventory })
                }
                Err(crucysian_storage::Error::Conflict(_)) => None,
                Err(error) => {
                    eprintln!("space: mining cycle not committed: {error:#}");
                    None
                }
            };
            let _ = owner.blocking_send(Command::MiningFinished { job, outcome });
        }).is_ok()
    }

    fn salvage(&self, job: system::SalvageJob) -> bool {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return false };
        let work = space.work.clone();
        work.submit(move || {
            use crucysian_storage::{Error, space_salvage::SalvageOutcome};
            let done = match space.storage.salvage_wreck(job.request.clone()) {
                Ok(outcome) => {
                    let (gained, can) = match &outcome {
                        SalvageOutcome::Salvaged { gained, can, .. } => (gained.as_slice(), *can),
                        SalvageOutcome::TooMuchLoot { .. } => (&[][..], None),
                    };
                    let inventory = gained.iter().filter_map(|(item, previous)| space.stowed(item, *previous)).collect();
                    let can = can.and_then(|can| {
                        let debris = crucysian_storage::combat::LossDebris { container: can, empty: false };
                        match space.standing_debris(debris, job.request.position) {
                            Ok(debris) => Some(debris),
                            Err(error) => {
                                eprintln!("space: salvaged wreck's container {} not built: {error:#}", can.item_id);
                                None
                            }
                        }
                    });
                    Some(Box::new(system::Salvaged { outcome, inventory, can }))
                }
                Err(Error::Conflict(_) | Error::NotFound) => None,
                Err(error) => {
                    eprintln!("space: salvage of {} not committed: {error:#}", job.wreck);
                    None
                }
            };
            let _ = owner.blocking_send(Command::Salvaged { job: Box::new(job), done });
        }).is_ok()
    }
    fn burn_out(&self, module: system::BurntOut) {
        let Some(space) = self.space.upgrade() else { return };
        let work = space.work.clone();
        let _ = work.submit(move || {
            if let Err(error) = space.take_burnt_out(module) {
                eprintln!("space: burnt-out module {} not offline yet: {error:#}", module.module);
            }
        });
    }
    fn repair_module(&self, repair: crucysian_storage::module_repair::ModuleRepair) -> bool {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return false };
        let work = space.work.clone();
        work.submit(move || {
            let damage = match space.storage.repair_module(repair) {
                Ok(receipt) => {
                    space.tell_moves(repair.character, &receipt);
                    Some(repair.damage)
                }
                Err(crucysian_storage::Error::Conflict(_)) => None,
                Err(error) => {
                    eprintln!("space: repair of module {} not committed: {error:#}", repair.module);
                    None
                }
            };
            let _ = owner.blocking_send(Command::ModuleRepaired { ship_id: repair.ship, module: repair.module, damage });
        }).is_ok()
    }
    fn scan_cargo(&self, character: u64, ship: u64) {
        let Some(space) = self.space.upgrade() else { return };
        let work = space.work.clone();
        let _ = work.submit(move || match space.storage.ship_cargo(ship) {
            Ok(cargo) => space.hub.notify_online(&[character], &system::cargo_scan(i64::try_from(ship).unwrap_or(0), cargo)),
            Err(error) => eprintln!("space: hold of {ship} not scanned: {error:#}"),
        });
    }
    fn move_container(&self, container: u64, system: u64, position: Vector) {
        let Some(space) = self.space.upgrade() else { return };
        let storage = space.storage.clone();
        let _ = space.work.submit(move || {
            if let Err(error) = storage.move_space_container(container, system, position) {
                eprintln!("space: container {container} not kept where it was towed: {error:#}");
            }
        });
    }

    fn submit(&self, job: ProfileJob) -> bool {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return false };
        let worker = Arc::clone(&space);
        let queued = space.work.submit(move || {
            let (ship_id, version) = (job.ship, job.version);
            let command = match worker.profile_blocking(&job) {
                Ok(Some(update)) => Command::ProfileUpdated { ship_id, version, update },
                Ok(None) => return,
                Err(error) => {
                    eprintln!("space: profile of ship {ship_id} not built: {error:#}");
                    Command::ProfileFailed { ship_id, version }
                }
            };
            // Return only to the owner that submitted the job. The fitting
            // pause needs this result even when the mailbox fills.
            let _ = owner.blocking_send(command);
        });
        queued.is_ok()
    }
    fn checkpoint(&self, samples: Vec<Checkpoint>, done: oneshot::Sender<bool>) {
        let Some(space) = self.space.upgrade() else { return; };
        space.checkpoints.submit(&space, samples, done);
    }
    fn retire_container(&self, container: u64, at: i64, wreck_system: Option<u64>) -> bool {
        let Some((space, owner)) = self.space.upgrade().zip(self.owner.upgrade()) else { return false };
        let storage = space.storage.clone();
        let queued = space.work.submit(move || {
            let retired = match wreck_system {
                Some(system) => storage.clear_space_wreck(container, system, at),
                None => storage.retire_space_container(container, at),
            };
            let command = match retired {
                Ok(_) => Command::ContainerGone { container },
                Err(error) => {
                    eprintln!("space: container {container} will retire later: {error:#}");
                    Command::RetireFailed { container }
                }
            };
            let _ = owner.blocking_send(command);
        });
        queued.is_ok()
    }
    fn submit_loss(&self, job: loss::LossJob, report: Arc<crucysian_storage::kills::LossReport>, done: oneshot::Sender<()>) {
        let Some(space) = self.space.upgrade() else { return; };
        let worker = Arc::clone(&space);
        let _ = space.work.submit(move || {
            if let Err(error) = worker.dispatch_loss(job, &report, done) {
                eprintln!("space: loss of ship {} waiting for commit: {error:#}", job.ship);
            }
        });
    }
}
/// A jump that may go ahead: the ship as the destination needs it, where it
/// appears, and the chat scopes it moves into.
struct JumpPlan {
    carried: ShipEntry,
    position: Vector,
    scopes: ChatContextScopes,
}
impl JumpPlan {
    fn new(carried: ShipEntry, position: Vector, destination: &SystemStatics) -> Self {
        Self {
            carried,
            position,
            scopes: Self::destination_scopes(destination),
        }
    }
    fn destination_scopes(destination: &SystemStatics) -> ChatContextScopes {
        let rows = &destination.rows;
        ChatContextScopes {
            solar_system_id: rows.solar_system_id,
            constellation_id: rows.constellation_id,
            region_id: rows.region_id,
        }
    }
}
impl system::DepartureRefusal {
    pub(crate) fn reply(self) -> Result<ServiceReply> {
        match self {
            Self::Missing => Ok(ServiceReply::public_error(PublicError::BadRequest)),
            Self::Busy => Ok(ServiceReply::public_error(PublicError::Busy)),
            Self::InWarp => refusal(UserErrorCode::Named(SHIP_IN_WARP), UserErrorArgs::None),
            Self::Jumping => refusal(UserErrorCode::Named(SHIP_JUMPING), UserErrorArgs::None),
            Self::TooFar(distance) => refusal(UserErrorCode::Named(NOT_CLOSE_ENOUGH_TO_DOCK), UserErrorArgs::Counts {
                names: ["maxdist", "currdist"],
                values: [INTERACTION_RANGE as i64, distance.max(0.0).round() as i64],
            }),
            Self::Criminal(time) => criminal_refusal("CantDockGlobalCriminalFlag", time),
            Self::Cloaked => refusal(UserErrorCode::Named("CantDockWhileCloaked"), UserErrorArgs::None),
        }
    }
}

/// A refusal the client shows from its own message table.
fn refusal(code: UserErrorCode, args: UserErrorArgs) -> Result<ServiceReply> {
    Ok(ServiceReply::user_error(UserError::new(code, args)?))
}
fn criminal_refusal(code: &'static str, time: i64) -> Result<ServiceReply> {
    use crucysian_protocol::exceptions::{MessageParam, MessageParams};
    refusal(UserErrorCode::Named(code), UserErrorArgs::Params(MessageParams::new(&[("time", MessageParam::Int(time))])?))
}
/// Three independent uniform numbers in [0, 1) from the OS generator (53 bits each).
fn random_units() -> Result<[f64; 3]> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes)?;
    let mut units = [0.0; 3];
    for (unit, chunk) in units.iter_mut().zip(bytes.chunks_exact(8)) {
        let mut word = [0u8; 8];
        word.copy_from_slice(chunk);
        *unit = (u64::from_le_bytes(word) >> 11) as f64 / (1u64 << 53) as f64;
    }
    Ok(units)
}
fn pick_index(length: usize) -> usize {
    (getrandom::u64().expect("system randomness unavailable") % length as u64) as usize
}

/// Runs a reply's own commit, then tells the system the client's ballpark exists.
struct ObserveAfterReply {
    inner: Option<Box<dyn crate::service_registry::ReplyCommit>>,
    space: Arc<SpaceService>,
    system_id: u64,
    character_id: u64,
    ship_id: u64,
    first_state_at: Option<i32>,
}
impl crate::service_registry::ReplyCommit for ObserveAfterReply {
    fn commit(self: Box<Self>) {
        if let Some(inner) = self.inner {
            inner.commit();
        }
        let command = Command::Observe { character_id: self.character_id, ship_id: self.ship_id, first_state_at: self.first_state_at };
        if let Err(error) = self.space.send_blocking(self.system_id, command) {
            eprintln!("space: state for {} not requested: {error:#}", self.character_id);
        }
    }
}

fn tuple(g: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("expected tuple"),
    }
}
fn integer(g: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("missing integer")?)
}
fn number(g: &Graph, node: NodeId) -> Result<f64> {
    match g.nodes.get(node) {
        Some(Value::Float(v)) if v.is_finite() => Ok(*v),
        Some(other) => Ok(crate::bulk_service::integer(other)? as f64),
        None => bail!("missing number"),
    }
}
/// A numeric keyword argument, if given.
fn keyword_number(g: &Graph, node: Option<NodeId>, name: &[u8]) -> Result<Option<f64>> {
    let Some(Value::Dict(items)) = node.and_then(|n| g.nodes.get(n)) else {
        return Ok(None);
    };
    for (k, v) in items {
        if text_is(g, *k, name) {
            return match g.nodes.get(*v) {
                Some(Value::None) => Ok(None),
                _ => number(g, *v).map(Some),
            };
        }
    }
    Ok(None)
}
fn text_is(g: &Graph, node: NodeId, text: &[u8]) -> bool {
    match g.nodes.get(node) {
        Some(Value::Bytes(b)) => b == text,
        Some(Value::Unicode(s)) => s.as_bytes() == text,
        _ => false,
    }
}
/// The client lists only bookmarks it may use, so a missing one was just deleted.
fn no_bookmark() -> ServiceReply {
    ServiceReply::public_error(PublicError::BadRequest)
}
fn empty_keywords(g: &Graph, node: Option<NodeId>) -> bool {
    node.is_none_or(|n| matches!(g.nodes.get(n), Some(Value::Dict(v)) if v.is_empty()))
}
fn none_reply() -> ServiceReply {
    ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::None] }))
}

impl ServiceHandler for SpaceService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("beyonce requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            if method == b"GetFormations" {
                // The server's formation data (drone and fleet slot offsets) was
                // not recovered: the ballpark is given none.
                return Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::Tuple(Vec::new())],
                })));
            }
            ensure!(empty_keywords(g, request.kwargs()), "beyonce takes no keywords");
            let args = tuple(g, request.args())?;
            ensure!(args.len() == 2, "invalid beyonce moniker arity");
            let system_id = u64::try_from(integer(g, args[0])?)?;
            let binding = BallparkBinding::from_session(session, system_id)?;
            match method {
                b"MachoResolveObject" => Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                }))),
                b"MachoBindObject" => {
                    ensure!(
                        matches!(g.nodes.get(args[1]), Some(Value::None)),
                        "beyonce binds without a nested call"
                    );
                    let profile = binding.context.profile_arc();
                    let (graph, batch) = self.bind_reply(session, binding)?;
                    // A pilot who logged in in space: its ship appears where it was.
                    let space = self.self_arc()?;
                    let present = Arc::clone(&profile);
                    self.work
                        .submit(move || space.ensure_present_blocking(&present))?
                        .await??;
                    // The state goes out once the bind reply is written: michelle's
                    // Park is complete only when Bind() returns (00318:596-598).
                    let mut reply = ServiceReply::bound(Arc::new(graph), batch)?;
                    reply.commit = Some(Box::new(ObserveAfterReply {
                        inner: reply.commit.take(),
                        space: self.self_arc()?,
                        system_id: profile.solar_system_id,
                        character_id: profile.character_id,
                        ship_id: profile.ship_item_id,
                        first_state_at: None,
                    }));
                    Ok(reply)
                }
                _ => Ok(ServiceReply::public_error(PublicError::Unavailable)),
            }
        })
    }
}

impl BoundService for SpaceService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Ballpark(binding) = binding else {
                bail!("wrong ballpark binding")
            };
            if binding.validate(session, &self.storage).is_err() {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?.to_vec();
            let args = tuple(g, request.args())?;
            let profile = binding.context.profile_arc();
            let ship_id = profile.ship_item_id;
            let order = match (method.as_slice(), args.len()) {
                (b"CmdDock", 2 | 3) => {
                    let station = u64::try_from(integer(g, args[0])?)?;
                    let ship = u64::try_from(integer(g, args[1])?)?;
                    return self.dock(session, binding, station, ship).await;
                }
                // CmdStargateJump(fromGateID, toGateID, shipID) (00803:4671, 00041:201).
                (b"CmdStargateJump", 3) if empty_keywords(g, request.kwargs()) => {
                    let from = u64::try_from(integer(g, args[0])?)?;
                    let to = u64::try_from(integer(g, args[1])?)?;
                    let ship = u64::try_from(integer(g, args[2])?)?;
                    return self.jump(session, binding, (from, to), ship).await;
                }
                // CmdAbandonLoot([containerID, ...]) (00803:4755-4802); the reply is
                // not read.
                (b"CmdAbandonLoot", 1) if empty_keywords(g, request.kwargs()) => {
                    let Some(containers) = crate::inventory_service::id_list(g, args[0]) else {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    };
                    return self.abandon_loot(&profile, containers).await;
                }
                (b"UpdateStateRequest", 0) => {
                    let (system_id, character_id) = (binding.system_id, profile.character_id);
                    self.flight_command(system_id, Command::Resync { character_id }).await?;
                    return Ok(none_reply());
                }
                (b"CmdGotoDirection", 3) => Order::GotoDirection([
                    number(g, args[0])?,
                    number(g, args[1])?,
                    number(g, args[2])?,
                ]),
                (b"CmdSetSpeedFraction", 1) => Order::SpeedFraction(number(g, args[0])? as f32),
                (b"CmdStop", 0) => Order::Stop,
                (b"CmdFollowBall", 2) => Order::Follow {
                    target: integer(g, args[0])?,
                    range: number(g, args[1])? as f32,
                },
                (b"CmdOrbit", 2) => Order::Orbit {
                    target: integer(g, args[0])?,
                    range: number(g, args[1])? as f32,
                },
                (b"CmdAlignTo", 1) if empty_keywords(g, request.kwargs()) => Order::AlignTo {
                    to: Place::Ball(integer(g, args[0])?),
                },
                // CmdAlignTo(bookmarkID=) (00803:4243), CmdGotoBookmark(bookmarkID)
                // (00174:137) and CmdWarpToStuff('bookmark', bookmarkID, minRange=,
                // fleet=) (00803:4359).
                (b"CmdAlignTo", 0) => {
                    let bookmark = keyword_number(g, request.kwargs(), b"bookmarkID")?.context("bookmark missing")? as i64;
                    let Some(to) = self.bookmarked(&profile, bookmark).await? else { return Ok(no_bookmark()) };
                    Order::AlignTo { to }
                }
                (b"CmdGotoBookmark", 1) => {
                    let Some(to) = self.bookmarked(&profile, integer(g, args[0])?).await? else { return Ok(no_bookmark()) };
                    Order::GotoPlace { to }
                }
                (b"CmdWarpToStuff", 2) if text_is(g, args[0], b"bookmark") => {
                    let Some(to) = self.bookmarked(&profile, integer(g, args[1])?).await? else { return Ok(no_bookmark()) };
                    Order::WarpTo { to, range: keyword_number(g, request.kwargs(), b"minRange")?.unwrap_or(0.0) }
                }
                // CmdWarpToStuffAutopilot(destID) (00041:252).
                (b"CmdWarpToStuffAutopilot", 1) => Order::WarpTo {
                    to: Place::Ball(integer(g, args[0])?),
                    range: AUTOPILOT_WARP_IN_RANGE,
                },
                // CmdWarpToStuff('item', itemID, minRange=..., fleet=...) (00803).
                (b"CmdWarpToStuff", 2) if text_is(g, args[0], b"item") => Order::WarpTo {
                    to: Place::Ball(integer(g, args[1])?),
                    range: keyword_number(g, request.kwargs(), b"minRange")?.unwrap_or(0.0),
                },
                _ => {
                    eprintln!(
                        "space call not implemented: beyonce.{}",
                        String::from_utf8_lossy(&method)
                    );
                    return Ok(ServiceReply::public_error(PublicError::Unavailable));
                }
            };
            let system_id = binding.system_id;
            let (reply, done) = oneshot::channel();
            self.flight_command(system_id, Command::Move { ship_id, order, reply }).await?;
            let applied = done.await.map_err(|_| anyhow!("solar system stopped"))?;
            if let (Ok(()), Order::WarpTo { to: Place::Ball(target), .. }) = (&applied, order) {
                self.prefetch_gate_destination(system_id, target)?;
            }
            Ok(match applied {
                Ok(()) => none_reply(),
                Err(system::MoveRefusal::Criminal(time)) => criminal_refusal("CantWarpAwayGlobalCriminalFlag", time)?,
                Err(system::MoveRefusal::Scrambled(source)) => {
                    use crucysian_protocol::exceptions::{MessageParam, MessageParams};
                    let source = match source {
                        combat::targeting::TargetName::Pilot(character) => MessageParam::Owner(character),
                        combat::targeting::TargetName::Type(ty) => MessageParam::Type(ty),
                    };
                    refusal(UserErrorCode::Named("WarpScrambledBy"), UserErrorArgs::Params(MessageParams::new(&[("scrambler", source)])?))?
                }
                Err(system::MoveRefusal::Cloaked) => refusal(UserErrorCode::Named("CantWarpWhileCloaked"), UserErrorArgs::None)?,
                Err(system::MoveRefusal::Disrupted { range, source, pilot }) => {
                    use crucysian_protocol::exceptions::{MessageParam, MessageParams};
                    let range = ("range", MessageParam::float(range));
                    let (key, params) = match pilot {
                        // Its `[character]` and `[item]` tokens take bare IDs.
                        Some(pilot) => (
                            "WarpScrambledByWarpDisruptionFieldGenerator",
                            MessageParams::new(&[range, ("pilot", MessageParam::Int(i64::try_from(pilot)?)), ("ship", MessageParam::Int(i64::from(source)))])?,
                        ),
                        None => ("WarpDisrupted", MessageParams::new(&[range, ("object", MessageParam::Type(source))])?),
                    };
                    refusal(UserErrorCode::Named(key), UserErrorArgs::Params(params))?
                }
                Err(system::MoveRefusal::Physics(error)) => {
                    eprintln!("space: {} refused: {error}", String::from_utf8_lossy(&method));
                    ServiceReply::public_error(PublicError::BadRequest)
                }
            })
        })
    }
}
