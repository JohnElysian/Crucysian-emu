//! One solar system's owner: a task that alone holds the system's ballpark. It
//! applies each command as it arrives, stamped with the current tick (the client
//! applies an update for a tick it has already passed by rewinding to that tick,
//! 00318:867-891), sends the resulting actions to the pilots who can see them, and
//! evolves the park once per second of the simulation clock. A late timer runs
//! every missed evolution in order; no frame is skipped or stretched.
//!
//! Pilots see what shares their ship's bubble (2014 Destiny's per-bubble add and
//! delete lists, `Thunkers.cpp:2044-2340`; the bubbles themselves are
//! `crucysian_simulation::bubbles`): global bodies come with the system state, and
//! every other ball reaches a pilot as it enters the pilot's bubble (AddBalls) and
//! leaves as it goes (RemoveBalls). A pilot whose own ship changes bubble gets the
//! difference between the two. Movement and effects go to the ship's bubble only.
mod missiles;
mod modules;
mod remote;
mod losses;
pub(crate) mod containers;
mod checkpoints;
mod heat;
mod kills;
mod law;
mod police;
mod entities;
mod encounters;
mod mining;
mod belts;
mod areas;
mod cloaks;
mod recovery;
mod writes;
mod scans;
pub(crate) use heat::{BurntOut, HeatAction, REPAIR_PASTE};
pub(crate) use containers::{ContainerState, Debris, JettisonSite, Reach};
pub(crate) use losses::{LossScene, LossVisual, debris};
pub(crate) use modules::{ProfileJob, ProfileSink};
pub(crate) use mining::{MiningJob, MiningOutcome};
pub(crate) use recovery::{SalvageJob, Salvaged};
pub(crate) use writes::EventAck;
pub(in crate::space) use scans::cargo_scan;

use super::SystemSenders;
use super::npc::{NpcCatalog, Settings as NpcSettings};
use super::combat::activation::{ActivationRefusal, TICKS_PER_MS};
use super::combat::targeting::{
    Lock, LockResult, LockStart, TargetEvent, TargetName, TargetRefusal, check_limits, on_target_event,
};
use super::combat::{Combat, CombatProfile, Owner, ProfileUpdate, Seat, SeatEntry, Timer};
use crate::fitting::banks::WeaponBanks;
use crucysian_storage::dogma::DogmaAttributeDelta;
use crucysian_storage::combat_checkpoint::Checkpoint;
use super::statics::{GateFacts, OWNER_SYSTEM, SystemStatics};
use super::wire::{self, Action, BallView, DummySlim, ShipSlim, SlimRef};
use crate::dogma_service::{ShipMotion, attribute_changes_event};
use crate::outbound::{OutboundHub, SelectedEvent};
use anyhow::{Result, anyhow};
use crucysian_domain::simulation_clock::SimulationClock;
use crucysian_protocol::Limits;
use crucysian_simulation::combat::lock_time_ms;
use crucysian_simulation::destiny::{Ball, Ballpark, DestinyError, FLAG_INTERACTIVE, FLAG_MASSIVE, Vector};
use crucysian_simulation::recharge::SimTime100ns;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

/// The notification michelle handles destiny state with (its __notifyevents__).
pub(super) const DESTINY_EVENT: &str = "DoDestinyUpdate";
/// Where a system's updates go: to online pilots, through the outbound hub.
pub(crate) trait UpdateSink: Send + Sync {
    fn notify(&self, characters: &[u64], event: &Arc<SelectedEvent>);

    fn notify_tracked(
        &self,
        characters: &[u64],
        event: &Arc<SelectedEvent>,
        admitted: &mut dyn FnMut(u64),
    ) {
        self.notify(characters, event);
        characters.iter().copied().for_each(admitted);
    }
}
impl UpdateSink for OutboundHub {
    fn notify(&self, characters: &[u64], event: &Arc<SelectedEvent>) {
        self.notify_online(characters, event);
    }
    fn notify_tracked(
        &self,
        characters: &[u64],
        event: &Arc<SelectedEvent>,
        admitted: &mut dyn FnMut(u64),
    ) {
        self.notify_online_tracked(characters, event, admitted);
    }
}
/// Ticks the client and server may differ by and still agree on an update: the
/// client waits for events up to this far ahead (00318:671-672).
const SYNC_TICKS: f64 = 3.0;
/// The client's own reach for docking and jumping: it sends CmdDock and
/// CmdStargateJump only within this many metres of the target's surface
/// (GetCloseAndTryCommand interactionRange, 00803:4644-4671, 5850-5861;
/// `const.maxStargateJumpingDistance`, 01750:2893).
pub(crate) const INTERACTION_RANGE: f64 = 2500.0;
/// `WarpLoop` sleeps for one simulation second before its final visual update.
const WARP_VISUAL_POLL: i64 = law::SECOND;
/// The client can finish on a different Destiny tick, then poll for the gate
/// command every 500 ms (00041). Only a request close to arrival needs the wait.
const WARP_ARRIVAL_WINDOW: i64 = 3 * law::SECOND;

/// How far a ship's surface is from a body's surface.
pub(crate) fn surface_distance(ship: &Ball, centre: Vector, radius: f64) -> f64 {
    let d = [
        ship.position[0] - centre[0],
        ship.position[1] - centre[1],
        ship.position[2] - centre[2],
    ];
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() - radius - f64::from(ship.radius)
}
/// Whether a ship is close enough to dock at or jump through a body. The client
/// measured from its own park, which may be up to `SYNC_TICKS` of flight ahead.
pub(crate) fn within_interaction_range(ship: &Ball, centre: Vector, radius: f64) -> bool {
    surface_distance(ship, centre, radius) <= INTERACTION_RANGE + SYNC_TICKS * f64::from(ship.max_velocity)
}

/// A GM dummy target is placed this far from the GM's ship, in metres, in a uniform
/// direction.
const DUMMY_DISTANCE: std::ops::Range<f64> = 5_000.0..15_000.0;
/// The lock time the client counts down when it has no scan resolution to use
/// (`GetScanSpeed`'s default, 00028:1291-1293).
const DEFAULT_LOCK_MS: f64 = 2_000.0;

/// A ship entering the system.
pub(crate) struct ShipEntry {
    pub ball: Ball,
    pub slim: ShipSlim,
    /// The pilot's account (a profile job reads the pilot's state by it).
    pub account: u64,
    pub context_revision: u64,
    pub aggression: Vec<crucysian_storage::aggression::Aggression>,
    /// The pilots its pilot may kill.
    pub kill_rights: Vec<crucysian_storage::killrights::KillRight>,
    pub standings: crucysian_storage::standings::EmpireStandings,
    /// Its combat seat: profile, capacitor, shield and damage.
    pub seat: SeatEntry,
    /// The integer warp factor WarpTo takes: cruise speed is factor * 0.1 AU/s.
    pub warp_factor: i64,
}
impl ShipEntry {
    /// The same ship, stopped at `position` in another park (a jump's arrival).
    pub(crate) fn arrived_at(self, position: Vector) -> Self {
        let b = &self.ball;
        let max_speed = self.seat.profile.motion.map_or(b.max_velocity, |motion| motion.max_velocity as f32);
        let mut ball = Ball::free(b.id, b.radius, b.mass, max_speed, b.agility, position, [0.0; 3], b.flags);
        ball.corporation = b.corporation;
        ball.alliance = b.alliance;
        Self { ball, ..self }
    }
}
/// Where an order takes a ship: a ball, or a bookmarked spot.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Place {
    Ball(i64),
    Spot(Vector),
}
/// A pilot's movement order (the beyonce Cmd* calls).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Order {
    GotoDirection(Vector),
    Follow { target: i64, range: f32 },
    Orbit { target: i64, range: f32 },
    AlignTo { to: Place },
    GotoPlace { to: Place },
    /// Warp to a place in the system, landing `range` from its surface.
    WarpTo { to: Place, range: f64 },
    Stop,
    SpeedFraction(f32),
}
/// Why a jump cannot start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum JumpRefusal {
    /// The ship is not in this system's park.
    Missing,
    InWarp,
    Settling(Duration),
    /// Already jumping out.
    Jumping,
    /// The ship's surface is this many metres from the gate's.
    TooFar(f64),
    Criminal(i64),
    Cloaked,
}
/// A solar owner refused the handoff before a transition could commit.
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq)]
#[error("departure refused: {self:?}")]
pub(crate) enum DepartureRefusal {
    Missing,
    Busy,
    InWarp,
    Jumping,
    TooFar(f64),
    Criminal(i64),
    Cloaked,
}

#[derive(Debug)]
pub(crate) enum MoveRefusal {
    Physics(DestinyError),
    Criminal(i64),
    Scrambled(TargetName),
    Cloaked,
    /// Within `range` metres of a warp disruption field's source, of this type; its
    /// pilot's, if a ship makes it.
    Disrupted { range: f64, source: u32, pilot: Option<u64> },
}
impl From<DestinyError> for MoveRefusal {
    fn from(error: DestinyError) -> Self { Self::Physics(error) }
}
pub(super) enum Command {
    Membership {
        ship: u64,
        account: u64,
        previous: u64,
        revision: u64,
        guest: crate::docked_services::StationGuest,
        reply: oneshot::Sender<Result<()>>,
    },
    Mission {
        ship: u64,
        mission: Box<crucysian_storage::missions::Mission>,
        plan: Arc<crate::missions::catalog::Encounter>,
        arrival: super::keeper::Arrival,
        reply: oneshot::Sender<Result<(), &'static str>>,
    },
    Acceleration { ship:u64, gate:i64, reply:oneshot::Sender<Result<(),&'static str>> },
    CloseMission { ticket:i64 },
    MiningFinished { job: MiningJob, outcome: Option<MiningOutcome> },
    /// A salvage storage has committed (None: it could not).
    Salvaged { job: Box<SalvageJob>, done: Option<Box<Salvaged>> },
    /// A ship appears; `through_gate` names the gate it arrived by.
    Enter { ship: ShipEntry, through_gate: Option<u64>, reply: oneshot::Sender<Result<()>> },
    /// The pilot's client has a ballpark for this system: send it the state.
    Observe { character_id: u64, ship_id: u64, first_state_at: Option<i32> },
    /// The client asked for the state again (UpdateStateRequest).
    Resync { character_id: u64 },
    Move { ship_id: u64, order: Order, reply: oneshot::Sender<Result<(), MoveRefusal>> },
    /// Remove a ship; the reply carries its last state. `through_gate` names the
    /// gate it jumped out by: the other pilots in its bubble see it go (JumpOut).
    Leave { ship_id: u64, through_gate: Option<u64>, reply: oneshot::Sender<Option<Checkpoint>> },
    Locate { ship_id: u64, reply: oneshot::Sender<Option<Ball>> },
    /// Where a ball the ship's pilot can see is.
    Seen { ship_id: u64, ball: i64, reply: oneshot::Sender<Option<Vector>> },
    /// A ship may go through `gate`: it takes no more orders, and the reply carries
    /// it as the destination system needs it. Nothing is shown yet: the jump may
    /// still be refused before it commits (then CancelJump).
    BeginJump { ship_id: u64, gate: Option<GateFacts>, requested_at: i64, reply: oneshot::Sender<Result<ShipEntry, JumpRefusal>> },
    /// The jump did not happen: the ship takes orders again.
    CancelJump { ship_id: u64 },
    /// `/heal`: the ship's seat to full; the reply says whether it was here.
    Heal { ship_id: u64, reply: oneshot::Sender<bool> },
    /// `/god`: toggle the ship's invulnerability; the reply is the new state, None
    /// when the ship is not here.
    God { ship_id: u64, reply: oneshot::Sender<Option<bool>> },
    /// `/dummy`: place these targets around a ship; the reply is how many were
    /// placed (None when the ship is not here).
    SpawnDummies { near: u64, dummies: Vec<DummySpec>, reply: oneshot::Sender<Option<usize>> },
    /// AddTarget: start a lock; a refusal is immediate, a lock answers
    /// through the held reply in `LockStart::Held`.
    Lock { ship_id: u64, target: i64, reply: oneshot::Sender<Result<LockStart, TargetRefusal>> },
    /// RemoveTarget (`Some`) or ClearTargets (`None`): the pilot is told `lost` or
    /// `clear` (00964:851-855, 878-880).
    Unlock { ship_id: u64, target: Option<i64>, reply: oneshot::Sender<()> },
    /// GetTargets (`targeters` false) or GetTargeters (true), in ID order.
    Targets { ship_id: u64, targeters: bool, reply: oneshot::Sender<Vec<i64>> },
    /// godma's `Activate(itemID, effectName, target, repeat)`.
    Activate {
        ship_id: u64,
        module: u64,
        effect: Vec<u8>,
        target: Option<i64>,
        repeat: i64,
        reply: oneshot::Sender<Result<(), ActivationRefusal>>,
    },
    /// godma's `Deactivate(itemID, effectName)`.
    Deactivate { ship_id: u64, module: u64, effect: Vec<u8>, reply: oneshot::Sender<Result<(), ActivationRefusal>> },
    /// One of the pilot's heat buttons; the modules it concerned.
    Heat { ship_id: u64, module: u64, action: HeatAction, reply: oneshot::Sender<Result<Vec<u64>, ActivationRefusal>> },
    /// A module was mended, leaving this damage; or could not be.
    ModuleRepaired { ship_id: u64, module: u64, damage: Option<f64> },
    /// A worker's profile for `version` of the ship's seat.
    ProfileUpdated { ship_id: u64, version: u64, update: ProfileUpdate },
    /// The ship's fitting changed in storage (an online state or a charge): its
    /// profile is read again.
    Refit { ship_id: u64 },
    /// A grouping change in space: refused (false) while a
    /// module it touches runs or loads, unless it reverts a failed commit (`check`
    /// false).
    SetBanks { ship_id: u64, banks: WeaponBanks, affected: Vec<u64>, check: bool, reply: oneshot::Sender<bool> },
    LossCommitted { scene: Box<LossScene>, reply: oneshot::Sender<Result<Option<LossVisual>>> },
    LossSuperseded { job: super::loss::LossJob },
    KillRightChanged { change: crucysian_storage::killrights::KillRightChange },
    CaptureCombat { ship_id: u64, reply: oneshot::Sender<Option<Checkpoint>> },
    PauseFitting { ship_id: u64, reply: oneshot::Sender<Option<Checkpoint>> },
    PauseDeparture { ship_id: u64, station: Option<u64>, reply: oneshot::Sender<Result<(Checkpoint, SeatEntry), DepartureRefusal>> },
    FinishFitting { ship_id: u64, token: u64, changed: bool, capacitor: Option<f64> },
    ProfileFailed { ship_id: u64, version: u64 },
    CheckpointProgress,
    /// A pilot's security status changed (committed).
    SecurityChanged { character: u64, rating: f64 },
    /// A faction's standing toward a pilot changed (committed).
    StandingChanged { character: u64, faction: u64, rating: f64 },
    /// A pilot will not hand customs the contraband they found.
    Smuggling { search: Box<crucysian_storage::customs::CustomsSearch>, found: Vec<crucysian_storage::customs::Smuggled> },
    /// A ship that would not has thrown it overboard.
    Discarded { ship_id: u64 },
    CheckDock { ship_id: u64, station: u64, requested_at: i64, reply: oneshot::Sender<Result<Option<std::time::Duration>, DepartureRefusal>> },
    ReadAggression { ship_id: u64, character: u64, reply: oneshot::Sender<Option<Vec<crucysian_storage::aggression::Aggression>>> },
    Npc { ship_id: u64, action: entities::Operation, reply: oneshot::Sender<std::result::Result<String, &'static str>> },
    /// Whether the ship reaches these containers (0 = none).
    Reach { ship_id: u64, containers: [u64; 2], reply: oneshot::Sender<[Reach; 2]> },
    /// The worker published an acknowledgement on this pilot's receipt channel.
    EventCommitted { character: u64 },
    /// What a committed move did to containers here.
    Custody { ship_id: u64, character: u64, changes: Vec<crucysian_storage::item_moves::SpaceCustody> },
    /// Where the ship would jettison a new can, unless the system is full.
    JettisonSite { ship_id: u64, reply: oneshot::Sender<JettisonSite> },
    /// A committed jettison's new can, shown at the ship with the jettison effect.
    Jettisoned { ship_id: u64, debris: Box<(Ball, Debris)> },
    /// Containers here their owner has just abandoned (committed).
    Abandoned { containers: Vec<u64> },
    /// Storage has retired this expired container.
    ContainerGone { container: u64 },
    /// Its retirement job failed; it is tried again later.
    RetireFailed { container: u64 },
    /// Whether a take from `container` would be no theft for this pilot.
    LootRight { character: u64, corporation: u64, container: u64, reply: oneshot::Sender<bool> },
}
pub(super) use entities::Operation as NpcOperation;
/// A dummy target as prepared off the task: its type, name, motion and profile.
pub(crate) struct DummySpec {
    pub type_id: u32,
    pub name: String,
    pub motion: ShipMotion,
    pub profile: Arc<CombatProfile>,
    pub wreck: super::loss::DebrisType,
}

struct Ship {
    slim: ShipSlim,
    warp_factor: i64,
    /// Between BeginJump and its Leave or CancelJump.
    jumping: bool,
    warp_issued: bool,
    warp_finished_at: Option<i64>,
    arrival_gate: Option<u64>,
    context_revision: u64,
    checkpoint_position: Vector,
    fitting: Option<checkpoints::FittingPause>,
    speed_scale: f64,
}
struct Observer {
    ship_id: u64,
    /// Has received this system's state and so receives its updates.
    synced: bool,
    first_state_at: Option<i32>,
    interrupted: Cell<bool>,
    loss_handoff: Option<RefCell<LossUpdates>>,
}
/// Updates after the terminal frame wait until the socket publishes the new ship ID.
enum LossUpdates {
    Pending(Vec<Arc<SelectedEvent>>),
    Reset,
}
const MAX_LOSS_HANDOFF_UPDATES: usize = 16;
pub(crate) struct SystemConfig {
    pub statics: Arc<SystemStatics>,
    pub(super) rocks: BTreeMap<i64, super::mining::Rock>,
    pub(super) ore_generation: i64,
    pub debris: Vec<(Ball, Debris)>,
    /// Containers the system holds at most (`space_containers`).
    pub container_capacity: usize,
    pub hub: Arc<dyn UpdateSink>,
    pub limits: Limits,
    pub first_tick: i32,
    pub ship_capacity: usize,
    pub(super) npcs: Arc<NpcCatalog>,
    pub(super) npc_settings: NpcSettings,
    pub idle: Duration,
    /// The simulation clock every seat's charges and timers are on.
    pub clock: Arc<SimulationClock>,
    pub performance: Arc<super::performance::Meter>,
    /// Seeds the system's combat dice.
    pub seed: u64,
    /// Where profile jobs go.
    pub profiles: Arc<dyn ProfileSink>,
    pub wars: Arc<crate::wars::WarBook>,
}
struct SystemTask {
    statics: Arc<SystemStatics>,
    park: Ballpark,
    ships: BTreeMap<u64, Ship>,
    observers: BTreeMap<u64, Observer>,
    /// Ship -> the pilot observing from it.
    pilot_of: HashMap<u64, u64>,
    /// Synced pilots by the bubble their ship is in.
    watching: HashMap<u64, BTreeSet<u64>>,
    hub: Arc<dyn UpdateSink>,
    limits: Limits,
    combat: Combat,
    /// Dummy targets' slims by ball (their seats are in `combat`).
    dummies: HashMap<i64, (DummySlim, super::loss::DebrisType)>,
    /// Wrecks, jetcans and corpses by ball.
    debris: HashMap<i64, Debris>,
    mining: mining::Mining,
    belt_rats: belts::BeltRats,
    encounters: encounters::Encounters,
    /// How many of them are `space_containers` rows, against the system's budget.
    containers: containers::Budget,
    /// Containers being destroyed at their expiry, by ball.
    retirements: HashMap<i64, containers::Retirement>,
    transient_wrecks: BTreeSet<(i64, i64)>,
    pending_losses: HashMap<u64, losses::PendingLoss>,
    pending_events: writes::PendingEvents,
    checkpoints: checkpoints::Checkpoints,
    clock: Arc<SimulationClock>,
    performance: Arc<super::performance::Meter>,
    /// Simulation time of the current wake-up.
    now: SimTime100ns,
    profiles: Arc<dyn ProfileSink>,
    /// Pilots' own value changes of this wake-up, sent together.
    attributes_out: BTreeMap<u64, Vec<DogmaAttributeDelta>>,
    /// Seats whose damage state changed in this wake-up.
    damaged: BTreeSet<i64>,
    /// Missiles in flight by ball.
    missiles: HashMap<i64, missiles::Flight>,
    /// Balls leaving the park in this wake-up that explode as they go.
    exploding: HashSet<i64>,
    cloaks: cloaks::Cloaks,
    /// Warp disruption fields' radii by the ball at their centre.
    fields: BTreeMap<i64, f64>,
    /// Containers in tow, and wrecks whose salvage is on its way to storage.
    towed: HashMap<i64, recovery::Tow>,
    salvaged: HashSet<i64>,
    entities: entities::Entities,
    law: law::Law,
    police: police::Police,
    kill_log: kills::KillLog,
    npc_catalog: Arc<NpcCatalog>,
    npc_settings: NpcSettings,
    wars: Arc<crate::wars::WarBook>,
}
fn id(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Start a system's owner. It ends after `idle` without ships or commands.
pub(super) fn spawn(
    config: SystemConfig,
    mut rx: mpsc::Receiver<Command>,
    systems: Weak<SystemSenders>,
) -> Result<()> {
    let idle = config.idle;
    let system_id = config.statics.system_id();
    let mut task = SystemTask::new(config)?;
    #[cfg(feature = "day-test")]
    let executor = super::exercise::executor();
    #[cfg(not(feature = "day-test"))]
    let executor = tokio::runtime::Handle::current();
    executor.spawn(async move {
        // The first Evolve is one period out. Awaiting an interval's immediate
        // first tick instead held the task's first command behind the timer
        // driver, up to a Windows timer quantum (~15.6 ms; measured 9.78 ms).
        let period = Duration::from_secs(1);
        #[cfg(not(feature = "day-test"))]
        let mut clock = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        #[cfg(not(feature = "day-test"))]
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        #[cfg(feature = "day-test")]
        let mut clock = super::exercise::Frames::new(period);
        let mut empty_since = tokio::time::Instant::now();
        // Nothing is ever due this far out; it stands in while no timer is set.
        let never = || tokio::time::Instant::now() + Duration::from_secs(86_400);
        loop {
            let wake = task.next_wake();
            tokio::select! {
                biased;
                scheduled = clock.tick() => {
                    let started = tokio::time::Instant::now();
                    let pilots = task.ships.len();
                    task.tick();
                    let done = tokio::time::Instant::now();
                    let elapsed = |a: tokio::time::Instant, b: tokio::time::Instant| {
                        crucysian_domain::clock::game_elapsed(a.into_std(), b.into_std()).unwrap_or_default()
                    };
                    task.performance.tick(system_id, pilots, elapsed(scheduled, started), elapsed(started, done));
                    if task.can_unload() && elapsed(empty_since, done) >= idle
                        && retire_idle_owner(&systems, system_id, &rx)
                    {
                        break;
                    }
                    if !task.ships.is_empty() {
                        empty_since = tokio::time::Instant::now();
                    }
                }
                command = rx.recv() => match command {
                    Some(command) => {
                        #[cfg(feature = "day-test")]
                        let start = std::time::Instant::now();
                        #[cfg(feature = "day-test")]
                        let mut phase = super::exercise::Phases::start();
                        task.handle(command);
                        #[cfg(feature = "day-test")]
                        phase.mark(6);
                        #[cfg(feature = "day-test")]
                        super::exercise::COMMANDS.sample(start.elapsed());
                        empty_since = tokio::time::Instant::now();
                    }
                    None => break,
                },
                // After Evolve at the same instant (`biased`).
                () = tokio::time::sleep_until(wake.unwrap_or_else(never)), if wake.is_some() => {
                    #[cfg(feature = "day-test")]
                    let mut phase = super::exercise::Phases::start();
                    task.advance_clock();
                    task.run_due();
                    task.flush();
                    #[cfg(feature = "day-test")]
                    phase.mark(7);
                }
                () = std::future::ready(()), if task.pending_npc_spawn() => {
                    task.advance_clock();
                    task.place_pending_npcs();
                    task.flush();
                    tokio::task::yield_now().await;
                }
            }
        }
    });
    Ok(())
}

fn retire_idle_owner(
    systems: &Weak<SystemSenders>,
    system_id: u64,
    commands: &mpsc::Receiver<Command>,
) -> bool {
    let Some(systems) = systems.upgrade() else {
        return commands.is_closed() && commands.is_empty();
    };
    let Ok(mut systems) = systems.try_lock() else {
        return false;
    };
    // With only the registered sender left, no caller can enqueue while the
    // registry is locked. Check the queue after the last caller released it.
    if systems.get(&system_id).is_some_and(|tx| tx.strong_count() == 1)
        && commands.is_empty()
    {
        systems.remove(&system_id);
        return true;
    }
    false
}

impl SystemTask {
    fn new(config: SystemConfig) -> Result<Self> {
        let statics = config.statics;
        // Containers up to their budget (a spawn loads no more and a jettison stops
        // there), and per ship its hull, its capsule and the wreck and corpse a loss
        // leaves whatever the budget.
        let mut park = Ballpark::new(
            config.first_tick,
            statics.balls.len().saturating_add(statics.scenery.len()).saturating_add(statics.gates.len().saturating_mul(crucysian_domain::ids::MAX_GATE_PATROLS)).saturating_add(config.container_capacity)
                .saturating_add(config.ship_capacity.saturating_mul(4)).saturating_add(config.npc_settings.system_max.saturating_mul(4))
                .saturating_add(config.rocks.len()),
        );
        for ball in statics.balls.iter().chain(statics.scenery.iter().map(|s| &s.ball)) {
            park.add(ball.clone())
                .map_err(|error| anyhow!("system {} fixed ball: {error}", statics.system_id()))?;
        }
        for rock in config.rocks.values().filter(|rock| rock.remaining > 0) {
            park.add(rock.ball.clone())?;
        }
        let mut debris = HashMap::new();
        let mut budget = containers::Budget::new(config.container_capacity);
        // What expired while nobody was here goes straight to retirement, unseen.
        let now = config.clock.now().unwrap_or_else(|_| config.clock.anchor());
        let mut expired = Vec::new();
        for (ball, standing) in config.debris {
            if let Some(row) = standing.container.filter(|state| state.expires <= now) {
                expired.push((ball.id, row.expires));
                continue;
            }
            let id = ball.id;
            park.add(ball)?;
            budget.added(&standing);
            debris.insert(id, standing);
        }
        // Nobody watches the initial placements yet.
        park.take_bubble_transitions();
        let belt_rats = belts::BeltRats::new(&statics);
        let checkpoints = checkpoints::Checkpoints::new(config.clock.anchor(), statics.system_id());
        let mut task = Self {
            statics,
            park,
            ships: BTreeMap::new(),
            observers: BTreeMap::new(),
            pilot_of: HashMap::new(),
            watching: HashMap::new(),
            hub: config.hub,
            limits: config.limits,
            combat: Combat::new(config.seed),
            dummies: HashMap::new(),
            debris,
            mining: mining::Mining::new(config.rocks, config.ore_generation),
            belt_rats,
            encounters: encounters::Encounters::default(),
            containers: budget,
            retirements: HashMap::new(),
            transient_wrecks: BTreeSet::new(),
            pending_losses: HashMap::new(),
            pending_events: writes::PendingEvents::new()?,
            checkpoints,
            now: SimTime100ns(config.clock.anchor()),
            clock: Arc::clone(&config.clock),
            performance: config.performance,
            profiles: config.profiles,
            attributes_out: BTreeMap::new(),
            damaged: BTreeSet::new(),
            missiles: HashMap::new(),
            exploding: HashSet::new(),
            cloaks: cloaks::Cloaks::default(),
            fields: BTreeMap::new(),
            towed: HashMap::new(),
            salvaged: HashSet::new(),
            entities: entities::Entities::default(),
            law: law::Law::default(),
            police: police::Police::default(),
            kill_log: kills::KillLog::default(),
            npc_catalog: config.npcs,
            npc_settings: config.npc_settings,
            wars: config.wars,
        };
        let standing: Vec<i64> = task.debris.keys().copied().collect();
        for ball in standing {
            task.schedule_expiry(ball);
        }
        for (ball, at) in expired {
            task.retire_unshown(ball, at);
        }
        task.install_gate_security()?;
        Ok(task)
    }
    /// Take the simulation time for this wake-up. The clock fails only beyond its
    /// supported range; the last time read then stands, so time never runs back.
    fn advance_clock(&mut self) {
        match self.clock.now() {
            Ok(now) => self.now = self.now.max(SimTime100ns(now)),
            Err(error) => eprintln!("space: simulation clock unavailable: {error}"),
        }
    }
    /// One evolution of the park and everything it means to the pilots: missiles
    /// that ended, bubble changes, locks now out of reach, then the timers due by now.
    fn tick(&mut self) {
        #[cfg(feature = "day-test")]
        let mut phase = super::exercise::Phases::start();
        #[cfg(feature = "day-test")]
        let mut elapsed = super::exercise::Phases::start();
        self.advance_clock();
        self.park.evolve();
        #[cfg(feature = "day-test")]
        phase.mark(0);
        for (&ship_id, ship) in &mut self.ships {
            if ship.warp_issued && self.park.ball(id(ship_id))
                .is_some_and(|ball| !matches!(ball.mode, crucysian_simulation::destiny::Mode::Warp { .. }))
            {
                ship.warp_issued = false;
                ship.warp_finished_at = Some(self.now.0);
            }
        }
        self.missiles_evolved();
        self.refresh_ore();
        self.belt_rats_tick();
        self.encounter_tick();
        self.expire_dummy_wrecks();
        #[cfg(feature = "day-test")]
        phase.mark(1);
        self.route_bubbles(Vec::new());
        self.fields_evolved();
        self.cloaks_evolved();
        self.drop_unreachable_locks();
        #[cfg(feature = "day-test")]
        phase.mark(2);
        self.run_due();
        #[cfg(feature = "day-test")]
        phase.mark(3);
        self.retry_profiles();
        self.retry_losses();
        self.retry_mining();
        self.retry_events();
        self.checkpoint_due();
        #[cfg(feature = "day-test")]
        phase.mark(4);
        self.send_pending_states();
        self.flush();
        #[cfg(feature = "day-test")]
        {
            phase.mark(5);
            if self.ships.is_empty() {
                elapsed.mark(8);
            }
        }
    }
    /// When the earliest timer is due, as the clock's instant.
    fn next_wake(&self) -> Option<tokio::time::Instant> {
        let at = self.combat.next_due()?;
        self.clock.instant_at(at.0).map(tokio::time::Instant::from_std)
    }
    /// Every timer due by now, in `(at, seq)` order; a late wake-up runs each
    /// missed one in turn.
    fn run_due(&mut self) {
        while let Some(timer) = self.combat.pop_due(self.now) {
            match timer {
                Timer::Lock { ship, target, seq } => self.complete_lock(ship, target, seq),
                Timer::Cycle { ship, master, seq } => self.end_cycle(ship, master, seq),
                Timer::Repair { ship, module, seq } => self.repair_due(ship, module, seq),
                Timer::BurntOut { ship, module } => self.burnt_out(ship, module),
                Timer::Entity { ball, seq } => self.entity_due(ball, seq),
                Timer::Aggression { character, at } => self.expire_aggression(character, at),
                Timer::Concord { character, seq } => self.concord_due(character, seq),
                Timer::Hunt { character, seq } => self.hunt_due(character, seq),
                Timer::Customs { ship, seq } => self.search_due(ship, seq),
                Timer::Wave { character, seq } => self.wave_due(character, seq),
                Timer::ContainerExpiry { ball, seq } => self.container_due(ball, seq),
            }
        }
    }
    fn handle(&mut self, command: Command) {
        self.advance_clock();
        // What fell due before this command arrived happens first.
        self.run_due();
        match command {
            Command::Mission { ship, mission, plan, arrival, reply } => {
                let _ = reply.send(self.visit_encounter(ship, *mission, plan, arrival));
            }
            Command::Acceleration{ship,gate,reply}=>{
                let _=reply.send(self.use_acceleration_gate(ship,gate));
            }
            Command::CloseMission{ticket}=>{
                self.close_encounter(ticket);
                self.route_bubbles(Vec::new());
            }
            Command::MiningFinished { job, outcome } => self.mining_finished(job, outcome),
            Command::Salvaged { job, done } => self.salvage_finished(&job, done.map(|done| *done)),
            Command::Enter { ship, through_gate, reply } => {
                let _ = reply.send(self.enter(ship, through_gate));
            }
            // A new observer's state goes out with the next tick, as Destiny's
            // updates do, not the instant its bind commits: the client then has
            // its in-flight view up before the ship UI first reads the ego ball,
            // and opens that UI once (a second open over a ship at exactly
            // 0 m/s leaves the speed blank, shipui.py 1971-2008).
            Command::Observe { character_id, ship_id, first_state_at } => {
                self.observe(character_id, ship_id, first_state_at);
            }
            Command::Resync { character_id } => self.send_state(character_id),
            Command::Move { ship_id, order, reply } => {
                let _ = reply.send(self.apply(ship_id, order));
            }
            Command::Leave { ship_id, through_gate, reply } => {
                let _ = reply.send(self.leave(ship_id, through_gate));
            }
            Command::Locate { ship_id, reply } => {
                let _ = reply.send(self.park.ball(id(ship_id)).cloned());
            }
            Command::Seen { ship_id, ball, reply } => {
                let seen = self.sees(id(ship_id), ball).then(|| self.park.ball(ball)).flatten();
                let _ = reply.send(seen.map(|ball| ball.position));
            }
            Command::BeginJump { ship_id, gate, requested_at, reply } => {
                let _ = reply.send(self.begin_jump(ship_id, gate.as_ref(), requested_at));
            }
            Command::CancelJump { ship_id } => {
                if let Some(ship) = self.ships.get_mut(&ship_id) {
                    ship.jumping = false;
                }
            }
            Command::Heal { ship_id, reply } => {
                let _ = reply.send(self.heal(ship_id));
            }
            Command::God { ship_id, reply } => {
                let state = self.combat.seats.get_mut(&id(ship_id)).map(|seat| {
                    seat.god = !seat.god;
                    seat.god
                });
                let _ = reply.send(state);
            }
            Command::SpawnDummies { near, dummies, reply } => {
                let _ = reply.send(self.spawn_dummies(near, dummies));
            }
            Command::Lock { ship_id, target, reply } => {
                let _ = reply.send(self.lock(ship_id, target));
            }
            Command::Unlock { ship_id, target, reply } => {
                let ship = id(ship_id);
                match target {
                    Some(target) => {
                        self.lose(ship, target, false);
                        self.tell(ship, TargetEvent::Lost, Some(target));
                    }
                    None => {
                        self.clear_locks(ship);
                        self.tell(ship, TargetEvent::Clear, None);
                    }
                }
                let _ = reply.send(());
            }
            Command::Targets { ship_id, targeters, reply } => {
                let list = self.combat.seats.get(&id(ship_id)).map_or_else(Vec::new, |seat| {
                    if !targeters {
                        return seat.locked();
                    }
                    // Lockers whose lock has completed (`lockers` holds pending ones too).
                    let locked = |l: &&i64| self.combat.seats.get(l).is_some_and(|s| matches!(s.locks.get(&id(ship_id)), Some(Lock::Locked)));
                    seat.lockers.iter().filter(locked).copied().collect()
                });
                let _ = reply.send(list);
            }
            Command::Activate { ship_id, module, effect, target, repeat, reply } => {
                let _ = reply.send(self.activate(ship_id, module, &effect, target, repeat));
            }
            Command::Deactivate { ship_id, module, effect, reply } => {
                let _ = reply.send(self.deactivate(ship_id, module, &effect));
            }
            Command::Heat { ship_id, module, action, reply } => {
                let _ = reply.send(self.heat(ship_id, module, action));
            }
            Command::ModuleRepaired { ship_id, module, damage } => self.module_repaired(ship_id, module, damage),
            Command::ProfileUpdated { ship_id, version, update } => self.take_profile(ship_id, version, update),
            Command::Refit { ship_id } => self.request_profile(id(ship_id)),
            Command::SetBanks { ship_id, banks, affected, check, reply } => {
                let _ = reply.send(self.set_banks(ship_id, banks, &affected, check));
            }
            Command::LossCommitted { scene, reply } => {
                let _ = reply.send(self.loss_committed(*scene));
            }
            Command::LossSuperseded { job } => self.loss_superseded(job),
            Command::KillRightChanged { change } => self.kill_right_changed(change),
            Command::Membership { ship, account, previous, revision, guest, reply } => {
                let _ = reply.send(self.change_membership(ship, account, previous, revision, guest));
            }
            Command::CaptureCombat { ship_id, reply } => { let _ = reply.send(self.capture_combat(ship_id, true)); }
            Command::PauseFitting { ship_id, reply } => {
                if let Err(Some(sample)) = reply.send(self.pause_fitting(ship_id)) {
                    self.finish_fitting(ship_id, sample.sequence, false, None);
                }
            }
            Command::PauseDeparture { ship_id, station, reply } => {
                if let Err(Ok((sample, _))) = reply.send(self.pause_departure(ship_id, station)) {
                    self.finish_fitting(ship_id, sample.sequence, false, None);
                }
            }
            Command::FinishFitting { ship_id, token, changed, capacitor } => self.finish_fitting(ship_id, token, changed, capacitor),
            Command::ProfileFailed { ship_id, version } => {
                if let Some(seat) = self.combat.seats.get_mut(&id(ship_id)) && seat.version == version && !seat.dying {
                    seat.profile_wanted = true;
                }
            }
            Command::CheckpointProgress => {}
            Command::SecurityChanged { character, rating } => self.security_changed(character, rating),
            Command::StandingChanged { character, faction, rating } => self.standing_changed(character, faction, rating),
            Command::Smuggling { search, found } => self.refuse_customs(*search, found),
            Command::Discarded { ship_id } => self.goods_gone(ship_id),
            Command::CheckDock { ship_id, station, requested_at, reply } => {
                let checked = self.check_dock(ship_id, station)
                    .map(|()| self.finish_alignment_for_departure(ship_id, requested_at));
                let _ = reply.send(checked);
            }
            Command::ReadAggression { ship_id, character, reply } => {
                let entries = self.ships.get(&ship_id).filter(|ship| ship.slim.character_id == character)
                    .map(|_| self.aggression_for(character));
                let _ = reply.send(entries);
            }
            Command::Npc { ship_id, action, reply } => self.submit_npc(ship_id, action, reply),
            Command::Reach { ship_id, containers, reply } => { let _ = reply.send(self.reach(ship_id, containers)); }
            Command::EventCommitted { character } => self.event_progress(character),
            Command::Custody { ship_id, character, changes } => self.custody(ship_id, character, &changes),
            Command::JettisonSite { ship_id, reply } => { let _ = reply.send(self.jettison_site(ship_id)); }
            Command::Jettisoned { ship_id, debris } => self.jettisoned(ship_id, *debris),
            Command::Abandoned { containers } => self.abandoned(&containers),
            Command::ContainerGone { container } => self.container_gone(container),
            Command::RetireFailed { container } => self.retire_failed(container),
            Command::LootRight { character, corporation, container, reply } => {
                let _ = reply.send(self.loot_right(character, corporation, container));
            }
        }
        self.flush();
    }
    /// What this wake-up changed, told once: each pilot's own values
    /// in one `OnModuleAttributeChanges`, each changed seat's damage state to its
    /// bubble in one update.
    fn flush(&mut self) {
        self.route_bubbles(Vec::new());
        self.flush_entity_wakes();
        self.flush_aggression();
        let at = self.now.0;
        for (character, deltas) in std::mem::take(&mut self.attributes_out) {
            match attribute_changes_event(character, at, &deltas, self.limits) {
                Ok(Some(event)) => self.hub.notify(&[character], &event),
                Ok(None) => {}
                Err(error) => eprintln!("space: attribute changes for {character} not built: {error:#}"),
            }
        }
        let mut by_bubble: BTreeMap<u64, Vec<Action>> = BTreeMap::new();
        for ball in std::mem::take(&mut self.damaged) {
            let (Some(bubble), Some(seat)) = (self.park.bubble_of(ball), self.combat.seats.get(&ball)) else { continue };
            let change = Action::DamageStateChange { id: ball, damage: seat.damage_state(self.now) };
            if self.hidden(ball) {
                self.broadcast(&self.pilots_seeing(ball), &[change]);
            } else {
                by_bubble.entry(bubble).or_default().push(change);
            }
        }
        for (bubble, actions) in by_bubble {
            let pilots: Vec<u64> = self.watching.get(&bubble).into_iter().flatten().copied().collect();
            self.broadcast(&pilots, &actions);
        }
        self.checkpoint_due();
    }
    /// `/heal`: full capacitor, shield, armor and hull; the pilot's godma
    /// hears the attribute changes and its bubble the new damage state.
    fn heal(&mut self, ship_id: u64) -> bool {
        let now = self.now;
        let Some(seat) = self.combat.seats.get_mut(&id(ship_id)) else { return false };
        if seat.dying { return false; }
        let deltas = match seat.heal(ship_id, now) {
            Ok(deltas) => deltas,
            Err(error) => {
                eprintln!("space: ship {ship_id} not healed: {error:#}");
                return false;
            }
        };
        let damage = seat.damage_state(now);
        if let Owner::Pilot { character, .. } = seat.owner {
            self.checkpoints.mark(ship_id, false);
            match attribute_changes_event(character, now.0, &deltas, self.limits) {
                Ok(Some(event)) => self.hub.notify(&[character], &event),
                Ok(None) => {}
                Err(error) => eprintln!("space: heal changes for {character} not built: {error:#}"),
            }
        }
        let pilots = self.pilots_seeing(id(ship_id));
        self.broadcast(&pilots, &[Action::DamageStateChange { id: id(ship_id), damage }]);
        true
    }
    /// `/dummy`: each target stopped 5-15 km from the ship in a uniform
    /// direction, owned by EVE System, with a type-only seat. Placing stops at the
    /// park's capacity or the transient ID range's end.
    fn spawn_dummies(&mut self, near: u64, dummies: Vec<DummySpec>) -> Option<usize> {
        let centre = self.park.ball(id(near))?.position;
        let mut placed = 0;
        for dummy in dummies {
            let Some(ball_id) = crucysian_domain::ids::next_transient_id() else { break };
            let rng = &mut self.combat.rng;
            // A uniform direction: z uniform on [-1, 1] and an angle about it.
            let z = rng.next_f64() * 2.0 - 1.0;
            let angle = rng.next_f64() * std::f64::consts::TAU;
            let r = (1.0 - z * z).sqrt();
            let distance = DUMMY_DISTANCE.start + rng.next_f64() * (DUMMY_DISTANCE.end - DUMMY_DISTANCE.start);
            let direction = [r * angle.cos(), r * angle.sin(), z];
            let position = [0, 1, 2].map(|i| centre[i] + direction[i] * distance);
            let m = dummy.motion;
            let ball = Ball::free(
                ball_id,
                m.radius as f32,
                m.mass,
                m.max_velocity as f32,
                m.agility as f32,
                position,
                [0.0; 3],
                FLAG_MASSIVE | FLAG_INTERACTIVE,
            );
            let seat = match Seat::new(Owner::Dummy, SeatEntry::whole(dummy.profile), self.now) {
                Ok(seat) => seat,
                Err(error) => {
                    eprintln!("space: dummy {} has no seat: {error:#}", dummy.type_id);
                    break;
                }
            };
            if self.park.add(ball).is_err() {
                break;
            }
            self.combat.seats.insert(ball_id, seat);
            let slim = DummySlim { item_id: ball_id as u64, type_id: dummy.type_id, owner_id: OWNER_SYSTEM, name: dummy.name };
            self.dummies.insert(ball_id, (slim, dummy.wreck));
            placed += 1;
        }
        self.route_bubbles(Vec::new());
        Some(placed)
    }
    /// A ship or scenery body as pilots are sent it.
    fn view(&self, ball_id: i64) -> Option<BallView<'_>> {
        let ball = self.park.ball(ball_id)?;
        let seat = self.combat.seats.get(&ball_id);
        if let Some(ship) = u64::try_from(ball_id).ok().and_then(|s| self.ships.get(&s)) {
            let damage = seat?.damage_state(self.now);
            return Some(BallView { ball, slim: SlimRef::Ship(&ship.slim), damage: Some(damage) });
        }
        if let Some((dummy, _)) = self.dummies.get(&ball_id) {
            let damage = seat?.damage_state(self.now);
            return Some(BallView { ball, slim: SlimRef::Dummy(dummy), damage: Some(damage) });
        }
        if let Some(prop) = self.encounters.scenery.get(&ball_id) {
            return Some(BallView { ball, slim: SlimRef::Encounter(prop), damage: seat.map(|s| s.damage_state(self.now)) });
        }
        if let Some(entity) = self.entities.by_ball.get(&ball_id) {
            return Some(BallView { ball, slim: SlimRef::Fixed(&entity.slim), damage: Some(seat?.damage_state(self.now)) });
        }
        if let Some(missile) = self.missile_slim(ball_id) {
            return Some(BallView { ball, slim: SlimRef::Missile(missile), damage: None });
        }
        if let Some(debris) = self.debris.get(&ball_id) {
            return Some(BallView { ball, slim: SlimRef::Debris(&debris.slim), damage: debris.damage() });
        }
        if let Some(rock) = self.mining.rock(ball_id) {
            return Some(BallView { ball, slim: SlimRef::Fixed(&rock.slim), damage: None });
        }
        let body = self.statics.scenery(ball_id)?;
        Some(BallView { ball, slim: SlimRef::Fixed(&body.slim), damage: Some(body.damage) })
    }
    fn enter(&mut self, entry: ShipEntry, through_gate: Option<u64>) -> Result<()> {
        let ship_id = entry.slim.item_id;
        self.insert_ship(entry)?;
        let mut extra = Vec::new();
        if let (Some(gate), Some(bubble)) = (through_gate, self.park.bubble_of(id(ship_id))) {
            self.ships.get_mut(&ship_id).expect("arriving ship").arrival_gate = Some(gate);
            extra.extend(OneShot::gate_arrival(ship_id, gate).map(|effect| (bubble, effect)));
            self.customs_arrival(ship_id, gate);
        }
        self.route_bubbles(extra);
        Ok(())
    }
    /// A remote corporation application can be accepted mid-flight. Keep the
    /// existing seat and advance the revision used by jump and dock checkpoints.
    fn change_membership(
        &mut self, ship: u64, account: u64, previous: u64, revision: u64,
        guest: crate::docked_services::StationGuest,
    ) -> Result<()> {
        let Some(info) = self.ships.get_mut(&ship) else {
            // A selected pilot may not yet have entered the ballpark.
            return Ok(());
        };
        let ball = id(ship);
        anyhow::ensure!(
            matches!(self.combat.seats.get(&ball).map(|s| &s.owner),
                Some(Owner::Pilot { account: a, character: c }) if *a == account && *c == guest.character_id)
                && info.slim.character_id == guest.character_id
                && info.context_revision == previous && revision >= previous,
            "space membership lease changed"
        );
        let changed = (info.slim.corporation_id, info.slim.alliance_id, info.slim.war_faction_id)
            != (guest.corporation_id, guest.alliance_id, guest.war_faction_id);
        if changed {
            self.park.set_affiliation(ball, i32::try_from(guest.corporation_id)?,
                i32::try_from(guest.alliance_id.unwrap_or(0))?)
                .map_err(|error| anyhow!("ship {ship} membership: {error}"))?;
            info.slim.corporation_id = guest.corporation_id;
            info.slim.alliance_id = guest.alliance_id;
            info.slim.war_faction_id = guest.war_faction_id;
        }
        info.context_revision = revision;
        if changed {
            let actions = [Action::ShipSlimChange { slim: info.slim.clone() }];
            self.broadcast(&self.pilots_seeing(ball), &actions);
        }
        Ok(())
    }
    fn insert_ship(&mut self, entry: ShipEntry) -> Result<()> {
        let ship_id = entry.slim.item_id;
        let owner = Owner::Pilot { account: entry.account, character: entry.slim.character_id };
        let seat = Seat::new(owner, entry.seat, self.now).map_err(|error| anyhow!("ship {ship_id} seat: {error:#}"))?;
        let position = entry.ball.position;
        self.park.add(entry.ball).map_err(|error| anyhow!("ship {ship_id} entry: {error}"))?;
        // A profile carried with running modules' modifiers (a jump) is read again
        // without them.
        let stale = !seat.profile.active.is_empty() || !seat.profile.incoming.is_empty();
        self.combat.seats.insert(id(ship_id), seat);
        if stale {
            self.request_profile(id(ship_id));
        }
        let character = entry.slim.character_id;
        self.ships.insert(ship_id, Ship {
            slim: entry.slim,
            warp_factor: entry.warp_factor,
            jumping: false,
            warp_issued: false,
            warp_finished_at: None,
            arrival_gate: None,
            context_revision: entry.context_revision,
            checkpoint_position: position,
            fitting: None,
            speed_scale: 1.0,
        });
        self.restore_aggression(character, entry.aggression);
        self.restore_kill_rights(character, entry.kill_rights);
        self.restore_standings(character, entry.standings);
        self.law_arrival(ship_id);
        // Everyone in its bubble sees it arrive, through the gate's flash when it
        // came by one; its own pilot gets the whole state once its client has a
        // ballpark (Observe). Which side sent JumpIn and GateActivity on TQ is not
        // in the client: both go with the arrival.
        Ok(())
    }
    fn leave(&mut self, ship_id: u64, through_gate: Option<u64>) -> Option<Checkpoint> {
        // The transferring pilot's JumpOut is written on the previous session
        // before its location changes. This bubble update is for the witnesses.
        if let Some(character) = self.pilot_of.get(&ship_id).copied() {
            self.forget_observer(character);
        }
        // A disconnected pilot's pending loss still has to commit. The seat
        // stays frozen until the receipt is applied.
        if self.pending_losses.contains_key(&ship_id) {
            return None;
        }
        if let Some(gate) = through_gate {
            // The pilots left in its bubble see it go through the gate, then lose it.
            let out = Action::SpecialFx {
                ship: id(ship_id),
                target: Some(id(gate)),
                guid: wire::FX_JUMP_OUT,
                start: true,
                active: false,
            };
            let pilots = self.pilots_seeing(id(ship_id));
            self.broadcast(&pilots, &[out]);
        }
        // Its modules stop with no word to its pilot, whose session changes.
        self.stop_all_cycles(id(ship_id), false);
        self.forget_targeting(id(ship_id));
        let sample = self.capture_combat(ship_id, true);
        self.park.remove(id(ship_id))?;
        if let Some(ship) = self.ships.remove(&ship_id) {
            self.remove_aggression(ship.slim.character_id);
            self.law_departure(ship.slim.character_id, id(ship_id));
            self.cancel_wave(ship.slim.character_id);
            self.release_encounters(ship.slim.character_id);
        }
        self.checkpoints.forget(ship_id);
        self.forget_wounds(id(ship_id));
        self.combat.seats.remove(&id(ship_id));
        self.route_bubbles(Vec::new());
        sample
    }
    /// The client's tunnel tasklet can be asleep when the first CmdDock or
    /// CmdStargateJump arrives. Releasing the scene then clears gfx before
    /// WarpLoop's last display write (00630). Count one poll from the later
    /// arrival, in simulation time, without blocking the solar owner.
    fn warp_visual_delay(&self, ship: &Ship, requested_at: i64) -> Option<std::time::Duration> {
        let finished = ship.warp_finished_at?;
        let ready_at = finished.max(requested_at).saturating_add(WARP_VISUAL_POLL);
        if requested_at > finished.saturating_add(WARP_ARRIVAL_WINDOW) || ready_at <= self.now.0 {
            return None;
        }
        self.clock.instant_at(ready_at).map(|at| at.saturating_duration_since(std::time::Instant::now()))
    }
    /// Destiny enters Warp mode during alignment. The tunnel tasklet starts
    /// then, even though the ship can still stop. Once the normal departure
    /// checks pass, cancel alignment in both parks before releasing the scene.
    fn finish_alignment_for_departure(&mut self, ship_id: u64, requested_at: i64) -> Option<std::time::Duration> {
        let ball = id(ship_id);
        if self.ships.get(&ship_id)?.warp_issued && !self.park.in_warp(ball) {
            if self.park.ball(ball).is_some_and(|b| matches!(b.mode, crucysian_simulation::destiny::Mode::Warp { .. })) {
                self.park.stop(ball).ok()?;
                self.broadcast(&self.pilots_seeing(ball), &[Action::Stop { id: ball }]);
            }
            let ship = self.ships.get_mut(&ship_id)?;
            ship.warp_issued = false;
            ship.warp_finished_at = Some(self.now.0);
        }
        self.warp_visual_delay(self.ships.get(&ship_id)?, requested_at)
    }
    fn begin_jump(&mut self, ship_id: u64, gate: Option<&GateFacts>, requested_at: i64) -> Result<ShipEntry, JumpRefusal> {
        let ball_id = id(ship_id);
        let ball = self.park.ball(ball_id).ok_or(JumpRefusal::Missing)?;
        let ship = self.ships.get(&ship_id).ok_or(JumpRefusal::Missing)?;
        if ship.jumping {
            return Err(JumpRefusal::Jumping);
        }
        if self.park.in_warp(ball_id) {
            return Err(JumpRefusal::InWarp);
        }
        if let Some(gate) = gate
            && !within_interaction_range(ball, gate.position, gate.radius)
        {
            return Err(JumpRefusal::TooFar(surface_distance(ball, gate.position, gate.radius)));
        }
        if let Some(time) = self.criminal_seconds(ship_id) { return Err(JumpRefusal::Criminal(time)); }
        if self.hidden(ball_id) { return Err(JumpRefusal::Cloaked); }
        if self.departure_in_progress(ball_id) || self.combat.seats.get(&ball_id).is_none_or(|s| s.dying) {
            return Err(JumpRefusal::Missing);
        }
        if let Some(wait) = self.finish_alignment_for_departure(ship_id, requested_at) {
            return Err(JumpRefusal::Settling(wait));
        }
        let ball = self.park.ball(ball_id).ok_or(JumpRefusal::Missing)?;
        let ship = self.ships.get(&ship_id).ok_or(JumpRefusal::Missing)?;
        let seat = self.combat.seats.get(&ball_id).ok_or(JumpRefusal::Missing)?;
        let Owner::Pilot { account, .. } = seat.owner else { return Err(JumpRefusal::Missing) };
        let carried = ShipEntry {
            ball: ball.clone(),
            slim: ship.slim.clone(),
            account,
            context_revision: ship.context_revision,
            aggression: self.aggression_for(ship.slim.character_id),
            kill_rights: self.kill_rights_of(ship.slim.character_id),
            standings: self.standings_of(ship.slim.character_id),
            seat: seat.entry(self.now),
            warp_factor: ship.warp_factor,
        };
        if let Some(ship) = self.ships.get_mut(&ship_id) {
            ship.jumping = true;
        }
        Ok(carried)
    }
    /// Destiny raises a stopped ball's speed fraction only for GotoPoint and
    /// GotoDirection (2014 Ballpark.cpp:2900); FollowBall, Orbit and WarpTo keep it,
    /// so from a standstill they would never move. The server raises it, and says
    /// so in the same update, since both parks must agree.
    fn raise_speed(&mut self, ship: i64, to_full: bool) -> Result<Option<Action>, DestinyError> {
        let current = self.park.ball(ship).ok_or(DestinyError::Missing)?.speed_fraction;
        if current >= 1.0 || (!to_full && current > 0.0) {
            return Ok(None);
        }
        self.park.set_speed_fraction(ship, 1.0)?;
        Ok(Some(Action::SetSpeedFraction { id: ship, fraction: 1.0 }))
    }
    fn apply(&mut self, ship_id: u64, order: Order) -> Result<(), MoveRefusal> {
        let ship = id(ship_id);
        // A ship in warp proper holds its course: the client sends commands
        // regardless (a double-click in space, 00622:160), so they are ignored. So
        // are orders to a ship already on its way through a gate.
        if self.park.in_warp(ship) || self.departure_in_progress(ship) || self.ships.get(&ship_id).is_some_and(|s| s.jumping)
            || self.combat.seats.get(&ship).is_some_and(|seat| seat.dying) {
            return Ok(());
        }
        let mut actions = Vec::with_capacity(3);
        let action = match order {
            Order::GotoDirection(direction) => {
                self.park.goto_direction(ship, direction)?;
                Action::GotoDirection { id: ship, direction }
            }
            Order::Follow { target, range } => {
                actions.extend(self.raise_speed(ship, false)?);
                self.park.follow(ship, target, range)?;
                Action::FollowBall { id: ship, target, range }
            }
            Order::Orbit { target, range } => {
                actions.extend(self.raise_speed(ship, false)?);
                self.park.orbit(ship, target, range)?;
                Action::Orbit { id: ship, target, range }
            }
            Order::AlignTo { to } => {
                // Head straight for the target (the client then warps from there).
                let from = self.park.ball(ship).ok_or(DestinyError::Missing)?.position;
                let (to, _) = self.place(to)?;
                let direction = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
                self.park.goto_direction(ship, direction)?;
                Action::GotoDirection { id: ship, direction }
            }
            Order::GotoPlace { to } => {
                let (point, _) = self.place(to)?;
                self.park.goto_point(ship, point)?;
                Action::GotoPoint { id: ship, point }
            }
            Order::WarpTo { to, range } => {
                // The goal is the target's centre; the warp stops its radius plus the
                // requested range short of it (RealWarp's minimum range), so a ship
                // lands outside even a planet.
                let (point, radius) = self.place(to)?;
                let min_range = radius + range.max(0.0);
                let factor = self.ships.get(&ship_id).ok_or(DestinyError::Missing)?.warp_factor;
                if !self.park.would_warp(ship, point) {
                    // Closer than 100 km: the park flies there instead (WarpTo).
                    self.park.warp_to(ship, point, min_range, factor)?;
                    Action::GotoPoint { id: ship, point }
                } else {
                    if let Some(time) = self.criminal_seconds(ship_id) { return Err(MoveRefusal::Criminal(time)); }
                    if let Some(source) = self.combat.seats.get(&ship).and_then(|s| s.scramblers.values().next()) {
                        return Err(MoveRefusal::Scrambled(self.target_name(*source)));
                    }
                    if self.hidden(ship) && !self.warps_cloaked(ship) { return Err(MoveRefusal::Cloaked); }
                    if let Some((source, range)) = self.field_over(ship) {
                        return Err(MoveRefusal::Disrupted { range, source: self.ball_type(source), pilot: self.pilot_character(source) });
                    }
                    let landing = self.warp_landing(ship, point, min_range).filter(|edge| self.park.would_warp(ship, *edge));
                    let (point, min_range) = landing.map_or((point, min_range), |edge| (edge, 0.0));
                    // A warp aligns at full speed whatever the ship was set to (it
                    // must reach 75% of its maximum velocity to go, 0x1001b78a).
                    actions.extend(self.raise_speed(ship, true)?);
                    self.park.warp_to(ship, point, min_range, factor)?;
                    // The warp and its tunnel go out in one update, at one stamp.
                    actions.push(Action::WarpTo { id: ship, point, min_range, factor });
                    Action::SpecialFx { ship, target: None, guid: wire::FX_WARPING, start: true, active: true }
                }
            }
            Order::Stop => {
                self.park.stop(ship)?;
                Action::Stop { id: ship }
            }
            Order::SpeedFraction(fraction) => {
                self.park.set_speed_fraction(ship, fraction)?;
                let fraction = self.park.ball(ship).map_or(fraction, |b| b.speed_fraction);
                Action::SetSpeedFraction { id: ship, fraction }
            }
        };
        let warping = actions.iter().any(|a| matches!(a, Action::WarpTo { .. }));
        actions.push(action);
        let pilots = self.pilots_seeing(ship);
        self.broadcast(&pilots, &actions);
        // A warp drops every lock and pending lock and stops what may
        // not run in warp.
        if warping && self.combat.seats.get(&ship).is_some_and(|s| !s.locks.is_empty()) {
            self.clear_locks(ship);
            self.tell(ship, TargetEvent::Clear, None);
        }
        if warping {
            if let Some(ship) = self.ships.get_mut(&ship_id) {
                ship.warp_issued = true;
                ship.warp_finished_at = None;
            }
            self.stop_for_warp(ship);
        }
        Ok(())
    }
    /// A place's centre, and the radius of what is there.
    fn place(&self, place: Place) -> Result<(Vector, f64), DestinyError> {
        match place {
            Place::Ball(ball) => {
                let ball = self.park.ball(ball).filter(|found| !self.hidden(found.id)).ok_or(DestinyError::Invalid)?;
                Ok((ball.position, f64::from(ball.radius)))
            }
            Place::Spot(point) => Ok((point, 0.0)),
        }
    }
    fn interrupt_warp_alignment(&mut self, ball: i64) {
        if !self.park.in_warp(ball) && self.park.ball(ball).is_some_and(|b| matches!(b.mode, crucysian_simulation::destiny::Mode::Warp { .. }))
            && self.park.stop(ball).is_ok() {
            self.broadcast(&self.pilots_seeing(ball), &[Action::Stop { id: ball }]);
        }
    }
    /// The name a refusal gives a target: a ship by its pilot, anything else by its
    /// type. Only refusals ask, so finding a global body's type by a walk of the
    /// system's fixed bodies is off every hot path.
    fn target_name(&self, ball: i64) -> TargetName {
        match u64::try_from(ball).ok().and_then(|s| self.ships.get(&s)) {
            Some(ship) => TargetName::Pilot(ship.slim.character_id),
            None => TargetName::Type(self.ball_type(ball)),
        }
    }
    /// A ball's type: a ship's hull, a dummy's, or a static body's (0 if unknown).
    fn ball_type(&self, ball: i64) -> u32 {
        if let Some(rock) = self.mining.rock(ball) { return rock.slim.type_id; }
        if let Some(prop) = self.encounters.scenery.get(&ball) { return prop.fixed.type_id; }
        if let Some(entity) = self.entities.by_ball.get(&ball) { return entity.slim.type_id; }
        if let Some(ship) = u64::try_from(ball).ok().and_then(|s| self.ships.get(&s)) {
            return ship.slim.type_id;
        }
        if let Some((dummy, _)) = self.dummies.get(&ball) {
            return dummy.type_id;
        }
        if let Some(body) = self.statics.scenery(ball) {
            return body.slim.type_id;
        }
        if let Some(missile) = self.missile_slim(ball) { return missile.type_id; }
        if let Some(debris) = self.debris.get(&ball) { return debris.slim.type_id; }
        let fixed = self.statics.slims.iter().find(|s| i64::try_from(s.item_id) == Ok(ball));
        fixed.map_or(0, |s| s.type_id)
    }
    /// Whether `ship`'s pilot can see `target`: a global body, or a ball in its bubble.
    fn sees(&self, ship: i64, target: i64) -> bool {
        self.park.ball(target).is_some()
            && (ship == target || !self.hidden(target))
            && match self.park.bubble_of(target) {
                None => true,
                bubble => bubble == self.park.bubble_of(ship),
            }
    }
    /// What a lock needs both to start and to complete: the target in view, neither
    /// ship in warp, and the target's surface within the locker's `maxTargetRange`
    /// (76), measured as the client does (00964:814-829, 00803:2171).
    fn lock_check(&self, ship: i64, target: i64) -> Result<(), TargetRefusal> {
        let (Some(locker), Some(seat)) = (self.park.ball(ship), self.combat.seats.get(&ship)) else {
            return Err(TargetRefusal::CantValidate);
        };
        if seat.dying || self.departure_in_progress(target) || self.departure_in_progress(ship)
            || self.combat.seats.get(&target).is_some_and(|seat| seat.dying) || !self.sees(ship, target) {
            return Err(TargetRefusal::CantValidate);
        }
        if self.park.in_warp(ship) {
            return Err(TargetRefusal::SelfWarping(self.target_name(target)));
        }
        if self.park.in_warp(target) {
            return Err(TargetRefusal::OtherWarping(self.target_name(target)));
        }
        let goal = self.park.ball(target).ok_or(TargetRefusal::CantValidate)?;
        if surface_distance(locker, goal.position, f64::from(goal.radius)) >= seat.profile.hull.max_target_range {
            return Err(TargetRefusal::OutOfRange(self.target_name(target)));
        }
        Ok(())
    }
    /// AddTarget: validate, then hold the reply for the lock time,
    /// `40,000,000 / scanResolution / asinh(signatureRadius)^2` ms (00028:1268-1294).
    /// The target's signature is its seat's evaluated one; a body with no seat uses
    /// its ball radius, as the client does when its type has none (00028:1281-1287;
    /// for a station or gate type with a signature the client's countdown differs,
    /// recorded as a gap).
    fn lock(&mut self, ship_id: u64, target: i64) -> Result<LockStart, TargetRefusal> {
        let ship = id(ship_id);
        match self.ships.get(&ship_id) {
            None if !self.entities.by_ball.contains_key(&ship) => return Err(TargetRefusal::CantValidate),
            None => {}
            Some(s) if s.jumping => return Err(TargetRefusal::Jumping),
            Some(_) => {}
        }
        if target == ship {
            return Err(TargetRefusal::SelfTarget);
        }
        if let Some(type_id) = self.statics.unlockable(target) {
            return Err(TargetRefusal::Celestial(type_id));
        }
        if self.hidden(ship) { return Err(TargetRefusal::Refused("CantTargetWhileCloaked")); }
        if self.recalibrating(ship) { return Err(TargetRefusal::Refused("DeniedTargetAfterCloak")); }
        self.lock_check(ship, target)?;
        let seat = self.combat.seats.get(&ship).ok_or(TargetRefusal::CantValidate)?;
        match seat.locks.get(&target) {
            Some(Lock::Locked) => return Ok(LockStart::Locked(seat.locked())),
            Some(Lock::Locking { .. }) => return Err(TargetRefusal::Duplicate),
            None => {}
        }
        if !seat.jammers.is_empty() {
            return Err(TargetRefusal::Jammed(self.target_name(target)));
        }
        check_limits(seat.locks.len(), &seat.profile)?;
        let signature = match self.combat.seats.get(&target) {
            Some(goal) => goal.profile.hull.signature_radius,
            None => self.park.ball(target).map_or(0.0, |b| f64::from(b.radius)),
        };
        let ms = lock_time_ms(seat.profile.hull.scan_resolution, signature.max(1.0)).unwrap_or(DEFAULT_LOCK_MS);
        let seq = self.combat.next_seq();
        let at = SimTime100ns(self.now.0.saturating_add((ms * TICKS_PER_MS).ceil() as i64));
        let (reply, done) = oneshot::channel();
        if let Some(seat) = self.combat.seats.get_mut(&ship) {
            seat.locks.insert(target, Lock::Locking { seq, reply });
        }
        if let Some(goal) = self.combat.seats.get_mut(&target) {
            goal.lockers.insert(ship);
        }
        self.combat.schedule(at, seq, Timer::Lock { ship, target, seq });
        Ok(LockStart::Held { wait: Duration::from_secs_f64(ms / 1000.0), done })
    }
    /// A lock's timer: checked again, then locked and answered (`(False, ids)`), and
    /// the target's pilot told `otheradd` (on completion), or failed
    /// with its refusal. A reply nobody waits for any more locks nothing.
    fn complete_lock(&mut self, ship: i64, target: i64, seq: u64) {
        let current = self
            .combat
            .seats
            .get(&ship)
            .is_some_and(|s| matches!(s.locks.get(&target), Some(Lock::Locking { seq: at, .. }) if *at == seq));
        if !current {
            return;
        }
        let check = self.lock_check(ship, target);
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let Some(Lock::Locking { reply, .. }) = seat.locks.remove(&target) else { return };
        let answered = match check {
            Ok(()) => {
                seat.locks.insert(target, Lock::Locked);
                let answer: LockResult = Ok(seat.locked());
                let answered = reply.send(answer).is_ok() || self.entities.by_ball.contains_key(&ship);
                if !answered {
                    seat.locks.remove(&target);
                }
                answered
            }
            Err(refusal) => {
                let _ = reply.send(Err(refusal));
                false
            }
        };
        if answered {
            self.tell(target, TargetEvent::OtherAdd, Some(ship));
            self.wake_entity(ship);
        } else if let Some(goal) = self.combat.seats.get_mut(&target) {
            goal.lockers.remove(&ship);
        }
    }
    /// The one way a lock ends. A pending lock's held reply fails with
    /// `TargetCantValidate`; a completed one is `lost` to the locker's pilot when
    /// `tell_locker`, and `otherlost` to the target's.
    fn lose(&mut self, ship: i64, target: i64, tell_locker: bool) {
        let Some(lock) = self.combat.seats.get_mut(&ship).and_then(|s| s.locks.remove(&target)) else { return };
        self.wake_entity(ship);
        if let Some(goal) = self.combat.seats.get_mut(&target) {
            goal.lockers.remove(&ship);
        }
        match lock {
            Lock::Locking { reply, .. } => {
                let _ = reply.send(Err(TargetRefusal::CantValidate));
            }
            Lock::Locked => {
                if tell_locker {
                    self.tell(ship, TargetEvent::Lost, Some(target));
                }
                self.tell(target, TargetEvent::OtherLost, Some(ship));
            }
        }
    }
    /// Drop every lock of a ship (its pilot is told `clear` by the caller).
    fn clear_locks(&mut self, ship: i64) {
        let targets: Vec<i64> = self.combat.seats.get(&ship).map_or_else(Vec::new, |s| s.locks.keys().copied().collect());
        for target in targets {
            self.lose(ship, target, false);
        }
    }
    /// A ship leaving the system: its own locks end silently for it (its client
    /// clears on the session change, 00964:404-406), and every ship locking it loses
    /// it (`lost`; a pending lock fails).
    fn forget_targeting(&mut self, ship: i64) {
        self.clear_locks(ship);
        let lockers: Vec<i64> = self.combat.seats.get(&ship).map_or_else(Vec::new, |s| s.lockers.iter().copied().collect());
        for locker in lockers {
            self.lose(locker, ship, true);
        }
    }
    /// Once per Evolve: every completed lock whose target left the locker's view or
    /// reach is `lost`. One distance test per lock.
    fn drop_unreachable_locks(&mut self) {
        let mut lost = Vec::new();
        for (ship, seat) in &self.combat.seats {
            for (target, lock) in &seat.locks {
                if matches!(lock, Lock::Locked) && matches!(self.lock_check(*ship, *target), Err(TargetRefusal::CantValidate | TargetRefusal::OutOfRange(_))) {
                    lost.push((*ship, *target));
                }
            }
        }
        for (ship, target) in lost {
            self.lose(ship, target, true);
        }
    }
    /// OnTarget to the pilot flying `ball`, if one observes from it.
    fn tell(&self, ball: i64, event: TargetEvent, tid: Option<i64>) {
        let Some(character) = u64::try_from(ball).ok().and_then(|s| self.pilot_of.get(&s)).copied() else { return };
        match on_target_event(event, tid, self.limits) {
            Ok(event) => self.hub.notify(&[character], &event),
            Err(error) => eprintln!("space: OnTarget for {character} not built: {error:#}"),
        }
    }
    /// The synced pilots in a ball's bubble, or of a hidden one its own.
    fn pilots_seeing(&self, ball: i64) -> Vec<u64> {
        if self.hidden(ball) {
            let own = u64::try_from(ball).ok().and_then(|ship| self.pilot_of.get(&ship));
            return own.filter(|pilot| self.observers.get(pilot).is_some_and(|observer| observer.synced)).copied().into_iter().collect();
        }
        self.park
            .bubble_of(ball)
            .and_then(|b| self.watching.get(&b))
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    fn observe(&mut self, character_id: u64, ship_id: u64, first_state_at: Option<i32>) {
        if self.ships.get(&ship_id).is_none_or(|ship| ship.slim.character_id != character_id) {
            return;
        }
        let current = self.observers.get_mut(&character_id).filter(|observer| observer.ship_id == ship_id);
        if let Some(observer) = current
            && first_state_at.is_some() && observer.first_state_at == first_state_at
            && let Some(handoff) = observer.loss_handoff.take()
        {
            if let LossUpdates::Pending(updates) = handoff.into_inner() {
                observer.first_state_at = None;
                for update in updates { self.hub.notify(&[character_id], &update); }
                return;
            }
        }
        let first_state_at = self.observers.get(&character_id)
            .filter(|observer| observer.ship_id == ship_id)
            .and_then(|observer| observer.first_state_at)
            .or(first_state_at);
        self.forget_observer(character_id);
        self.observers.insert(character_id, Observer {
            ship_id, synced: false, first_state_at,
            interrupted: Cell::new(false), loss_handoff: None,
        });
        self.pilot_of.insert(ship_id, character_id);
    }

    fn hold_capsule_updates(&mut self, character_id: u64, ship_id: u64, first_state_at: i32) {
        self.observers.insert(character_id, Observer {
            ship_id, synced: true, first_state_at: Some(first_state_at),
            interrupted: Cell::new(false), loss_handoff: Some(RefCell::new(LossUpdates::Pending(Vec::new()))),
        });
        self.pilot_of.insert(ship_id, character_id);
        if let Some(bubble) = self.park.bubble_of(id(ship_id)) {
            self.watching.entry(bubble).or_default().insert(character_id);
        }
    }

    /// Drop a pilot's observation (its ship left, or it observes again).
    fn forget_observer(&mut self, character_id: u64) {
        let Some(observer) = self.observers.remove(&character_id) else { return };
        if self.pilot_of.get(&observer.ship_id) == Some(&character_id) {
            self.pilot_of.remove(&observer.ship_id);
        }
        if let Some(bubble) = self.park.bubble_of(id(observer.ship_id)) {
            self.unwatch(bubble, character_id);
        }
    }
    fn unwatch(&mut self, bubble: u64, character_id: u64) {
        if let Some(set) = self.watching.get_mut(&bubble) {
            set.remove(&character_id);
            if set.is_empty() {
                self.watching.remove(&bubble);
            }
        }
    }
    /// The non-global balls of a bubble that can be seen now (none for None).
    fn members(&self, bubble: Option<u64>) -> BTreeSet<i64> {
        bubble.map(|b| self.park.bubble_members(b).filter(|ball| !self.hidden(*ball)).collect()).unwrap_or_default()
    }
    /// Send everyone what the park's bubble changes since the last call mean to
    /// them, plus `extra` actions for the pilots of a bubble (after its changes).
    /// A ball in `exploding` that leaves explodes in the same update.
    fn route_bubbles(&mut self, extra: Vec<(u64, OneShot)>) {
        let transitions = self.park.take_bubble_transitions();
        if transitions.is_empty() && extra.is_empty() {
            self.exploding.clear();
            return;
        }
        // Each ball's net change over the batch, in the order first seen.
        let mut net: Vec<(i64, Option<u64>, Option<u64>)> = Vec::with_capacity(transitions.len());
        let mut seen: HashMap<i64, usize> = HashMap::with_capacity(transitions.len());
        for t in transitions {
            match seen.get(&t.ball) {
                Some(&i) => net[i].2 = t.to,
                None => {
                    seen.insert(t.ball, net.len());
                    net.push((t.ball, t.from, t.to));
                }
            }
        }
        net.retain(|(_, from, to)| from != to);
        self.entity_transitions(&net);
        let mut left: HashMap<u64, Vec<i64>> = HashMap::new();
        let mut entered: HashMap<u64, Vec<i64>> = HashMap::new();
        let mut movers = Vec::new();
        for (ball, from, to) in &net {
            let seen = !self.hidden(*ball);
            if let Some(f) = from && seen {
                left.entry(*f).or_default().push(*ball);
            }
            if let Some(t) = to && seen {
                entered.entry(*t).or_default().push(*ball);
            }
            let pilot = u64::try_from(*ball).ok().and_then(|s| self.pilot_of.get(&s)).copied();
            if let Some(character) = pilot
                && self.observers.get(&character).is_some_and(|o| o.synced)
            {
                movers.push((character, *ball, *from, *to));
            }
        }
        let mut extras: HashMap<u64, Vec<OneShot>> = HashMap::new();
        for (bubble, fx) in extra {
            extras.entry(bubble).or_default().push(fx);
        }
        // A pilot whose ship moved sees the difference between its two bubbles.
        let moving: HashSet<u64> = movers.iter().map(|m| m.0).collect();
        for (character, ship, from, to) in movers {
            let mut before = self.members(from);
            if let Some(f) = from {
                for b in entered.get(&f).into_iter().flatten() {
                    before.remove(b);
                }
                before.extend(left.get(&f).into_iter().flatten());
            }
            let after = self.members(to);
            let gone: Vec<i64> = before.difference(&after).copied().filter(|b| *b != ship).collect();
            let came: Vec<i64> = after.difference(&before).copied().filter(|b| *b != ship).collect();
            if let Some(f) = from {
                self.unwatch(f, character);
            }
            if let Some(t) = to {
                self.watching.entry(t).or_default().insert(character);
            }
            let mut actions = self.view_changes(gone, &came);
            if let Some(more) = to.and_then(|t| extras.get(&t)) {
                actions.extend(more.iter().map(|fx| fx.action()));
            }
            self.broadcast(&[character], &actions);
        }
        // Pilots who stayed share one update per bubble.
        let mut bubbles: BTreeSet<u64> = left.keys().chain(entered.keys()).copied().collect();
        bubbles.extend(extras.keys().copied());
        for bubble in bubbles {
            let pilots: Vec<u64> = self
                .watching
                .get(&bubble)
                .into_iter()
                .flatten()
                .copied()
                .filter(|c| !moving.contains(c))
                .collect();
            if pilots.is_empty() {
                continue;
            }
            let gone = left.get(&bubble).cloned().unwrap_or_default();
            let came = entered.get(&bubble).cloned().unwrap_or_default();
            let mut actions = self.view_changes(gone, &came);
            actions.extend(extras.get(&bubble).into_iter().flatten().map(|fx| fx.action()));
            self.broadcast(&pilots, &actions);
        }
        self.exploding.clear();
        self.forget_hidden();
    }
    /// RemoveBalls for `gone`, each exploding one named by a TerminalExplosion in
    /// the same update first (00318:1004-1008), then AddBalls for `came` (as one
    /// chunk).
    fn view_changes(&self, gone: Vec<i64>, came: &[i64]) -> Vec<Action> {
        let mut actions = Vec::with_capacity(3);
        let terminal = gone.iter().filter(|b| self.exploding.contains(b)).map(|b| Action::TerminalExplosion { id: *b });
        let explosions: Vec<_> = terminal.collect();
        let mut removes = (!gone.is_empty()).then_some(Action::RemoveBalls { ids: gone });
        let explosive = !explosions.is_empty();
        if !explosive {
            actions.extend(removes.take());
        }
        let mut views: Vec<BallView<'_>> = came.iter().filter_map(|b| self.view(*b)).collect();
        if explosive { views.sort_by_key(|view| !matches!(view.slim, SlimRef::Debris(_))); }
        if !views.is_empty() {
            match wire::add_balls_chunk(self.park.tick(), &views, self.limits) {
                Ok(chunk) => actions.push(Action::AddBalls { chunk }),
                Err(error) => eprintln!("space: AddBalls not built: {error:#}"),
            }
        }
        if explosive {
            actions.extend(explosions);
            // In terminal updates the wreck is prepared while its launcher
            // still exists in the client's park (00749:15-46).
            actions.extend(removes);
        }
        actions
    }
    fn send_pending_states(&mut self) {
        let pending: Vec<u64> = self
            .observers
            .iter()
            .filter(|(_, o)| !o.synced)
            .map(|(c, _)| *c)
            .collect();
        for character_id in pending {
            self.send_state(character_id);
        }
    }
    fn send_state(&mut self, character_id: u64) {
        let Some(observer) = self.observers.get(&character_id) else { return };
        if let Some(handoff) = &observer.loss_handoff {
            // The client's own reset request requires a complete state.
            handoff.replace(LossUpdates::Reset);
            return;
        }
        let tick = self.park.tick();
        if observer.first_state_at.is_some_and(|first| tick.wrapping_sub(first) < 0) {
            return;
        }
        let ego = observer.ship_id;
        let arrival_gate = self.ships.get(&ego).and_then(|ship| ship.arrival_gate);
        let bubble = self.park.bubble_of(id(ego));
        let mut members = self.members(bubble);
        members.insert(id(ego));
        let views: Vec<_> = members.iter().filter_map(|b| self.view(*b)).collect();
        let update = wire::set_state_bag(tick, &self.statics, &views, ego, self.limits, &self.live_aggression())
            .and_then(|bag| {
                let mut actions = vec![Action::SetState { bag }];
                if let Some(gate) = arrival_gate {
                    actions.extend(OneShot::gate_arrival(ego, gate).map(OneShot::action));
                }
                self.destiny_event(&actions)
            });
        match update {
            Ok(update) => {
                let mut admitted = false;
                self.hub.notify_tracked(&[character_id], &update, &mut |_| admitted = true);
                if !admitted { return; }
                if let Some(ship) = self.ships.get_mut(&ego) {
                    ship.arrival_gate = None;
                }
                if let Some(observer) = self.observers.get_mut(&character_id) {
                    observer.synced = true;
                    observer.first_state_at = None;
                    observer.interrupted.set(false);
                }
                if let Some(bubble) = bubble {
                    self.watching.entry(bubble).or_default().insert(character_id);
                }
            }
            Err(error) => eprintln!("space: state for {character_id} not built: {error:#}"),
        }
    }
    fn broadcast(&self, characters: &[u64], actions: &[Action]) {
        if characters.is_empty() || actions.is_empty() {
            return;
        }
        match self.destiny_event(actions) {
            Ok(event) => self.notify_observed(characters, &event),
            Err(error) => eprintln!("space: destiny update not built: {error:#}"),
        }
    }

    fn destiny_event(&self, actions: &[Action]) -> Result<Arc<SelectedEvent>> {
        let arguments = wire::destiny_update(self.park.tick(), actions, self.limits)?;
        Ok(Arc::new(SelectedEvent { name: DESTINY_EVENT, arguments: Arc::new(arguments) }))
    }

    fn notify_observed(&self, characters: &[u64], event: &Arc<SelectedEvent>) {
        let handoff = |character| self.observers.get(&character).and_then(|o| o.loss_handoff.as_ref());
        let live = if characters.iter().any(|&character| handoff(character).is_some()) {
            Cow::Owned(characters.iter().copied().filter(|&character| {
                let Some(handoff) = handoff(character) else { return true };
                let mut updates = handoff.borrow_mut();
                match &mut *updates {
                    LossUpdates::Pending(updates) if updates.len() < MAX_LOSS_HANDOFF_UPDATES => updates.push(Arc::clone(event)),
                    _ => *updates = LossUpdates::Reset,
                }
                false
            }).collect::<Vec<_>>())
        } else {
            Cow::Borrowed(characters)
        };
        if self.pending_losses.is_empty() {
            self.hub.notify(&live, event);
            return;
        }
        // The selected barrier also closes between the lethal hit and the
        // terminal frame. A missed old-context update invalidates incremental
        // continuity; the capsule will then use the client's full reset path.
        let mut dying = live.iter().filter_map(|character| {
            self.observers.get(character)
                .filter(|observer| self.pending_losses.contains_key(&observer.ship_id))
                .map(|observer| (*character, observer))
        }).collect::<Vec<_>>();
        if dying.is_empty() {
            self.hub.notify(&live, event);
            return;
        }
        self.hub.notify_tracked(&live, event, &mut |character| {
            if let Some(index) = dying.iter().position(|(dying, _)| *dying == character) {
                dying.swap_remove(index);
            }
        });
        for (_, observer) in dying {
            observer.interrupted.set(true);
        }
    }
}

/// A one-shot effect on a ball, without a target (`start` 1, `active` 0), sent to
/// a bubble's pilots after its membership changes.
#[derive(Clone, Copy)]
struct OneShot {
    ball: i64,
    guid: &'static [u8],
}
impl OneShot {
    fn gate_arrival(ship: u64, gate: u64) -> [Self; 2] {
        [
            Self { ball: id(ship), guid: wire::FX_JUMP_IN },
            Self { ball: id(gate), guid: wire::FX_GATE_ACTIVITY },
        ]
    }

    fn action(self) -> Action {
        Action::SpecialFx { ship: self.ball, target: None, guid: self.guid, start: true, active: false }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::space::wire::tests::{ship_slim, statics};
    use crucysian_protocol::{Graph, NodeId, Value};
    use crucysian_simulation::destiny::{FLAG_INTERACTIVE, FLAG_MASSIVE};
    use std::sync::Mutex;

    mod effects;
    pub(in crate::space) mod encounters;
    mod heat;
    mod police;

    const GATE: u64 = 50001248;
    const BELT: i64 = 40009077;
    type Calls = Vec<(String, Vec<i64>)>;

    /// What each pilot was sent: every update as its calls, each with its ball IDs.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(u64, Calls)>>);
    impl UpdateSink for Recorder {
        fn notify(&self, characters: &[u64], event: &Arc<SelectedEvent>) {
            // Destiny updates as their calls; any other notification by its name.
            let calls = if event.name == DESTINY_EVENT {
                calls(&event.arguments)
            } else {
                vec![(event.name.to_string(), Vec::new())]
            };
            let mut sent = self.0.lock().unwrap();
            sent.extend(characters.iter().map(|c| (*c, calls.clone())));
        }
    }
    impl Recorder {
        /// Everything sent to `character` since the last take, in order.
        fn take(&self, character: u64) -> Calls {
            let mut sent = self.0.lock().unwrap();
            let (mine, rest): (Vec<_>, Vec<_>) = sent.drain(..).partition(|(c, _)| *c == character);
            *sent = rest;
            mine.into_iter().flat_map(|(_, calls)| calls).collect()
        }
        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }
    fn int(g: &Graph, node: NodeId) -> Option<i64> {
        match &g.nodes[node] {
            Value::Int(v) => Some(*v),
            _ => None,
        }
    }
    fn item_ids(g: &Graph, list: NodeId) -> Vec<i64> {
        let Value::List(slims) = &g.nodes[list] else { panic!("slim list") };
        slims
            .iter()
            .map(|s| {
                let Value::Instance { state, .. } = &g.nodes[*s] else { panic!("slim") };
                let Value::Dict(fields) = &g.nodes[*state] else { panic!("slim fields") };
                let (_, v) = fields.iter().find(|(k, _)| matches!(&g.nodes[*k], Value::Bytes(b) if b == b"itemID")).unwrap();
                int(g, *v).unwrap()
            })
            .collect()
    }
    fn calls(g: &Graph) -> Calls {
        let Value::Tuple(root) = &g.nodes[g.root] else { panic!("update") };
        let Value::List(entries) = &g.nodes[root[0]] else { panic!("entries") };
        entries
            .iter()
            .map(|e| {
                let Value::Tuple(entry) = &g.nodes[*e] else { panic!("entry") };
                let Value::Tuple(call) = &g.nodes[entry[1]] else { panic!("call") };
                let Value::Bytes(name) = &g.nodes[call[0]] else { panic!("name") };
                let Value::Tuple(args) = &g.nodes[call[1]] else { panic!("args") };
                let name = String::from_utf8(name.clone()).unwrap();
                let ids = match name.as_str() {
                    "RemoveBalls" => {
                        let Value::List(ids) = &g.nodes[args[0]] else { panic!("ids") };
                        ids.iter().filter_map(|i| int(g, *i)).collect()
                    }
                    "AddBalls" => {
                        let Value::Tuple(chunk) = &g.nodes[args[0]] else { panic!("chunk") };
                        item_ids(g, chunk[1])
                    }
                    "SetState" => {
                        let Value::Instance { state, .. } = &g.nodes[args[0]] else { panic!("bag") };
                        let Value::Dict(fields) = &g.nodes[*state] else { panic!("bag fields") };
                        let (_, slims) = fields.iter().find(|(k, _)| matches!(&g.nodes[*k], Value::Bytes(b) if b == b"slims")).unwrap();
                        item_ids(g, *slims)
                    }
                    "OnSpecialFX" => [args[0], args[3]].iter().filter_map(|a| int(g, *a)).collect(),
                    _ => int(g, args[0]).into_iter().collect(),
                };
                (name, ids)
            })
            .collect()
    }

    /// The profile jobs a system asked for.
    use crucysian_storage::space_events::SpaceEvent;
    type Delivery = ([u8; 16], Arc<SpaceEvent>, oneshot::Sender<EventAck>);

    #[derive(Default)]
    struct TestDeliveries {
        refuse_next: bool,
        hold_all: bool,
        attempts: Vec<[u8; 16]>,
        held: Vec<Delivery>,
    }

    #[derive(Default)]
    struct Jobs(
        Mutex<Vec<ProfileJob>>, Mutex<Vec<(crate::space::loss::LossJob, Arc<crucysian_storage::kills::LossReport>)>>, Mutex<Vec<(u64, i64, Option<u64>)>>,
        Mutex<Vec<crucysian_storage::npc_bounties::BountyKill>>,
        Mutex<Vec<crucysian_storage::character_histories::SecurityLoss>>,
        Mutex<Vec<SalvageJob>>,
        Mutex<Vec<BurntOut>>,
        Mutex<Vec<crucysian_storage::module_repair::ModuleRepair>>,
        Mutex<Vec<crucysian_storage::customs::CustomsSearch>>,
        Mutex<Vec<(crucysian_storage::customs::CustomsSearch, Vec<crucysian_storage::customs::Smuggled>)>>,
        Mutex<TestDeliveries>,
    );
    impl ProfileSink for Jobs {
        fn search_ship(&self, search: crucysian_storage::customs::CustomsSearch) { self.8.lock().unwrap().push(search); }
        fn search_again(&self, search: crucysian_storage::customs::CustomsSearch, found: Vec<crucysian_storage::customs::Smuggled>) { self.9.lock().unwrap().push((search, found)); }
        fn burn_out(&self, module: BurntOut) { self.6.lock().unwrap().push(module); }
        fn repair_module(&self, repair: crucysian_storage::module_repair::ModuleRepair) -> bool {
            self.7.lock().unwrap().push(repair);
            true
        }
        fn submit(&self, job: ProfileJob) -> bool {
            self.0.lock().unwrap().push(job);
            true
        }
        fn checkpoint(&self, _: Vec<Checkpoint>, receipt: oneshot::Sender<bool>) { let _ = receipt.send(true); }
        fn submit_loss(&self, job: crate::space::loss::LossJob, report: Arc<crucysian_storage::kills::LossReport>, _: oneshot::Sender<()>) {
            self.1.lock().unwrap().push((job, report));
        }
        fn retire_container(&self, container: u64, at: i64, wreck_system: Option<u64>) -> bool {
            self.2.lock().unwrap().push((container, at, wreck_system));
            true
        }
        fn mine(&self, _: MiningJob) -> bool { true }
        fn salvage(&self, job: SalvageJob) -> bool {
            self.5.lock().unwrap().push(job);
            true
        }
        fn scan_cargo(&self, _: u64, _: u64) {}
        fn move_container(&self, _: u64, _: u64, _: Vector) {}
        fn persist(&self, operation: [u8; 16], event: Arc<SpaceEvent>, done: oneshot::Sender<EventAck>) {
            let mut deliveries = self.10.lock().unwrap();
            deliveries.attempts.push(operation);
            if std::mem::take(&mut deliveries.refuse_next) { return; }
            if deliveries.hold_all || matches!(event.as_ref(), SpaceEvent::Wreck(_)) {
                deliveries.held.push((operation, event, done));
                return;
            }
            match event.as_ref() {
                SpaceEvent::Bounty(kill) => self.3.lock().unwrap().push(*kill),
                SpaceEvent::MissionKill(kill) => {
                    if let Some(bounty) = kill.bounty { self.3.lock().unwrap().push(bounty); }
                    let _=done.send(EventAck::mission(kill));
                    return;
                }
                SpaceEvent::Standing(loss) => self.4.lock().unwrap().push(*loss),
                SpaceEvent::Wreck(_) => unreachable!(),
            }
            let _ = done.send(EventAck::Recorded);
        }
    }
    fn shot(by: i64) -> kills::Shot { kills::Shot { by, weapon: 2048 } }
    fn system() -> (SystemTask, Arc<Recorder>) {
        let (task, recorder, _) = system_with_jobs();
        (task, recorder)
    }
    #[test]
    fn idle_owner_keeps_its_route_for_current_callers_and_queued_commands() {
        let system_id = 30_000_001;
        let (tx, mut rx) = mpsc::channel(1);
        let caller = tx.clone();
        let systems = Arc::new(Mutex::new(HashMap::from([(system_id, tx)])));
        let routes = Arc::downgrade(&systems);

        assert!(!retire_idle_owner(&routes, system_id, &rx));
        assert!(caller.try_send(Command::CheckpointProgress).is_ok());
        drop(caller);
        assert!(!retire_idle_owner(&routes, system_id, &rx));
        assert!(matches!(rx.try_recv(), Ok(Command::CheckpointProgress)));
        assert!(retire_idle_owner(&routes, system_id, &rx));
        assert!(!systems.lock().unwrap().contains_key(&system_id));
    }

    fn system_with_jobs() -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
        system_with_debris(Vec::new())
    }

    #[test]
    fn idle_system_retries_refusal_and_failed_or_lost_receipts_in_pilot_order() {
        use crucysian_storage::npc_bounties::BountyKill;
        let (mut task, _, jobs) = system_with_jobs();
        assert!(task.can_unload());
        *jobs.10.lock().unwrap() = TestDeliveries { refuse_next: true, hold_all: true, ..Default::default() };
        let kill = BountyKill { character_id: 11, solar_system_id: 7, type_id: 42, amount_minor: 100, now_filetime: 1000 };
        task.record_event(SpaceEvent::Bounty(kill));
        task.record_event(SpaceEvent::Bounty(kill));
        let next = || jobs.10.lock().unwrap().held.pop().unwrap();
        let first = jobs.10.lock().unwrap().attempts[0];
        assert!(!task.can_unload());
        assert!(jobs.10.lock().unwrap().held.is_empty());
        for _ in 0..2 {
            task.now.0 += 8 * 10_000_000;
            task.retry_events();
            let (operation, event, done) = next();
            assert_eq!(operation, first);
            assert!(matches!(event.as_ref(), SpaceEvent::Bounty(k) if *k == kill));
            task.retry_events(); // A live worker already owns the attempt.
            assert!(jobs.10.lock().unwrap().held.is_empty());
            drop(done);
            task.retry_events();
            assert!(!task.can_unload());
        }
        task.now.0 += 8 * 10_000_000;
        task.retry_events();
        let (operation, _, done) = next();
        assert_eq!(operation, first);
        assert!(done.send(EventAck::Recorded).is_ok());
        task.retry_events(); // Even when the command queue could not take the wake.
        let (second, _, done) = next();
        assert_ne!(second, first);
        assert!(!task.can_unload());
        assert!(done.send(EventAck::Recorded).is_ok());
        task.event_progress(11);
        assert!(task.can_unload());
        assert_eq!(jobs.10.lock().unwrap().attempts, [first, first, first, first, second]);
    }

    /// A system spawned with this debris standing in storage.
    fn system_with_debris(debris: Vec<(Ball, Debris)>) -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
        let recorder = Arc::new(Recorder::default());
        let jobs = Arc::new(Jobs::default());
        let task = SystemTask::new(SystemConfig {
            statics: Arc::new(statics()),
            rocks: BTreeMap::new(),
            ore_generation: 0,
            container_capacity: debris.len().max(8),
            debris,
            hub: Arc::clone(&recorder) as Arc<dyn UpdateSink>,
            limits: Limits { bytes: 32 * 1024 * 1024, ..Limits::default() },
            first_tick: 1,
            ship_capacity: 8,
            npcs: Arc::new(NpcCatalog::default()),
            npc_settings: NpcSettings::new(&crucysian_domain::limits::ServerLimits::default()).unwrap(),
            idle: Duration::from_secs(300),
            clock: Arc::new(SimulationClock::new(1).unwrap()),
            performance: Arc::default(),
            seed: 1,
            profiles: Arc::clone(&jobs) as Arc<dyn ProfileSink>,
            wars: Arc::default(),
        })
        .unwrap();
        (task, recorder, jobs)
    }
    /// Just outside the fixture gate's 3,532 m hull, within its jump range: a ship
    /// inside the hull would be pushed out of it.
    const BESIDE_GATE: Vector = [0.0, 4_000.0, 0.0];
    fn near_gate(task: &SystemTask, by: Vector) -> Vector {
        let g = task.statics.gates[&GATE].position;
        [g[0] + by[0], g[1] + by[1], g[2] + by[2]]
    }
    fn entry(ship: u64, character: u64, position: Vector) -> ShipEntry {
        ShipEntry {
            ball: Ball::free(id(ship), 40.0, 1_200_000.0, 330.0, 3.2, position, [0.0; 3], FLAG_MASSIVE | FLAG_INTERACTIVE),
            slim: ship_slim(ship, character),
            account: character,
            context_revision: 1,
            aggression: Vec::new(),
            kill_rights: Vec::new(),
            standings: Default::default(),
            seat: SeatEntry::whole(crate::space::combat::tests::profile()),
            warp_factor: 30,
        }
    }
    fn enter(task: &mut SystemTask, ship: u64, character: u64, position: Vector, through_gate: Option<u64>) {
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Enter { ship: entry(ship, character, position), through_gate, reply });
        done.try_recv().unwrap().unwrap();
    }
    /// A pilot in its ship, synced with the system.
    fn pilot(task: &mut SystemTask, ship: u64, character: u64, position: Vector) {
        enter(task, ship, character, position, None);
        task.handle(Command::Observe { character_id: character, ship_id: ship, first_state_at: None });
    }
    #[test]
    fn midflight_membership_advances_checkpoints_without_moving_or_replacing_the_ship() {
        let (mut task, events) = system();
        pilot(&mut task, 1001, 11, BESIDE_GATE);
        pilot(&mut task, 1002, 12, [5000., 4000., 0.]);
        task.route_bubbles(Vec::new());
        task.send_pending_states();
        assert!(task.pilots_seeing(1001).contains(&12));
        events.clear();
        let before = task.capture_combat(1001, true).unwrap();
        let guest = crate::docked_services::StationGuest {
            character_id: 11, corporation_id: 98_000_003,
            alliance_id: Some(99_000_001), war_faction_id: None,
        };
        assert!(task.change_membership(1001, 12, 1, 2, guest).is_err());
        assert!(task.change_membership(1001, 11, 2, 3, guest).is_err());
        task.change_membership(1001, 11, 1, 3, guest).unwrap();
        assert!(task.change_membership(1001, 11, 1, 2, guest).is_err());
        let after = task.capture_combat(1001, true).unwrap();
        assert_eq!((before.context, after.context), (1, 3));
        assert_eq!(before.position, after.position);
        assert_eq!(task.park.ball(1001).unwrap().corporation, 98_000_003);
        assert_eq!(task.ships[&1001].slim.alliance_id, Some(99_000_001));
        for pilot in [11, 12] {
            assert!(events.take(pilot).contains(&("OnSlimItemChange".to_string(), vec![1001])));
        }
    }

    fn order(task: &mut SystemTask, ship: u64, order: Order) {
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Move { ship_id: ship, order, reply });
        done.try_recv().unwrap().unwrap();
    }
    fn begin_jump(task: &mut SystemTask, ship: u64) -> Result<ShipEntry, JumpRefusal> {
        let gate = task.statics.gates[&GATE];
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::BeginJump { ship_id: ship, gate: Some(gate), requested_at: task.now.0, reply });
        done.try_recv().unwrap()
    }
    fn names(calls: &Calls) -> Vec<&str> {
        calls.iter().map(|(n, _)| n.as_str()).collect()
    }
    fn removed(calls: &Calls) -> Vec<i64> {
        calls.iter().filter(|(n, _)| n == "RemoveBalls").flat_map(|(_, ids)| ids.clone()).collect()
    }

    #[test]
    fn a_player_loss_waits_for_commit_then_changes_the_ballpark_once() -> Result<()> {
        use crate::space::{loss::DebrisType, wire::{DebrisSlim, WreckSlim}};
        let (mut task, recorder, jobs) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        pilot(&mut task, 1002, 12, position);
        task.send_pending_states();
        recorder.clear();

        assert!(task.apply_combat_damage(1001, [1.0e6; 4], shot(1002))? > 0.0);
        assert_eq!(task.apply_combat_damage(1001, [1.0e6; 4], shot(1002))?, 0.0);
        assert!(task.ships.contains_key(&1001));
        assert!(!task.heal(1001));
        assert!(recorder.take(12).is_empty());
        let [(job, report)] = jobs.1.lock().unwrap().clone().try_into().unwrap();
        let kill = report.kill.as_ref().expect("shot down");
        assert_eq!((kill.victim.character, kill.final_blow.who.character, kill.final_blow.weapon_type), (Some(11), Some(12), 2048));
        assert!(kill.others.is_empty() && kill.damage_taken > 0.0 && kill.damage_taken == kill.final_blow.damage);

        let kind = DebrisType { type_id: 26468, radius: 14.0 };
        let wreck = DebrisSlim { item_id: 1003, type_id: kind.type_id, owner_id: 11, corporation_id: Some(5),
            loot_rights: Some(vec![Some(11)]), wreck: Some(WreckSlim { launcher_id: Some(1001), empty: true }) };
        let capsule = entry(1004, 11, position);
        let state = ContainerState { kind: crucysian_storage::space_cargo::ContainerKind::Wreck, owner: 11, corporation: 5, abandoned: false, expires: job.at + 1, timer: 0 };
        let wreck = Debris { slim: wreck, container: Some(state) };
        let scene = LossScene { job, debris: debris(kind, wreck, position), capsule: Some(capsule) };
        let visual = task.loss_committed(scene)?.expect("the victim observed its old ship");
        let expected = vec![("AddBalls".to_string(), vec![1003, 1004]),
            ("TerminalExplosion".to_string(), vec![1001]), ("RemoveBalls".to_string(), vec![1001])];
        assert_eq!(calls(&visual.args), expected);
        assert_eq!(recorder.take(12), expected);
        assert!(!task.ships.contains_key(&1001));
        task.broadcast(&[11], &[Action::Stop { id: 1004 }]);
        task.send_pending_states();
        assert!(recorder.take(11).is_empty(), "capsule updates wait for the written session change");
        task.handle(Command::Observe { character_id: 11, ship_id: 1004, first_state_at: Some(visual.capsule_state_at()) });
        assert_eq!(recorder.take(11), vec![("Stop".to_owned(), vec![1004])]);
        task.tick();
        task.tick();
        assert!(recorder.take(11).is_empty(), "an admitted terminal frame keeps the existing park");
        assert_eq!(task.observers[&11].ship_id, 1004);
        task.handle(Command::Resync { character_id: 11 });
        assert_eq!(names(&recorder.take(11)), vec!["SetState"]);
        Ok(())
    }

    #[test]
    fn a_capsule_handoff_reset_waits_for_the_terminal_frame() -> Result<()> {
        let (mut task, recorder) = system();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1004, 11, position);
        task.send_pending_states();
        recorder.clear();
        task.forget_observer(11);
        let first_state_at = task.park.tick().wrapping_add(2);
        task.hold_capsule_updates(11, 1004, first_state_at);
        task.handle(Command::Resync { character_id: 11 });
        task.handle(Command::Observe { character_id: 11, ship_id: 1004, first_state_at: Some(first_state_at) });
        assert!(recorder.take(11).is_empty(), "a resync cannot overtake the terminal frame");
        task.tick();
        assert!(recorder.take(11).is_empty(), "the old client park gets a full frame to play the loss");
        task.tick();
        assert_eq!(names(&recorder.take(11)), vec!["SetState"]);
        Ok(())
    }

    /// A jetcan for the system tests: owned by pilot 11 of corporation 5.
    fn can(item: u64, position: Vector) -> (Ball, Debris) {
        use crate::space::{loss::DebrisType, wire::DebrisSlim};
        let slim = DebrisSlim { item_id: item, type_id: 23, owner_id: 11, corporation_id: Some(5), loot_rights: Some(vec![Some(11)]), wreck: None };
        let state = ContainerState { kind: crucysian_storage::space_cargo::ContainerKind::Jetcan, owner: 11, corporation: 5, abandoned: false, expires: i64::MAX, timer: 0 };
        debris(DebrisType { type_id: 23, radius: 14.0 }, Debris { slim, container: Some(state) }, position)
    }

    /// Design B.6: a jettisoned can reaches its bubble's pilots only, as AddBalls
    /// then the jettison effect on the ship, with a plain-number shield; the
    /// system takes no more than its budget (R2).
    #[test]
    fn a_jettisoned_can_reaches_its_bubble_with_the_effect_up_to_the_budget() {
        let (mut task, recorder, _) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        pilot(&mut task, 1002, 12, position);
        let far = near_gate(&task, [0.0, -3.0e9, 0.0]);
        pilot(&mut task, 1003, 13, far);
        task.send_pending_states();
        recorder.clear();
        let JettisonSite::At(at) = task.jettison_site(1001) else { panic!("a site at the ship") };
        assert_eq!(task.jettison_site(4242), JettisonSite::NotHere);
        task.handle(Command::Jettisoned { ship_id: 1001, debris: Box::new(can(2001, at)) });
        let expected = vec![("AddBalls".to_string(), vec![2001]), ("OnSpecialFX".to_string(), vec![1001])];
        assert_eq!(recorder.take(11), expected);
        assert_eq!(recorder.take(12), expected);
        assert!(recorder.take(13).is_empty());
        assert_eq!(task.view(2001).and_then(|view| view.damage), Some(wire::ShipDamage::unshielded()));
        // The test system holds eight containers: the eighth fills it.
        for item in 2002..2009 {
            task.jettisoned(1001, can(item, at));
        }
        assert_eq!(task.jettison_site(1001), JettisonSite::Full);
        assert!(task.remove_debris(2001));
        assert!(matches!(task.jettison_site(1001), JettisonSite::At(_)));
    }

    /// A player wreck for the system tests: pilot 11's (corporation 5), still loaded.
    fn wreck(item: u64, position: Vector) -> (Ball, Debris) {
        use crate::space::{loss::DebrisType, wire::{DebrisSlim, WreckSlim}};
        let slim = DebrisSlim { item_id: item, type_id: 26468, owner_id: 11, corporation_id: Some(5), loot_rights: Some(vec![Some(11)]),
            wreck: Some(WreckSlim { launcher_id: Some(1), empty: false }) };
        let state = ContainerState { kind: crucysian_storage::space_cargo::ContainerKind::Wreck, owner: 11, corporation: 5, abandoned: false, expires: i64::MAX, timer: 0 };
        debris(DebrisType { type_id: 26468, radius: 14.0 }, Debris { slim, container: Some(state) }, position)
    }
    fn custody(container: u64, kind: crucysian_storage::space_cargo::ContainerKind, emptied: bool, destroyed: bool,
        permit: crucysian_storage::space_cargo::LootPermit) -> crucysian_storage::item_moves::SpaceCustody
    {
        crucysian_storage::item_moves::SpaceCustody { container, kind, permit: Some(permit), emptied, expires_sim: None, destroyed }
    }

    /// Design C.2: a jetcan a take left empty implodes for its bubble only
    /// (TerminalExplosion, then RemoveBalls); a wreck left empty stays and tells its
    /// bubble `isEmpty` through OnSlimItemChange, once.
    #[test]
    fn an_emptied_can_implodes_and_an_emptied_wreck_says_so_to_its_bubble_only() {
        use crucysian_storage::space_cargo::{ContainerKind, LootPermit};
        let (mut task, recorder, _) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        pilot(&mut task, 1002, 12, position);
        let far = near_gate(&task, [0.0, -3.0e9, 0.0]);
        pilot(&mut task, 1003, 13, far);
        task.insert_debris(can(2001, position)).unwrap();
        task.insert_debris(wreck(2002, position)).unwrap();
        task.route_bubbles(Vec::new());
        task.send_pending_states();
        recorder.clear();
        let changes = vec![custody(2001, ContainerKind::Jetcan, false, true, LootPermit::Abandoned)];
        task.handle(Command::Custody { ship_id: 1002, character: 12, changes });
        let imploded = vec![("TerminalExplosion".to_string(), vec![2001]), ("RemoveBalls".to_string(), vec![2001])];
        assert_eq!(recorder.take(11), imploded);
        assert_eq!(recorder.take(12), imploded);
        assert!(recorder.take(13).is_empty());
        assert!(!task.debris.contains_key(&2001));
        let emptied = || vec![custody(2002, ContainerKind::Wreck, true, false, LootPermit::Own)];
        task.handle(Command::Custody { ship_id: 1001, character: 11, changes: emptied() });
        let changed = vec![("OnSlimItemChange".to_string(), vec![2002])];
        assert_eq!(recorder.take(11), changed);
        assert_eq!(recorder.take(12), changed);
        assert!(recorder.take(13).is_empty());
        assert!(task.debris[&2002].slim.wreck.as_ref().is_some_and(|wreck| wreck.empty));
        task.handle(Command::Custody { ship_id: 1001, character: 11, changes: emptied() });
        assert!(recorder.take(11).is_empty(), "an empty wreck says so once");
    }

    /// Design C.4-C.5: abandoning adds None to `lootRights` and tells the bubble;
    /// the loot-right check then has no theft. Empty wreck rights depend on
    /// who won the kill. An unknown container has no exception.
    #[test]
    fn abandoning_frees_a_container_and_the_loot_right_check_follows_it() {
        let (mut task, recorder, _) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        pilot(&mut task, 1002, 12, position);
        task.insert_debris(can(2001, position)).unwrap();
        let transient = crucysian_domain::ids::next_transient_id().unwrap();
        let mut npc_wreck = wreck(transient as u64, position);
        npc_wreck.1.container = None;
        npc_wreck.1.slim.wreck.as_mut().unwrap().empty = true;
        task.insert_debris(npc_wreck).unwrap();
        let unowned = crucysian_domain::ids::next_transient_id().unwrap() as u64;
        let mut stray = wreck(unowned, position);
        stray.1.container = None;
        stray.1.slim.wreck.as_mut().unwrap().empty = true;
        stray.1.slim.owner_id = OWNER_SYSTEM;
        stray.1.slim.corporation_id = None;
        stray.1.slim.loot_rights = Some(Vec::new());
        task.insert_debris(stray).unwrap();
        task.route_bubbles(Vec::new());
        task.send_pending_states();
        recorder.clear();
        let right = |task: &mut SystemTask, character, container| {
            let (reply, mut done) = oneshot::channel();
            task.handle(Command::LootRight { character, corporation: 1_000_044, container, reply });
            done.try_recv().unwrap()
        };
        assert!(right(&mut task, 11, 2001), "the owner's own");
        assert!(!right(&mut task, 12, 2001), "a stranger's take is a theft");
        assert!(right(&mut task, 11, transient as u64), "the killer keeps rights to an empty wreck");
        assert!(!right(&mut task, 12, transient as u64), "a stranger cannot tractor the killer's wreck");
        assert!(right(&mut task, 12, unowned), "no pilot won this wreck");
        assert!(!right(&mut task, 12, 9_999));
        task.handle(Command::Abandoned { containers: vec![2001] });
        assert_eq!(recorder.take(12), vec![("OnSlimItemChange".to_string(), vec![2001])]);
        assert_eq!(task.debris[&2001].slim.loot_rights, Some(vec![Some(11), None]));
        assert!(right(&mut task, 12, 2001));
        task.handle(Command::Abandoned { containers: vec![2001] });
        assert!(recorder.take(12).is_empty(), "already abandoned");
    }

    /// Design C.1, C.6: reach is the ship's surface to the container's within loot
    /// range; an NPC wreck in range answers with its facts (it has no item), and
    /// what is not debris here is storage's to resolve.
    #[test]
    fn reach_finds_containers_in_loot_range_and_npc_wrecks_by_their_facts() {
        let (mut task, _, _) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        let far = [position[0] + 50_000.0, position[1], position[2]];
        task.insert_debris(can(2001, position)).unwrap();
        task.insert_debris(can(2002, far)).unwrap();
        let transient = crucysian_domain::ids::next_transient_id().unwrap() as u64;
        let mut npc_wreck = wreck(transient, position);
        npc_wreck.1.container = None;
        task.insert_debris(npc_wreck).unwrap();
        assert_eq!(task.reach(1001, [2001, 0]), [Reach::InRange, Reach::NotInSpace]);
        assert!(matches!(task.reach(1001, [2002, 9_999]), [Reach::TooFar(distance), Reach::NotInSpace] if distance > containers::CARGO_TRANSFER_RANGE));
        assert_eq!(task.reach(1001, [transient, 0])[0], Reach::Transient { type_id: 26468, owner: 11 });
    }

    /// Root decision 4: a theft gives the owner and its player corporation directed
    /// entries against the thief, no global flag, no sentry, and nothing at all in
    /// zero-sec.
    #[test]
    fn a_theft_is_directed_wakes_no_sentry_and_is_free_in_zero_sec() {
        use super::entities::Kind;
        use crucysian_storage::space_cargo::{ContainerKind, LootPermit};
        let theft = LootPermit::Theft { owner: 11, corporation: Some(98_000_001) };
        for (security, expected) in [(0.8, vec![Some(11), Some(98_000_001)]), (0.0, Vec::new())] {
            let (mut task, _) = system();
            Arc::get_mut(&mut task.statics).unwrap().rows.security = security;
            let at = near_gate(&task, BESIDE_GATE);
            let gun = task.add_entity(fixture_entity(3740, true), Kind::Sentry, at, None, None).unwrap();
            pilot(&mut task, 1001, 1, [at[0], at[1], at[2] + 10_000.0]);
            task.route_bubbles(Vec::new());
            task.handle(Command::Custody { ship_id: 1001, character: 1, changes: vec![custody(2001, ContainerKind::Jetcan, false, false, theft)] });
            let (reply, mut live) = oneshot::channel();
            task.handle(Command::ReadAggression { ship_id: 1001, character: 1, reply });
            let victims: Vec<_> = live.try_recv().unwrap().unwrap().iter().map(|row| row.victim).collect();
            assert_eq!(victims, expected, "security {security}");
            assert_eq!(task.criminal_seconds(1001), None);
            after(&mut task, Duration::from_secs(1));
            assert!(task.combat.seats[&gun].locks.is_empty());
        }
    }

    /// Design D.2, D.5: a spawn shows what still stands and sends what expired
    /// unseen straight to retirement; at its expiry a container answers reach as
    /// retiring while a writer job destroys it, a failed job is tried again with
    /// the same time, and once gone a jetcan implodes and a wreck leaves plainly.
    #[test]
    fn containers_retire_at_their_expiry_off_the_tick_and_leave_their_bubble() {
        let gate = statics().gates[&GATE].position;
        let position = [gate[0], gate[1] + 5_000.0, gate[2]];
        let with_expiry = |(ball, mut debris): (Ball, Debris), expires: i64| {
            debris.container.as_mut().unwrap().expires = expires;
            (ball, debris)
        };
        let now = SimulationClock::new(1).unwrap().now().unwrap();
        let soon = now + 10 * 10_000_000;
        let spawned = vec![with_expiry(can(2001, position), 1), with_expiry(can(2002, position), soon), with_expiry(wreck(2003, position), soon)];
        let (mut task, recorder, jobs) = system_with_debris(spawned);
        assert!(!task.debris.contains_key(&2001) && task.park.ball(2001).is_none(), "expired unseen");
        pilot(&mut task, 1001, 11, position);
        task.send_pending_states();
        assert_eq!(jobs.2.lock().unwrap().drain(..).collect::<Vec<_>>(), [(2001, 1, None)]);
        recorder.clear();
        after(&mut task, Duration::from_secs(11));
        let mut due = jobs.2.lock().unwrap().drain(..).collect::<Vec<_>>();
        due.sort_unstable();
        assert_eq!(due, [(2002, soon, None), (2003, soon, None)]);
        assert_eq!(task.reach(1001, [2002, 2003]), [Reach::Retiring { jetcan: true, type_id: 23 }, Reach::Retiring { jetcan: false, type_id: 26468 }]);
        task.handle(Command::RetireFailed { container: 2003 });
        after(&mut task, Duration::from_secs(2));
        assert_eq!(jobs.2.lock().unwrap().drain(..).collect::<Vec<_>>(), [(2003, soon, None)], "the same retirement again");
        assert!(recorder.take(11).is_empty(), "nothing leaves before storage says so");
        task.handle(Command::ContainerGone { container: 2002 });
        assert_eq!(recorder.take(11), vec![("TerminalExplosion".to_string(), vec![2002]), ("RemoveBalls".to_string(), vec![2002])]);
        task.handle(Command::ContainerGone { container: 2003 });
        assert_eq!(recorder.take(11), vec![("RemoveBalls".to_string(), vec![2003])]);
        assert!(!task.retirements.contains_key(&2003) && !task.debris.contains_key(&2003));
        task.handle(Command::ContainerGone { container: 2001 });
        assert!(recorder.take(11).is_empty() && task.retirements.is_empty());
    }

    /// Design D.5: an emptied wreck's shortened expiry replaces its timer.
    #[test]
    fn an_emptied_wreck_retires_at_its_shortened_expiry() {
        use crucysian_storage::space_cargo::{ContainerKind, LootPermit};
        let (mut task, _, jobs) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        task.insert_debris(wreck(2003, position)).unwrap();
        let shortened = task.now.0 + 5 * 10_000_000;
        let mut change = custody(2003, ContainerKind::Wreck, true, false, LootPermit::Own);
        change.expires_sim = Some(shortened);
        task.handle(Command::Custody { ship_id: 1001, character: 11, changes: vec![change] });
        after(&mut task, Duration::from_secs(6));
        assert_eq!(jobs.2.lock().unwrap().drain(..).collect::<Vec<_>>(), [(2003, shortened, None)]);
    }

    #[test]
    fn grid_cleanup_explodes_only_local_wrecks_and_waits_for_storage() {
        let (mut task, recorder, jobs) = system_with_jobs();
        let position = near_gate(&task, [0.0, 5_000.0, 0.0]);
        pilot(&mut task, 1001, 11, position);
        task.insert_debris(can(2001, position)).unwrap();
        task.insert_debris(wreck(2002, position)).unwrap();
        let (ball, mut transient) = wreck(2003, position);
        transient.container = None;
        task.insert_debris((ball, transient)).unwrap();
        task.transient_wrecks.insert((task.now.0 + law::SECOND, 2003));
        task.insert_debris(wreck(2004, [0.0, -3.0e9, 0.0])).unwrap();
        task.tick();
        recorder.clear();

        assert_eq!(task.clear_wrecks(1001), (1, 1));
        assert_eq!(recorder.take(11), vec![("TerminalExplosion".to_string(), vec![2003]), ("RemoveBalls".to_string(), vec![2003])]);
        assert_eq!(jobs.2.lock().unwrap().drain(..).collect::<Vec<_>>(), [(2002, task.now.0, Some(task.statics.system_id()))]);
        assert!(task.park.ball(2002).is_some());
        assert!(task.transient_wrecks.is_empty());
        task.handle(Command::ContainerGone { container: 2002 });
        assert_eq!(recorder.take(11), vec![("TerminalExplosion".to_string(), vec![2002]), ("RemoveBalls".to_string(), vec![2002])]);
        assert!(task.park.ball(2001).is_some() && task.park.ball(2004).is_some());
    }

    #[test]
    fn pilots_see_their_bubble_and_its_changes_only() {
        let (mut task, sent) = system();
        let (a, b, c) = (near_gate(&task, BESIDE_GATE), near_gate(&task, [6_000.0, 0.0, 0.0]), near_gate(&task, [0.0, -3.0e9, 0.0]));
        pilot(&mut task, 1001, 1, a);
        pilot(&mut task, 1002, 2, b);
        pilot(&mut task, 1003, 3, c);
        task.tick();
        // A's state: the global bodies, B, the gate's scenery and itself; not C.
        let state = sent.take(1);
        assert_eq!(names(&state), ["SetState"]);
        let seen = &state[0].1;
        let billboard = crucysian_domain::ids::gate_billboard_id(GATE as i64).unwrap();
        assert!(seen.contains(&1001) && seen.contains(&1002) && seen.contains(&billboard));
        assert!(seen.contains(&(GATE as i64)) && !seen.contains(&1003));
        let far = sent.take(3);
        assert!(far[0].1.contains(&1003) && !far[0].1.contains(&1001) && !far[0].1.contains(&billboard));
        sent.clear();
        // Movement reaches the ship's bubble only.
        order(&mut task, 1001, Order::Stop);
        assert_eq!(names(&sent.take(1)), ["Stop"]);
        assert_eq!(names(&sent.take(2)), ["Stop"]);
        assert!(sent.take(3).is_empty());
        // A ship arriving through the gate: added, then its arrival and the gate's flash.
        let arriving = near_gate(&task, [0.0, 0.0, 4_000.0]);
        enter(&mut task, 1004, 4, arriving, Some(GATE));
        let arrival = sent.take(2);
        assert_eq!(names(&arrival), ["AddBalls", "OnSpecialFX", "OnSpecialFX"]);
        assert_eq!(arrival[0].1, [1004]);
        assert_eq!((arrival[1].1.clone(), arrival[2].1.clone()), (vec![1004], vec![GATE as i64]));
        assert_eq!(sent.take(1), arrival);
        assert!(sent.take(3).is_empty());
        task.handle(Command::Observe { character_id: 4, ship_id: 1004, first_state_at: None });
        task.send_pending_states();
        let own_arrival = sent.take(4);
        assert_eq!(names(&own_arrival), ["SetState", "OnSpecialFX", "OnSpecialFX"]);
        assert_eq!((own_arrival[1].1.clone(), own_arrival[2].1.clone()), (vec![1004], vec![GATE as i64]));
        task.handle(Command::Resync { character_id: 4 });
        assert_eq!(names(&sent.take(4)), ["SetState"]);
        // Leaving takes it out of everyone's view in that bubble.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Leave { ship_id: 1004, through_gate: None, reply });
        assert!(done.try_recv().unwrap().is_some());
        assert_eq!(sent.take(1), [("RemoveBalls".to_string(), vec![1004])]);
        sent.clear();
        // B warps away: once its ship leaves the bubble, A loses B and B loses A.
        order(&mut task, 1002, Order::WarpTo { to: Place::Ball(BELT), range: 0.0 });
        let start = task.park.bubble_of(1001);
        for _ in 0..60 {
            task.tick();
            if task.park.bubble_of(1002) != start {
                break;
            }
        }
        assert_ne!(task.park.bubble_of(1002), start, "B left the gate's bubble");
        assert!(removed(&sent.take(1)).contains(&1002));
        let gone = removed(&sent.take(2));
        assert!(gone.contains(&1001) && gone.contains(&billboard));
        assert!(sent.take(3).iter().all(|(_, ids)| !ids.contains(&1002)));
    }

    #[test]
    fn dummies_heal_and_god_act_on_seats_in_the_bubble() {
        let (mut task, sent) = system();
        let here = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 1, here);
        task.tick();
        sent.clear();
        let motion = ShipMotion {
            mass: 1_000_000.0,
            max_velocity: 300.0,
            agility: 3.0,
            radius: 40.0,
            shield_recharge_ms: 625_000.0,
            base_warp_speed: 1.0,
            warp_speed_multiplier: 1.0,
        };
        let spec = || DummySpec { type_id: 587, name: "Rifter".into(), motion, profile: crate::space::combat::tests::profile(), wreck: crate::space::loss::DebrisType { type_id: 26468, radius: 14.0 } };
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::SpawnDummies { near: 1001, dummies: vec![spec(), spec(), spec()], reply });
        assert_eq!(done.try_recv().unwrap(), Some(3));
        let added = sent.take(1);
        assert_eq!(names(&added), ["AddBalls"]);
        assert_eq!(added[0].1.len(), 3);
        for dummy in &added[0].1 {
            assert!(crucysian_domain::ids::SPACE_TRANSIENT.contains(dummy));
            let p = task.park.ball(*dummy).unwrap().position;
            let d = ((p[0] - here[0]).powi(2) + (p[1] - here[1]).powi(2) + (p[2] - here[2]).powi(2)).sqrt();
            assert!(DUMMY_DISTANCE.contains(&d), "{d}");
        }
        // Not near a ship of this system: nothing placed.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::SpawnDummies { near: 9, dummies: vec![spec()], reply });
        assert_eq!(done.try_recv().unwrap(), None);
        // /god toggles; /heal tells the pilot's godma and the bubble.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::God { ship_id: 1001, reply });
        assert_eq!(done.try_recv().unwrap(), Some(true));
        assert!(task.combat.seats[&1001].god);
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Heal { ship_id: 1001, reply });
        assert!(done.try_recv().unwrap());
        assert_eq!(names(&sent.take(1)), ["OnModuleAttributeChanges", "OnDamageStateChange"]);
        // A leaving ship's seat goes with it.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Leave { ship_id: 1001, through_gate: None, reply });
        assert!(done.try_recv().unwrap().is_some());
        assert!(!task.combat.seats.contains_key(&1001));
    }

    #[test]
    fn docking_rechecks_the_live_park_and_releases_an_abandoned_capture() {
        let (mut task, _) = system();
        let station = task.statics.stations.values().next().unwrap().row.clone();
        let mut close = station.position;
        close[1] += station.radius + 600.;
        pilot(&mut task, 1001, 1, close);
        let (reply, mut done) = oneshot::channel();
        let requested_at = task.now.0;
        task.handle(Command::CheckDock { ship_id: 1001, station: station.id, requested_at, reply });
        assert_eq!(done.try_recv().unwrap(), Ok(None));
        task.ships.get_mut(&1001).unwrap().warp_finished_at = Some(requested_at - WARP_VISUAL_POLL - 10_000);
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::CheckDock { ship_id: 1001, station: station.id, requested_at, reply });
        assert!(matches!(done.try_recv().unwrap(), Ok(Some(_))));
        task.now = SimTime100ns(requested_at + WARP_VISUAL_POLL);
        assert!(task.warp_visual_delay(&task.ships[&1001], requested_at).is_none());
        assert!(task.warp_visual_delay(&task.ships[&1001], requested_at + WARP_ARRIVAL_WINDOW).is_none());
        // A different owner command can arrive between preview and capture.
        let fitting = task.pause_fitting(1001).unwrap();
        assert!(matches!(
            task.pause_departure(1001, Some(station.id)), Err(DepartureRefusal::Busy)
        ));
        task.finish_fitting(1001, fitting.sequence, false, None);
        let (reply, gone) = oneshot::channel();
        drop(gone);
        task.handle(Command::PauseDeparture { ship_id: 1001, station: Some(station.id), reply });
        assert!(task.ships[&1001].fitting.is_none());
        assert_eq!(task.check_dock(1001, station.id), Ok(()));
        let away = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1002, 2, away);
        assert!(matches!(task.check_dock(1002, station.id), Err(DepartureRefusal::TooFar(_))));
        order(&mut task, 1002, Order::WarpTo { to: Place::Ball(station.id as i64), range: 0.0 });
        for _ in 0..30 {
            if task.park.in_warp(1002) { break; }
            task.tick();
        }
        assert_eq!(task.check_dock(1002, station.id), Err(DepartureRefusal::InWarp));
        assert!(matches!(
            task.pause_departure(1002, Some(station.id)), Err(DepartureRefusal::InWarp)
        ));
        assert!(task.ships[&1002].fitting.is_none());
    }

    #[test]
    fn a_jump_needs_reach_and_no_warp_and_freezes_orders_until_cancelled() {
        let (mut task, sent) = system();
        let (a, b, c) = (near_gate(&task, BESIDE_GATE), near_gate(&task, [6_000.0, 0.0, 0.0]), near_gate(&task, [0.0, -3.0e9, 0.0]));
        pilot(&mut task, 1001, 1, a);
        pilot(&mut task, 1002, 2, b);
        pilot(&mut task, 1003, 3, c);
        task.tick();
        sent.clear();
        match begin_jump(&mut task, 1003) {
            Err(JumpRefusal::TooFar(distance)) => assert!(distance > 2.9e9),
            other => panic!("far ship jumped: {:?}", other.map(|e| e.slim.item_id)),
        }
        let carried = begin_jump(&mut task, 1001).unwrap();
        assert_eq!(carried.slim.item_id, 1001);
        // Nothing is shown until the jump commits.
        assert!(sent.take(1).is_empty() && sent.take(2).is_empty());
        assert!(matches!(begin_jump(&mut task, 1001), Err(JumpRefusal::Jumping)));
        // A jumping ship takes no orders until the jump is called off.
        order(&mut task, 1001, Order::Stop);
        assert!(sent.take(1).is_empty());
        task.handle(Command::CancelJump { ship_id: 1001 });
        order(&mut task, 1001, Order::Stop);
        assert_eq!(names(&sent.take(1)), ["Stop"]);
        // In warp proper, no jump.
        order(&mut task, 1002, Order::WarpTo { to: Place::Ball(BELT), range: 0.0 });
        for _ in 0..30 {
            if task.park.in_warp(1002) {
                break;
            }
            task.tick();
        }
        assert!(task.park.in_warp(1002));
        assert!(matches!(begin_jump(&mut task, 1002), Err(JumpRefusal::InWarp)));
        // Once committed, the ship leaves through the gate: the other pilots in its
        // bubble see it go, then lose it; its own pilot (already on its way to the
        // other system) and the far pilot are sent nothing.
        begin_jump(&mut task, 1001).unwrap();
        sent.clear();
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Leave { ship_id: 1001, through_gate: Some(GATE), reply });
        assert!(done.try_recv().unwrap().is_some());
        let out = ("OnSpecialFX".to_string(), vec![1001, GATE as i64]);
        assert!(sent.take(1).is_empty());
        assert_eq!(sent.take(2), [out, ("RemoveBalls".to_string(), vec![1001])]);
        assert!(sent.take(3).is_empty());
        // The carried ship arrives stopped where it is put, otherwise the same.
        let there = carried.arrived_at([1.0, 2.0, 3.0]);
        assert_eq!((there.ball.position, there.ball.velocity, there.ball.mass), ([1.0, 2.0, 3.0], [0.0; 3], 1_200_000.0));
        assert!(matches!(there.ball.mode, crucysian_simulation::destiny::Mode::Stop));
    }

    #[test]
    fn gm_transfer_while_aligning_stops_the_tunnel_before_changing_systems() {
        let (mut task, sent) = system();
        let position = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, position);
        task.send_pending_states();
        order(&mut task, 1001, Order::WarpTo { to: Place::Ball(BELT), range: 0.0 });
        assert!(task.ships[&1001].warp_issued && !task.park.in_warp(1001));
        sent.clear();
        let requested = task.now.0;
        assert!(matches!(task.begin_jump(1001, None, requested), Err(JumpRefusal::Settling(_))));
        assert!(names(&sent.take(11)).contains(&"Stop"));
        assert!(!task.ships[&1001].jumping);
        assert!(!task.ships[&1001].warp_issued);
        assert!(matches!(task.park.ball(1001).unwrap().mode, crucysian_simulation::destiny::Mode::Stop));
        task.now = SimTime100ns(requested + WARP_VISUAL_POLL);
        assert!(task.begin_jump(1001, None, requested).is_ok());
    }

    #[test]
    fn jumping_just_after_client_warp_waits_from_the_request_even_if_the_server_arrived_earlier() {
        let (mut task, _) = system();
        let gate = task.statics.gates[&GATE];
        let position = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, position);
        let requested_at = task.now.0;
        task.ships.get_mut(&1001).unwrap().warp_finished_at = Some(requested_at - WARP_VISUAL_POLL - 10_000);
        assert!(matches!(task.begin_jump(1001, Some(&gate), requested_at), Err(JumpRefusal::Settling(_))));
        task.now = SimTime100ns(requested_at + WARP_VISUAL_POLL);
        assert!(task.begin_jump(1001, Some(&gate), requested_at).is_ok());
    }
    fn lock(task: &mut SystemTask, ship: u64, target: i64) -> Result<LockStart, TargetRefusal> {
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Lock { ship_id: ship, target, reply });
        done.try_recv().unwrap()
    }
    fn targets(task: &mut SystemTask, ship: u64, targeters: bool) -> Vec<i64> {
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Targets { ship_id: ship, targeters, reply });
        done.try_recv().unwrap()
    }
    /// Run the clock past `wait` and every timer then due.
    fn after(task: &mut SystemTask, wait: Duration) {
        task.now = SimTime100ns(task.now.0 + i64::try_from(wait.as_micros()).unwrap() * 10 + 10_000);
        task.run_due();
        task.flush();
    }

    #[test]
    fn a_lock_answers_when_its_timer_is_due_and_tells_the_target() {
        let (mut task, sent) = system();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 1, at);
        let at = near_gate(&task, [7_000.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        let at = near_gate(&task, [0.0, -3.0e9, 0.0]);
        pilot(&mut task, 1003, 3, at);
        task.tick();
        sent.clear();
        // Refused at once: itself, a belt, a ship it cannot see.
        assert!(matches!(lock(&mut task, 1001, 1001), Err(TargetRefusal::SelfTarget)));
        assert!(matches!(lock(&mut task, 1001, BELT), Err(TargetRefusal::Celestial(_))));
        assert!(matches!(lock(&mut task, 1001, 1003), Err(TargetRefusal::CantValidate)));
        // Held for the client's lock time (scanResolution 660 on signature 35).
        let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, 1001, 1002) else { panic!("lock not held") };
        let ms = lock_time_ms(660.0, 35.0).unwrap();
        assert_eq!(wait, Duration::from_secs_f64(ms / 1000.0));
        assert!(done.try_recv().is_err());
        assert!(targets(&mut task, 1002, true).is_empty(), "a pending lock is not a targeter");
        assert!(matches!(lock(&mut task, 1001, 1002), Err(TargetRefusal::Duplicate)));
        after(&mut task, wait);
        assert_eq!(done.try_recv().unwrap(), Ok(vec![1002]));
        assert_eq!(names(&sent.take(2)), ["OnTarget"]);
        assert!(sent.take(1).is_empty() && sent.take(3).is_empty());
        assert_eq!((targets(&mut task, 1001, false), targets(&mut task, 1002, true)), (vec![1002], vec![1001]));
        // Locked already: answered at once.
        assert!(matches!(lock(&mut task, 1001, 1002), Ok(LockStart::Locked(ids)) if ids == [1002]));
        // RemoveTarget: `lost` to the locker, `otherlost` to the target.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Unlock { ship_id: 1001, target: Some(1002), reply });
        done.try_recv().unwrap();
        assert_eq!((names(&sent.take(1)), names(&sent.take(2))), (vec!["OnTarget"], vec!["OnTarget"]));
        assert!(targets(&mut task, 1001, false).is_empty() && targets(&mut task, 1002, true).is_empty());
    }

    #[test]
    fn locks_end_when_the_target_leaves_or_the_locker_warps() {
        let (mut task, sent) = system();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 1, at);
        let at = near_gate(&task, [7_000.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        let at = near_gate(&task, [4_000.0, 0.0, 0.0]);
        pilot(&mut task, 1004, 4, at);
        task.tick();
        // A pending lock fails when its target leaves.
        let Ok(LockStart::Held { mut done, .. }) = lock(&mut task, 1001, 1002) else { panic!("lock not held") };
        let (reply, mut left) = oneshot::channel();
        task.handle(Command::Leave { ship_id: 1002, through_gate: None, reply });
        assert!(left.try_recv().unwrap().is_some());
        assert_eq!(done.try_recv().unwrap(), Err(TargetRefusal::CantValidate));
        // A warp drops every lock: `clear` to the pilot, `otherlost` to its target.
        let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, 1001, 1004) else { panic!("lock not held") };
        after(&mut task, wait);
        assert!(done.try_recv().unwrap().is_ok());
        sent.clear();
        order(&mut task, 1001, Order::WarpTo { to: Place::Ball(BELT), range: 0.0 });
        assert_eq!(names(&sent.take(1)), ["SetSpeedFraction", "WarpTo", "OnSpecialFX", "OnTarget"]);
        assert!(names(&sent.take(4)).ends_with(&["OnTarget"]));
        assert!(targets(&mut task, 1004, true).is_empty());
    }

    /// A ship with two shield boosters (a bank of 3841 in high... any rack: the
    /// task only reads the profile) and an armor repairer, each with its numbers.
    fn module_profile() -> Arc<CombatProfile> {
        use crate::dogma_service::{EnvironmentItem, activation::{ActivationPolicy, EffectProgram, Event}};
        use crate::space::combat::profile::{ModuleEffect, ModuleProfile};
        let program = |effect: u32, name: &[u8], at_start: Vec<Event>, at_end: Vec<Event>| {
            Arc::new(EffectProgram {
                effect,
                name: name.into(),
                policy: ActivationPolicy { category: 1, guid: Some(b"effects.ShieldBoosting".as_slice().into()), duration: Some(73), discharge: Some(6), ..ActivationPolicy::default() },
                modifiers: Arc::new([]),
                at_start,
                at_end,
            })
        };
        let booster = program(4, b"shieldBoosting", vec![Event::Increment { env: EnvironmentItem::Ship, attribute: 264, by: 68 }], vec![]);
        let repairer = program(27, b"armorRepair", vec![], vec![Event::Decrement { env: EnvironmentItem::Ship, attribute: 266, by: 84 }]);
        let module = |item: u64, type_id: u32, flag: u32, program: &Arc<EffectProgram>, need: f64, values: Vec<(u32, f64)>| {
            (item, ModuleProfile {
                heat: Default::default(),
                item,
                type_id,
                flag,
                online: true,
                effect: Some(ModuleEffect {
                    effect: program.effect,
                    name: program.name.clone(),
                    program: Some(Arc::clone(program)),
                    duration_ms: 3_000.0,
                    capacitor_need: need,
                    range: 0.0,
                    falloff: 0.0,
                    tracking: 0.0,
                    reactivation_delay_ms: 0.0,
                    disallow_early_deactivation: false,
                    single_cycle: false,
                    empire_banned: false,
                    targeting_delay_ms: 0.0,
                    optimal_signature_radius: 0.0,
                    charge_rate: 1.0,
                    intrinsic_damage: None,
                    mining: None,
                    values,
                }),
                charge: None,
                ready_at: None,
            })
        };
        let mut profile = (*crate::space::combat::tests::profile()).clone();
        profile.modules = [
            module(9001, 3841, 19, &booster, 40.0, vec![(68, 60.0)]),
            module(9002, 3841, 20, &booster, 40.0, vec![(68, 60.0)]),
            module(9003, 3530, 11, &repairer, 30.0, vec![(84, 80.0)]),
        ]
        .into_iter()
        .collect();
        Arc::new(profile)
    }

    fn fixture_entity(type_id: u32, sentry: bool) -> Arc<crate::space::npc::NpcType> {
        use crate::dogma_service::activation::{ActivationPolicy, EffectProgram, Event};
        use crate::space::combat::profile::ChargeProfile;
        let mut profile = (*module_profile()).clone();
        let mut turret = profile.modules.remove(&9001).unwrap();
        let effect = turret.effect.as_mut().unwrap();
        effect.effect = 10;
        effect.name = b"targetAttack".as_slice().into();
        effect.capacitor_need = 0.0;
        effect.range = 150_000.0;
        effect.falloff = 1.0;
        effect.tracking = 10_000.0;
        effect.optimal_signature_radius = 40.0;
        effect.values = vec![(64, 1.0)];
        effect.program = Some(Arc::new(EffectProgram {
            effect: 10, name: effect.name.clone(),
            policy: ActivationPolicy { category: 2, guid: Some(b"effects.Laser".as_slice().into()), offensive: true, range: Some(54), ..Default::default() },
            modifiers: Arc::new([]), at_start: vec![Event::Attack { multiplier: 64 }], at_end: Vec::new(),
        }));
        turret.charge = Some(ChargeProfile { item: 0, type_id, quantity: 1, capacitor_bonus: 0.0, damage: [20.0, 0.0, 0.0, 0.0], mining_specialty: None, crystal: None, missile: None });
        turret.type_id = type_id;
        profile.modules = BTreeMap::from([(10, turret)]);
        profile.hull.max_target_range = 150_000.0;
        Arc::new(crate::space::npc::NpcType {
            id: type_id, group: if sentry { 99 } else { 301 }, name: "NPC fixture".into(), owner: Some(1_000_125),
            pirate: false, faction: None, tier: 0, asteroid: false, radius: 40.0, mass: 100_000.0,
            agility: 1.0, speed: 500.0, cruise: 1.0, chase: 0.0, orbit: 5_000.0, acquire: 50_000.0, profile,
            wreck: super::super::loss::DebrisType { type_id: 26468, radius: 10.0 }, stationary: sentry,
            chances: BTreeMap::new(), loot: Default::default(),
            bounty_minor: 1_100_000, scan_chance: 0.0, detection: 0.0, faction_loss: 0.0,
        })
    }

    #[test]
    fn an_empty_pirate_wreck_keeps_the_killers_loot_rights_and_tractor_access() {
        let (mut task, _) = system();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, at);
        let corporation = task.ships[&1001].slim.corporation_id;
        let pirate = fixture_entity(24225, false);
        task.npc_wreck(2001, at, &pirate, 1_000_135, losses::Cause::Combat(1001));
        let (&ball, wreck) = task.debris.iter().next().unwrap();
        assert!(wreck.container.is_none());
        assert!(wreck.slim.wreck.as_ref().unwrap().empty);
        assert_eq!(wreck.slim.owner_id, 11);
        assert_eq!(wreck.slim.corporation_id, Some(corporation));
        assert_eq!(wreck.slim.loot_rights, Some(crate::space::loss::loot_rights(11, Some(corporation), false)));
        assert!(task.loot_right(11, corporation, ball as u64));
        assert!(!task.loot_right(12, 98_000_003, ball as u64));
    }

    #[test]
    fn the_final_blow_on_an_entity_records_its_bounty_for_the_shooters_pilot() -> Result<()> {
        let (mut task, _, jobs) = system_with_jobs();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, at);
        let point = near_gate(&task, [3_000.0, 0.0, 0.0]);
        let npc = task.add_entity(fixture_entity(24225, false), entities::Kind::Gm, point, None, None).unwrap();
        let other = task.add_entity(fixture_entity(24225, false), entities::Kind::Gm, point, None, None).unwrap();
        task.apply_combat_damage(npc, [1.0e9; 4], shot(1001))?;
        // An entity's own shot earns nobody a bounty.
        task.apply_combat_damage(other, [1.0e9; 4], shot(other))?;
        let kills = jobs.3.lock().unwrap().clone();
        let paid = kills.iter().map(|k| (k.character_id, k.type_id, k.amount_minor)).collect::<Vec<_>>();
        assert_eq!(paid, [(11, 24225, 1_100_000)]);
        assert_eq!(kills[0].solar_system_id, task.statics.system_id());
        Ok(())
    }

    #[test]
    fn a_killed_rats_loot_is_published_only_after_commit_and_needs_no_first_open_write() -> Result<()> {
        use crate::space::loss::{DebrisType, debris_slim};
        use crucysian_storage::{combat::LossDebris, space_cargo::{ContainerKind, SpaceContainer}};
        let (mut task, recorder, jobs) = system_with_jobs();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, at);
        let ty = |task: &mut SystemTask| {
            let mut ty = Arc::into_inner(fixture_entity(24225, false)).unwrap();
            ty.loot = crate::space::loot::Loot::certain(215, 40);
            task.add_entity(Arc::new(ty), entities::Kind::Gm, at, None, None).unwrap()
        };
        let (rat, other) = (ty(&mut task), ty(&mut task));
        task.apply_combat_damage(rat, [1.0e9; 4], shot(1001))?;
        // One no pilot killed holds nothing.
        task.apply_combat_damage(other, [1.0e9; 4], shot(other))?;
        task.flush();
        let wreck = crucysian_domain::ids::ITEMS.start as u64 + 77;
        assert_eq!(task.debris.len(), 1, "only the transient empty wreck");
        task.retry_events();
        let (_, event, done) = jobs.10.lock().unwrap().held.pop().unwrap();
        let SpaceEvent::Wreck(input) = event.as_ref() else { panic!() };
        assert_eq!(input.loot, [(215, 40)]);
        assert_eq!(input.expires_sim - input.created_sim, 7_200 * 10_000_000);
        let container = SpaceContainer {
            item_id: wreck, type_id: input.type_id, kind: ContainerKind::Wreck, owner: input.owner,
            owner_corporation: input.owner_corporation, launcher: input.launcher, abandoned: false,
            emptied: false, created_sim: input.created_sim, expires_sim: input.expires_sim,
        };
        let slim = debris_slim(&LossDebris { container, empty: false });
        let state = Debris { slim, container: Some(ContainerState::standing(&container)) };
        let standing = debris(DebrisType { type_id: input.type_id, radius: 14.0 }, state, input.position);
        assert!(done.send(EventAck::Wreck(Box::new(standing))).is_ok());
        task.handle(Command::EventCommitted { character: 11 });
        assert_eq!(task.debris.len(), 2);
        let slim = &task.debris[&id(wreck)].slim;
        assert_eq!((slim.owner_id, slim.wreck.as_ref().unwrap().empty), (11, false));
        assert!(task.loot_right(11, 5, wreck) && !task.loot_right(12, 6, wreck));
        recorder.clear();
        for _ in 0..2 {
            assert_eq!(task.reach(1001, [wreck, 0])[0], containers::Reach::InRange);
        }
        assert!(jobs.10.lock().unwrap().held.is_empty());
        assert!(recorder.take(11).is_empty(), "opening a wreck changes nothing a pilot sees");
        // Storage retires it now. The empty one leaves by itself.
        task.now.0 = container.expires_sim;
        task.expire_dummy_wrecks();
        assert_eq!(task.debris.keys().copied().collect::<Vec<_>>(), [id(wreck)]);
        Ok(())
    }

    #[test]
    fn a_rat_repairs_itself_and_only_sometimes_jams() {
        use crate::dogma_service::{EnvironmentItem, activation::{ActivationPolicy, EffectProgram, Event}};
        let (mut task, _) = system();
        let at = near_gate(&task, BESIDE_GATE);
        pilot(&mut task, 1001, 11, at);
        let mut ty = Arc::into_inner(fixture_entity(24225, false)).unwrap();
        let mut profile = ty.profile.clone();
        let mut add = |effect: u32, policy: ActivationPolicy, at_end: Vec<Event>| {
            let mut module = profile.modules[&10].clone();
            module.item = u64::from(effect);
            module.charge = None;
            let own = module.effect.as_mut().unwrap();
            own.effect = effect;
            own.duration_ms = 5_000.0;
            own.values = vec![(631, 50.0), (241, 100.0)];
            own.program = Some(Arc::new(EffectProgram { effect, name: own.name.clone(), policy, modifiers: Arc::new([]), at_start: Vec::new(), at_end }));
            profile.modules.insert(u64::from(effect), module);
        };
        add(2195, ActivationPolicy { category: 1, ..Default::default() }, vec![Event::Decrement { env: EnvironmentItem::Ship, attribute: 266, by: 631 }]);
        add(1871, ActivationPolicy { category: 2, offensive: true, electronic_chance: true, range: Some(54), ..Default::default() }, Vec::new());
        ty.profile = profile;
        ty.chances = BTreeMap::from([(2195, 1.0), (1871, 0.5)]);
        let npc = task.add_entity(Arc::new(ty), entities::Kind::Gm, at, None, None).unwrap();
        task.combat.seats.get_mut(&npc).unwrap().adjust(npc as u64, 266, 120.0, task.now).unwrap();
        task.flush();
        let (mut jammed, mut free) = (0, 0);
        for second in 0..200 {
            after(&mut task, Duration::from_secs(1));
            if second % 5 == 4 && task.combat.seats[&npc].locks.contains_key(&1001) {
                let jamming = !task.combat.seats[&1001].jammers.is_empty();
                *(if jamming { &mut jammed } else { &mut free }) += 1;
            }
        }
        assert!(task.combat.seats[&npc].damage_state(task.now).armor >= 1.0, "its armor is whole again");
        assert!(task.combat.seats[&npc].cycles.values().all(|cycle| cycle.effect != 2195), "and it stops repairing");
        assert!(jammed > 0 && free > 0, "jammed {jammed} of {}", jammed + free);
    }

    #[test]
    fn civilian_turret_fires_and_repeats_with_an_empty_slot() {
        let (mut task, _) = system();
        let mut profile = (*module_profile()).clone();
        let turret = profile.modules.get_mut(&9001).unwrap();
        turret.type_id = 3638;
        let effect = turret.effect.as_mut().unwrap();
        let weapon = fixture_entity(3638, false);
        let fixture = weapon.profile.modules[&10].effect.as_ref().unwrap();
        effect.clone_from(fixture);
        effect.intrinsic_damage = Some([0.0, 0.0, 3.0, 2.0]);
        effect.values = vec![(64, 0.5)];
        fitted_pilot(&mut task, 250.0, 400.0, 0.0);
        task.combat.seats.get_mut(&1001).unwrap().profile = Arc::new(profile);
        let at = near_gate(&task, [100.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        task.tick();
        let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, 1001, 1002) else {
            panic!("lock not held");
        };
        after(&mut task, wait);
        assert!(done.try_recv().unwrap().is_ok());

        let shield = task.combat.seats[&1002].shield(task.now);
        task.activate(1001, 9001, b"targetAttack", Some(1002), 1000).unwrap();
        let after_first = task.combat.seats[&1002].shield(task.now);
        assert!(after_first < shield);
        after(&mut task, Duration::from_secs(3));
        assert!(task.combat.seats[&1002].shield(task.now) < after_first);
        assert!(task.combat.seats[&1001].slots[&9001].charge.is_none());
    }

    #[test]
    fn gm_npcs_lock_fire_without_spending_a_fake_item_and_waves_wait_for_all_deaths() {
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 250.0, 400.0, 0.0);
        let ty = fixture_entity(2370, false);
        task.npc_command(1001, NpcOperation::Waves(vec![vec![Arc::clone(&ty); 2], vec![ty; 3]])).unwrap();
        task.flush();
        let first: Vec<_> = task.entities.by_ball.keys().copied().collect();
        assert_eq!(first.len(), 2);
        for _ in 0..35 {
            task.park.evolve();
            task.route_bubbles(Vec::new());
            after(&mut task, Duration::from_secs(1));
            if first.iter().all(|ball| !task.combat.seats[ball].cycles.is_empty()) { break; }
        }
        assert!(task.combat.seats[&first[0]].locks.contains_key(&1001));
        assert!(task.combat.seats[&first[0]].cycles.values().next().is_some());
        assert!(task.combat.seats[&first[0]].slots.values().next().unwrap().charge.is_some());
        assert!(task.combat.seats[&1001].shield(task.now) < 400.0);
        let notices = sent.take(1);
        assert!(names(&notices).contains(&"OnDamageMessage"));
        assert!(notices.iter().any(|(name, ids)| name == "OnSpecialFX" && ids == &[first[0], 1001]));
        task.begin_loss(first[0], losses::Cause::Other);
        task.flush();
        after(&mut task, Duration::from_secs(11));
        task.flush();
        assert_eq!(task.entities.by_ball.len(), 1);
        task.begin_loss(first[1], losses::Cause::Other);
        task.flush();
        after(&mut task, Duration::from_secs(10));
        task.flush();
        assert_eq!(task.entities.by_ball.len(), 3);
        assert_eq!(task.transient_wrecks.len(), 2);
    }

    #[test]
    fn visible_npc_retarget_stops_the_old_turret_effect() {
        let (mut task, sent) = system();
        let first = near_gate(&task, BESIDE_GATE);
        let second = near_gate(&task, [20_000.0, 0.0, 0.0]);
        let witness = near_gate(&task, [16_000.0, 10_000.0, 0.0]);
        pilot(&mut task, 1001, 1, first);
        pilot(&mut task, 1002, 2, second);
        pilot(&mut task, 1003, 3, witness);
        task.tick();

        let point = near_gate(&task, [5_000.0, 0.0, 0.0]);
        let npc = task.add_entity(fixture_entity(24225, false), entities::Kind::Gm, point, None, None).unwrap();
        task.flush();
        for _ in 0..20 {
            after(&mut task, Duration::from_secs(1));
            if !task.combat.seats[&npc].cycles.is_empty() { break; }
        }
        assert!(sent.take(3).iter().any(|(name, ids)| name == "OnSpecialFX" && ids == &[npc, 1001]));

        // A new attacker draws the NPC's attention while its old target remains
        // in the grid. The witness still holds the original repeating trigger.
        task.note_entity_attacker(npc, 1002);
        task.flush();
        let switching = sent.take(3);
        let stop = switching.iter().position(|(name, ids)| name == "OnSpecialFX" && ids == &[npc, 1001])
            .expect("the NPC stops firing at its former target");
        let orbit = switching.iter().position(|(name, ids)| name == "Orbit" && ids == &[npc])
            .expect("the NPC moves toward its new target");
        assert!(stop < orbit);
        assert!(task.park.ball(1001).is_some());

        for _ in 0..20 {
            after(&mut task, Duration::from_secs(1));
            if !task.combat.seats[&npc].cycles.is_empty() { break; }
        }
        assert!(sent.take(3).iter().any(|(name, ids)| name == "OnSpecialFX" && ids == &[npc, 1002]));
    }

    #[test]
    fn criminal_flag_admits_one_concord_squad_and_hull_loss_ends_engagement() {
        let (mut task, _, _) = policed();
        let squad = law::CONCORD_SQUAD.len();
        let position = near_gate(&task, [2000.0, 0.0, 0.0]);
        pilot(&mut task, 1001, 1, position);
        pilot(&mut task, 1002, 2, position);
        task.offensive_activation(1001, 1002);
        assert_eq!(task.criminal_seconds(1001), Some(900));
        let (reply, mut live) = oneshot::channel();
        task.handle(Command::ReadAggression { ship_id: 1001, character: 1, reply });
        let entries = live.try_recv().unwrap().unwrap();
        assert_eq!(entries.iter().map(|row| row.victim).collect::<Vec<_>>(), [None, Some(2)]);
        let (reply, mut other_pilot) = oneshot::channel();
        task.handle(Command::ReadAggression { ship_id: 1001, character: 2, reply });
        assert_eq!(other_pilot.try_recv().unwrap(), None);
        assert_eq!(task.capture_combat(1001, false).unwrap().aggression.len(), 2);
        task.test_concord(1001).unwrap();
        after(&mut task, Duration::from_secs(5));
        task.flush();
        assert_eq!(task.entities.by_ball.len(), squad);
        assert_eq!(task.concord_target(1), Some(1001));
        task.begin_loss(1001, losses::Cause::Other);
        assert_eq!(task.concord_target(1), None);
        after(&mut task, Duration::from_secs(8));
        assert_eq!(task.entities.by_ball.len(), squad, "no squad follows a dead criminal");
    }

    /// A high-security system and CONCORD's ships, whose guns fire every 5 seconds.
    fn policed() -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
        use crate::space::npc::{CAPTAIN, COMMANDER, OFFICER};
        let (mut task, sent, jobs) = system_with_jobs();
        Arc::get_mut(&mut task.statics).unwrap().rows.security = 0.8;
        let mut catalog = NpcCatalog::default();
        for ty in [OFFICER, CAPTAIN, COMMANDER] {
            let mut ty = fixture_entity(ty, false);
            let ship = Arc::get_mut(&mut ty).unwrap();
            ship.profile.modules.get_mut(&10).unwrap().effect.as_mut().unwrap().duration_ms = 5_000.0;
            ship.profile.hull.scan_resolution = 1_000.0;
            catalog.insert_fixture(ty);
        }
        task.npc_catalog = Arc::new(catalog);
        (task, sent, jobs)
    }
    /// A second passes: the park moves, then the timers run.
    fn second(task: &mut SystemTask) {
        task.park.evolve();
        task.route_bubbles(Vec::new());
        after(task, Duration::from_secs(1));
    }

    #[test]
    fn every_concord_ship_fires_on_a_criminal_who_dies_in_seconds_not_at_once() {
        use crucysian_simulation::destiny::Mode;
        let (mut task, _, _) = policed();
        task.install_gate_security().unwrap();
        let watch: Vec<i64> = task.entities.by_ball.keys().copied().collect();
        assert_eq!(watch.len(), 3);
        for (ship, character, x) in [(1001, 1, 12_000.0), (1002, 2, 13_000.0)] {
            let at = near_gate(&task, [x, 0.0, 0.0]);
            pilot(&mut task, ship, character, at);
        }
        for _ in 0..5 { second(&mut task); }
        assert!(watch.iter().all(|ball| task.combat.seats[ball].locks.is_empty()), "the watch leaves the lawful alone");

        task.offensive_activation(1001, 1002);
        let (mut fired, mut hit, mut killed) = (BTreeSet::new(), None, None);
        for at in 0..60 {
            second(&mut task);
            fired.extend(task.entities.by_ball.keys().copied().filter(|ball| !task.combat.seats[ball].cycles.is_empty()));
            let seat = &task.combat.seats[&1001];
            if hit.is_none() && seat.shield(task.now) < seat.profile.hull.shield_capacity { hit = Some(at); }
            if seat.dying { killed = Some(at); break; }
        }
        let fight = killed.expect("CONCORD destroys the criminal") - hit.expect("CONCORD hits the criminal");
        assert!((12..=25).contains(&fight), "the criminal died in {fight} s");
        assert!(watch.iter().all(|ball| fired.contains(ball)), "the whole watch fires");
        assert!(fired.len() >= watch.len() + law::CONCORD_SQUAD.len(), "so does the response: {}", fired.len());
        let bystander = &task.combat.seats[&1002];
        assert_eq!(bystander.shield(task.now), bystander.profile.hull.shield_capacity);
        for _ in 0..3 { second(&mut task); }
        for ball in watch {
            assert!(matches!(task.park.ball(ball).unwrap().mode, Mode::Orbit { target, .. } if target == id(GATE)));
        }
    }

    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-server concord_fight_timing -- --ignored --nocapture"]
    fn concord_fight_timing() {
        let (mut task, _, _) = policed();
        task.install_gate_security().unwrap();
        for n in 0..8 {
            let at = near_gate(&task, [12_000.0 + 500.0 * n as f64, 0.0, 0.0]);
            pilot(&mut task, 1001 + n, 1 + n, at);
            task.combat.seats.get_mut(&id(1001 + n)).unwrap().god = true;
        }
        for n in 0..8 { task.offensive_activation(1001 + n, id(1001 + (n + 1) % 8)); }
        let mut times: Vec<Duration> = (0..60).map(|_| {
            let start = std::time::Instant::now();
            second(&mut task);
            start.elapsed()
        }).collect();
        times.sort_unstable();
        eprintln!("8 criminals and {} CONCORD ships, one second of a fight: median {:.3} ms, max {:.3} ms",
            task.entities.by_ball.len(), times[30].as_secs_f64() * 1e3, times[59].as_secs_f64() * 1e3);
    }

    #[test]
    fn concord_finds_a_criminal_in_empty_space_and_follows_them() {
        let (mut task, _, _) = policed();
        pilot(&mut task, 1001, 1, [3.0e11, -2.0e11, 5.0e11]);
        task.combat.seats.get_mut(&1001).unwrap().god = true;
        task.test_concord(1001).unwrap();
        let beside = |task: &SystemTask| task.entities.by_ball.keys()
            .filter(|ball| !task.park.in_warp(**ball) && task.park.bubble_of(**ball) == task.park.bubble_of(1001)).count();
        for _ in 0..30 { second(&mut task); }
        assert_eq!(beside(&task), law::CONCORD_SQUAD.len() * 3, "every squad lands on a criminal who still flies");
        task.park.set_position(1001, [-6.0e11, 1.0e11, 2.0e11]).unwrap();
        task.route_bubbles(Vec::new());
        assert_eq!(beside(&task), 0);
        for _ in 0..40 { second(&mut task); }
        assert_eq!(beside(&task), law::CONCORD_SQUAD.len() * 3, "they follow to its new grid");
        assert!(task.entities.by_ball.keys().all(|ball| task.combat.seats[ball].locks.contains_key(&1001)));
    }

    #[test]
    fn kill_rights_keep_the_issue_time_and_expire_while_flying() -> Result<()> {
        use crucysian_storage::killrights::{KILL_RIGHT_LIFETIME, KillRight, KillRightChange};
        let (mut task, _, jobs) = policed();
        for (ship, character, x) in [(1001, 1, 12_000.0), (1002, 2, 13_000.0)] {
            let at = near_gate(&task, [x, 0.0, 0.0]);
            pilot(&mut task, ship, character, at);
        }
        task.tick();
        let now = crucysian_domain::clock::filetime_now()?;
        let right = KillRight {
            counterpart_character_id: 2,
            issued_filetime: now - 1,
        };
        task.restore_kill_rights(1, vec![right]);
        assert_eq!(task.kill_rights_of(1), [right]);
        // The transfer snapshot and a live grant both retain their original expiry.
        let old = now - KILL_RIGHT_LIFETIME;
        task.handle(Command::KillRightChanged {
            change: KillRightChange {
                set: true,
                holder: 1,
                target: 2,
                at: old,
            },
        });
        assert!(task.kill_rights_of(1).is_empty());
        task.offensive_activation(1001, 1002);
        assert!(task.criminal(1));
        assert_eq!(jobs.4.lock().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn a_crime_costs_security_status_once_a_fight_and_again_for_the_kill() -> Result<()> {
        use crate::space::npc::CONCORD;
        let (mut task, sent, jobs) = policed();
        task.install_gate_security()?;
        let concord = *task.entities.by_ball.keys().next().unwrap();
        for (ship, character, x) in [(1001, 1, 12_000.0), (1002, 2, 13_000.0)] {
            let at = near_gate(&task, [x, 0.0, 0.0]);
            pilot(&mut task, ship, character, at);
        }
        task.tick();
        let charged = || jobs.4.lock().unwrap().iter().map(|l| (l.character_id, l.event_type, l.victim, (l.modification * 1e6).round())).collect::<Vec<_>>();
        task.offensive_activation(1001, concord);
        task.offensive_activation(1001, concord);
        assert_eq!(charged(), [(1, 76, CONCORD, -4_000.0)]);
        // The victim may shoot back for nothing.
        task.offensive_activation(1001, 1002);
        task.offensive_activation(1002, 1001);
        task.apply_combat_damage(1002, [1.0e9; 4], shot(1001))?;
        assert_eq!(charged()[1..], [(1, 76, 2, -4_000.0), (1, 77, 2, -16_000.0)]);
        assert_eq!(jobs.4.lock().unwrap()[2].solar_system_id, task.statics.system_id());
        let report = Arc::clone(&jobs.1.lock().unwrap()[0].1);
        assert!(!report.criminal && report.kill.as_ref().unwrap().final_blow.unlawful);

        // A right to kill makes it lawful, until it is used up.
        for (ship, character, x) in [(1003, 3, 12_500.0), (1004, 4, 13_500.0)] {
            let at = near_gate(&task, [x, 0.0, 0.0]);
            pilot(&mut task, ship, character, at);
        }
        let now = crucysian_domain::clock::filetime_now()?;
        let right = |set| crucysian_storage::killrights::KillRightChange {
            set,
            at: now,
            holder: 3,
            target: 4,
        };
        task.handle(Command::KillRightChanged {
            change: right(true),
        });
        task.offensive_activation(1003, 1004);
        assert!(!task.criminal(3) && charged().len() == 3);
        task.handle(Command::KillRightChanged { change: right(false) });
        task.offensive_activation(1003, 1004);
        assert!(task.criminal(3) && charged().len() == 4);
        // So does a declared war once it is a day old, and faction warfare.
        let mut enlist = |ship: u64, character, corporation, faction| {
            let at = near_gate(&task, [14_000.0, ship as f64, 0.0]);
            let mut joining = entry(ship, character, at);
            joining.slim.corporation_id = corporation;
            joining.slim.war_faction_id = faction;
            let (reply, mut done) = oneshot::channel();
            task.handle(Command::Enter { ship: joining, through_gate: None, reply });
            done.try_recv().unwrap().unwrap();
        };
        enlist(1005, 5, 98_000_001, Some(500_001));
        enlist(1006, 6, 98_000_002, None);
        enlist(1007, 7, 98_000_003, Some(500_004));
        let war = |declared| crucysian_storage::alliances::StandingWar { declared_by: 98_000_002, against: 98_000_001, declared, retracted: None };
        task.wars.set(vec![war(now - crucysian_domain::clock::FILETIME_DAY)]);
        task.offensive_activation(1005, 1006);
        task.offensive_activation(1005, 1007);
        assert!(!task.criminal(5) && charged().len() == 4);
        task.wars.set(vec![war(now)]);
        task.offensive_activation(1005, 1006);
        assert!(task.criminal(5) && charged().len() == 5, "a war declared today is still notice");

        sent.clear();
        task.handle(Command::SecurityChanged { character: 1, rating: -5.25 });
        assert_eq!(task.ships[&1001].slim.security, -5.25);
        assert!(sent.take(1).contains(&("OnSlimItemChange".to_string(), vec![1001])));
        Ok(())
    }

    #[test]
    fn an_npcs_electronic_warfare_shows_on_its_target_and_drains_it() {
        use crate::dogma_service::activation::Event;
        use crate::space::npc::{DRAIN, SCRAM};
        for (effect_id, started) in [(DRAIN, &["OnEwarStart"][..]), (SCRAM, &["OnEwarStart", "OnJamStart"][..])] {
            let (mut task, sent, _) = policed();
            let at = near_gate(&task, BESIDE_GATE);
            pilot(&mut task, 1001, 1, at);
            let mut ty = fixture_entity(3885, false);
            let module = Arc::get_mut(&mut ty).unwrap().profile.modules.get_mut(&10).unwrap();
            module.charge = None;
            let effect = module.effect.as_mut().unwrap();
            effect.effect = effect_id;
            effect.duration_ms = 5_000.0;
            effect.values = vec![(90, 100_000.0)];
            let mut program = (**effect.program.as_ref().unwrap()).clone();
            program.effect = effect_id;
            program.policy.offensive = false;
            program.at_start = if effect_id == DRAIN { vec![Event::Drain { by: 90 }] } else { Vec::new() };
            effect.program = Some(Arc::new(program));
            let npc = task.add_entity(ty, entities::Kind::Gm, at, None, Some(1001)).unwrap();
            sent.clear();
            for _ in 0..30 {
                after(&mut task, Duration::from_secs(1));
                if !task.combat.seats[&npc].cycles.is_empty() { break; }
            }
            let warfare = |calls: Calls| calls.into_iter().map(|(name, _)| name).filter(|name| name.starts_with("OnEwar") || name.starts_with("OnJam")).collect::<Vec<_>>();
            assert_eq!(warfare(sent.take(1)), started);
            if effect_id == DRAIN { assert!(task.combat.seats[&1001].capacitor(task.now) < 1.0); }
            // Another cycle renews the jam's timer; the icon is already there.
            after(&mut task, Duration::from_secs(5));
            assert_eq!(warfare(sent.take(1)), started[1..]);
            task.remove_entity(npc, None);
            let ended: Vec<String> = started.iter().map(|name| name.replace("Start", "End")).collect();
            assert_eq!(warfare(sent.take(1)), ended);
        }
    }

    #[test]
    fn sentries_start_and_drop_targets_at_range_inside_one_bubble() {
        use super::entities::Kind;
        use crucysian_storage::aggression::Aggression;
        let (mut task, _) = system();
        let at = near_gate(&task, BESIDE_GATE);
        let gun = task.add_entity(fixture_entity(3740, true), Kind::Sentry, at, None, None).unwrap();
        let offset = |distance| [at[0], at[1], at[2] + distance];
        pilot(&mut task, 1001, 1, offset(151_000.0));
        pilot(&mut task, 1002, 2, offset(10_000.0));
        task.route_bubbles(Vec::new());
        let bubble = task.park.bubble_of(gun).unwrap();
        assert_eq!(task.park.bubble_of(1001), Some(bubble));
        task.restore_aggression(1, vec![Aggression { victim: None, at: task.now.0 }]);
        task.wake_guards(1001);
        task.flush();
        assert!(task.combat.seats[&gun].locks.is_empty());

        task.park.set_position(1001, offset(150_000.0)).unwrap();
        task.route_bubbles(Vec::new());
        assert_eq!(task.park.bubble_of(1001), Some(bubble));
        after(&mut task, Duration::from_secs(1));
        assert!(task.combat.seats[&gun].locks.contains_key(&1001));
        assert!(!task.combat.seats[&gun].locks.contains_key(&1002));

        task.park.set_position(1001, offset(151_000.0)).unwrap();
        task.route_bubbles(Vec::new());
        after(&mut task, Duration::from_secs(1));
        assert!(task.combat.seats[&gun].locks.is_empty());
    }

    #[test]
    #[ignore = "release timing for 20 admitted NPCs and the initial grid update"]
    fn spawn_twenty_npc_timing() {
        let mut times = Vec::with_capacity(9);
        let ty = fixture_entity(2370, false);
        for _ in 0..9 {
            let (mut task, _) = system();
            fitted_pilot(&mut task, 250.0, 400.0, 0.0);
            let types = vec![Arc::clone(&ty); 20];
            let start = std::time::Instant::now();
            task.npc_command(1001, NpcOperation::Spawn { types, warp: false }).unwrap();
            task.flush();
            times.push(start.elapsed());
            assert_eq!(task.entities.by_ball.len(), 20);
        }
        times.sort_unstable();
        eprintln!("20 NPCs with grid update. Median {:.3} ms. Max {:.3} ms.",
            times[4].as_secs_f64() * 1000.0, times[8].as_secs_f64() * 1000.0);
    }
    /// Design D.5: a system spawns a full budget of 5,000 cans (`space_containers`),
    /// each with its expiry timer, and ticks with them: they are rigid balls, never
    /// evolved, so the tick is measured against the same system without them to
    /// decide the design's evolve skip.
    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-server evolve_with_cans -- --ignored --nocapture"]
    fn evolve_with_cans() {
        const CANS: u64 = 5_000;
        const SAMPLES: usize = 12;
        let gate = statics().gates[&GATE].position;
        let spread = |n: u64| [gate[0] + (n % 100) as f64 * 3_000.0, gate[1] + 5_000.0, gate[2] + (n / 100) as f64 * 3_000.0];
        let ms = |time: Duration| time.as_secs_f64() * 1e3;
        let mut spawns = Vec::with_capacity(SAMPLES);
        let mut ticks = [Vec::with_capacity(SAMPLES), Vec::with_capacity(SAMPLES)];
        for _ in 0..SAMPLES {
            for (with_cans, times) in ticks.iter_mut().enumerate() {
                let cans = (0..CANS * with_cans as u64).map(|n| can(900_000_000 + n, spread(n))).map(|(ball, mut debris)| {
                    debris.container.as_mut().unwrap().expires = SimulationClock::new(1).unwrap().now().unwrap() + 3_600 * 10_000_000;
                    (ball, debris)
                }).collect::<Vec<_>>();
                let started = std::time::Instant::now();
                let (mut task, _, _) = system_with_debris(cans);
                if with_cans == 1 {
                    spawns.push(started.elapsed());
                }
                pilot(&mut task, 1001, 11, spread(0));
                task.tick();
                let started = std::time::Instant::now();
                task.tick();
                times.push(started.elapsed());
            }
        }
        spawns.sort_unstable();
        eprintln!("spawn of {CANS} cans, {SAMPLES} samples: median {:.3} ms, max {:.3} ms", ms(spawns[SAMPLES / 2]), ms(spawns[SAMPLES - 1]));
        for (times, label) in ticks.iter_mut().zip(["no cans", "5,000 cans"]) {
            times.sort_unstable();
            eprintln!("tick with {label}, {SAMPLES} samples: median {:.3} ms, max {:.3} ms", ms(times[SAMPLES / 2]), ms(times[SAMPLES - 1]));
        }
    }
    fn activate(task: &mut SystemTask, ship: u64, module: u64, effect: &[u8], repeat: i64) -> Result<(), ActivationRefusal> {
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Activate { ship_id: ship, module, effect: effect.to_vec(), target: None, repeat, reply });
        done.try_recv().unwrap()
    }
    /// A pilot in a ship fitted as `module_profile`, with this much capacitor and
    /// damage taken.
    fn fitted_pilot(task: &mut SystemTask, capacitor: f64, shield: f64, armor_damage: f64) {
        let mut ship = entry(1001, 1, near_gate(task, [1_000.0, 0.0, 0.0]));
        ship.seat = SeatEntry { capacitor, shield, armor_damage, ..SeatEntry::whole(module_profile()) };
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Enter { ship, through_gate: None, reply });
        done.try_recv().unwrap().unwrap();
        task.handle(Command::Observe { character_id: 1, ship_id: 1001, first_state_at: None });
        task.tick();
    }

    #[test]
    fn a_module_cycles_on_its_timer_draws_capacitor_and_stops_after_its_repeats() {
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 250.0, 100.0, 200.0);
        sent.clear();
        // The shield booster: 40 capacitor drawn, 60 shield at the start of each cycle.
        activate(&mut task, 1001, 9001, b"shieldBoosting", 1).unwrap();
        let seat = &task.combat.seats[&1001];
        // (Whole numbers: the shield recharges a little while the test runs.)
        assert_eq!((seat.capacitor(task.now).round(), seat.shield(task.now).round()), (210.0, 160.0));
        assert_eq!(names(&sent.take(1)), ["OnGodmaShipEffect", "OnSpecialFX", "OnModuleAttributeChanges", "OnDamageStateChange"]);
        assert_eq!(activate(&mut task, 1001, 9001, b"shieldBoosting", 0), Err(ActivationRefusal::AlreadyActive { module_type: 3841 }));
        // Repeat 1: a second cycle, then it stops.
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].cycles.contains_key(&9001));
        assert!(names(&sent.take(1)).contains(&"OnModuleAttributeChanges"));
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].cycles.is_empty());
        assert_eq!(names(&sent.take(1)), ["OnGodmaShipEffect", "OnSpecialFX"]);
        // The armor repairer repairs at the end of its cycle; Deactivate ends it there.
        activate(&mut task, 1001, 9003, b"armorRepair", 1000).unwrap();
        assert_eq!(task.combat.seats[&1001].entry(task.now).armor_damage, 200.0);
        task.handle(Command::Deactivate { ship_id: 1001, module: 9003, effect: b"armorRepair".to_vec(), reply: oneshot::channel().0 });
        after(&mut task, Duration::from_millis(3_000));
        let seat = &task.combat.seats[&1001];
        assert_eq!(seat.entry(task.now).armor_damage, 120.0);
        assert!(seat.cycles.is_empty());
    }

    #[test]
    fn activation_refusals_follow_the_design_order() {
        let (mut task, _) = system();
        fitted_pilot(&mut task, 30.0, 100.0, 0.0);
        let refused = activate(&mut task, 1001, 9001, b"shieldBoosting", 0);
        assert!(matches!(refused, Err(ActivationRefusal::NotEnoughEnergy { module_type: 3841, need, .. }) if need == 40.0));
        assert_eq!(activate(&mut task, 1001, 9001, b"armorRepair", 0), Err(ActivationRefusal::NotActivatible { module_type: 3841 }));
        assert_eq!(activate(&mut task, 1001, 4242, b"shieldBoosting", 0), Err(ActivationRefusal::Invalid));
        let mut offline = (*module_profile()).clone();
        offline.modules.get_mut(&9001).unwrap().online = false;
        task.combat.seats.get_mut(&1001).unwrap().profile = Arc::new(offline);
        assert_eq!(activate(&mut task, 1001, 9001, b"shieldBoosting", 0), Err(ActivationRefusal::NotOnline { module_type: 3841 }));
        // A bank with an offline member refuses as a group.
        task.combat.seats.get_mut(&1001).unwrap().banks = WeaponBanks::from_rows(&[(9002, 9001)]);
        assert_eq!(activate(&mut task, 1001, 9001, b"shieldBoosting", 0), Err(ActivationRefusal::BankOffline));
    }

    #[test]
    fn a_bank_runs_on_one_timer_with_its_need_summed_and_refuses_regrouping_while_active() {
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 250.0, 100.0, 0.0);
        let banks = WeaponBanks::from_rows(&[(9002, 9001)]);
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::SetBanks { ship_id: 1001, banks, affected: vec![9001, 9002], check: true, reply });
        assert!(done.try_recv().unwrap());
        sent.clear();
        activate(&mut task, 1001, 9001, b"shieldBoosting", 0).unwrap();
        let seat = &task.combat.seats[&1001];
        assert_eq!(seat.cycles.len(), 1);
        assert_eq!(seat.cycles[&9001].members, [9001, 9002]);
        // 2 x 40 capacitor, 2 x 60 shield; godma and the FX hear of each member.
        assert_eq!((seat.capacitor(task.now).round(), seat.shield(task.now).round()), (170.0, 220.0));
        let calls = sent.take(1);
        assert_eq!(names(&calls).iter().filter(|n| **n == "OnGodmaShipEffect").count(), 2);
        assert_eq!(names(&calls).iter().filter(|n| **n == "OnSpecialFX").count(), 2);
        // Ungrouping a running bank is refused; a revert is not.
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::SetBanks { ship_id: 1001, banks: WeaponBanks::default(), affected: vec![9001, 9002], check: true, reply });
        assert!(!done.try_recv().unwrap());
        // Its single timer ends both members together.
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].cycles.is_empty());
    }

    #[test]
    fn modifier_effects_ask_for_a_profile_and_take_only_the_latest() {
        use crate::dogma_service::{EnvironmentItem, ModifierPlan, ModifierTarget, activation::{ActivationPolicy, EffectProgram}};
        let (mut task, _, jobs) = system_with_jobs();
        fitted_pilot(&mut task, 250.0, 100.0, 0.0);
        // A hardener: modifiers only.
        let hardener = Arc::new(EffectProgram {
            effect: 2098,
            name: b"modifyActiveArmorResonanceAndNullifyPassiveResonance".as_slice().into(),
            policy: ActivationPolicy { category: 1, duration: Some(73), discharge: Some(6), warp_safe: true, ..ActivationPolicy::default() },
            modifiers: Arc::new([ModifierPlan { association: 6, target: ModifierTarget::Item(EnvironmentItem::Ship), target_attribute: 267, source_attribute: 984 }]),
            at_start: vec![],
            at_end: vec![],
        });
        let mut profile = (*module_profile()).clone();
        let effect = profile.modules.get_mut(&9003).unwrap().effect.as_mut().unwrap();
        (effect.effect, effect.name) = (hardener.effect, hardener.name.clone());
        effect.program = Some(Arc::clone(&hardener));
        task.combat.seats.get_mut(&1001).unwrap().profile = Arc::new(profile.clone());
        activate(&mut task, 1001, 9003, &hardener.name, 0).unwrap();
        let asked = jobs.0.lock().unwrap().pop().expect("a profile job");
        assert_eq!((asked.ship, asked.account, asked.active), (1001, 1, vec![(9003, 2098)]));
        let first_version = asked.version;
        // A stale result is dropped; the asked version is taken.
        let mut faster = profile.clone();
        faster.hull.armor_resonance = [0.2; 4];
        faster.active = vec![(9003, 2098)];
        let update = |p: &CombatProfile| ProfileUpdate { profile: Arc::new(p.clone()), world: task_world(), changes: Vec::new() };
        task.handle(Command::ProfileUpdated { ship_id: 1001, version: 0, update: update(&faster) });
        assert_ne!(task.combat.seats[&1001].profile.hull.armor_resonance, [0.2; 4]);
        task.handle(Command::ProfileUpdated { ship_id: 1001, version: first_version, update: update(&faster) });
        assert_eq!(task.combat.seats[&1001].profile.hull.armor_resonance, [0.2; 4]);
        // Its stop asks again, without it.
        after(&mut task, Duration::from_millis(3_000));
        let asked = jobs.0.lock().unwrap().pop().expect("a second profile job");
        assert!(asked.version > first_version);
        assert!(asked.active.is_empty());
    }
    #[test]
    fn a_cap_booster_bank_uses_a_charge_per_member_and_waits_while_loading() {
        use crate::dogma_service::activation::{ActivationPolicy, EffectProgram, Event};
        use crate::space::combat::profile::ChargeProfile;
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 100.0, 100.0, 0.0);
        // Two Small Capacitor Boosters (powerBooster 48, PowerBoost at the start),
        // each holding Cap Booster 25 charges (capacitorBonus 25), grouped.
        let booster = Arc::new(EffectProgram {
            effect: 48,
            name: b"powerBooster".as_slice().into(),
            policy: ActivationPolicy { category: 1, duration: Some(73), ..ActivationPolicy::default() },
            modifiers: Arc::new([]),
            at_start: vec![Event::PowerBoost],
            at_end: vec![],
        });
        let mut profile = (*module_profile()).clone();
        for (item, quantity) in [(9001, 2), (9002, 1)] {
            let module = profile.modules.get_mut(&item).unwrap();
            let effect = module.effect.as_mut().unwrap();
            (effect.name, effect.program, effect.capacitor_need) = (booster.name.clone(), Some(Arc::clone(&booster)), 0.0);
            module.charge = Some(ChargeProfile { item: 9101, type_id: 263, quantity, capacitor_bonus: 100.0, damage: [0.0; 4], mining_specialty: None, crystal: None, missile: None });
        }
        let seat = task.combat.seats.get_mut(&1001).unwrap();
        seat.slots = crate::space::combat::activation::Slot::stored(&profile);
        seat.profile = Arc::new(profile.clone());
        seat.banks = WeaponBanks::from_rows(&[(9002, 9001)]);
        sent.clear();
        activate(&mut task, 1001, 9001, b"powerBooster", 1000).unwrap();
        // Each member gives its bonus (clamped at capacity) and
        // uses one charge, which godma hears per sublocation.
        let seat = &task.combat.seats[&1001];
        assert_eq!(seat.capacitor(task.now).round(), 250.0);
        let charges = |task: &SystemTask| [9001, 9002].map(|m| task.combat.seats[&1001].slots[&m].charge.map(|c| c.quantity));
        assert_eq!(charges(&task), [Some(1), None]);
        assert!(names(&sent.take(1)).contains(&"OnModuleAttributeChanges"));
        // The next cycle finds a member empty: the bank stops with `NoCharges`.
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].cycles.is_empty());
        assert_eq!(activate(&mut task, 1001, 9001, b"powerBooster", 0), Err(ActivationRefusal::NoCharges { module_type: 3841 }));
        // A load into the bank (a profile read after the commit) holds every member
        // until it is ready; a regroup is refused meanwhile.
        let ready = task.now.0 + 100_000_000;
        for item in [9001, 9002] {
            let module = profile.modules.get_mut(&item).unwrap();
            module.charge = Some(ChargeProfile { item: 9101, type_id: 263, quantity: 3, capacitor_bonus: 100.0, damage: [0.0; 4], mining_specialty: None, crystal: None, missile: None });
            module.ready_at = Some(ready);
        }
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::PauseFitting { ship_id: 1001, reply });
        let checkpoint = done.try_recv().unwrap().unwrap();
        task.handle(Command::FinishFitting { ship_id: 1001, token: checkpoint.sequence, changed: true, capacitor: None });
        let version = task.combat.seats[&1001].version;
        let update = ProfileUpdate { profile: Arc::new(profile.clone()), world: task_world(), changes: Vec::new() };
        task.handle(Command::ProfileUpdated { ship_id: 1001, version, update });
        assert_eq!(charges(&task), [Some(3), Some(3)]);
        assert_eq!(activate(&mut task, 1001, 9001, b"powerBooster", 0), Err(ActivationRefusal::Reloading { module_type: 3841 }));
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::SetBanks { ship_id: 1001, banks: WeaponBanks::default(), affected: vec![9001, 9002], check: true, reply });
        assert!(!done.try_recv().unwrap());
    }
    #[test]
    fn a_turret_bank_shoots_its_locked_target_once_per_cycle_and_wears_its_crystals() {
        use crate::dogma_service::activation::{ActivationPolicy, EffectProgram, Event};
        use crate::space::combat::profile::{ChargeProfile, Crystal};
        use crate::space::combat::targeting::TargetName;
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 250.0, 400.0, 0.0);
        let at = near_gate(&task, [7_000.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        task.tick();
        // Two lasers (targetAttack 10: Attack(damageMultiplier 64) at the start),
        // grouped, each with a crystal that wears 0.6 of its 1 hp per shot.
        let laser = Arc::new(EffectProgram {
            effect: 10,
            name: b"targetAttack".as_slice().into(),
            policy: ActivationPolicy { category: 2, guid: Some(b"effects.Laser".as_slice().into()), offensive: true, duration: Some(51), ..ActivationPolicy::default() },
            modifiers: Arc::new([]),
            at_start: vec![Event::Attack { multiplier: 64 }],
            at_end: vec![],
        });
        let mut profile = (*module_profile()).clone();
        for item in [9001, 9002] {
            let module = profile.modules.get_mut(&item).unwrap();
            let effect = module.effect.as_mut().unwrap();
            (effect.name, effect.program, effect.capacitor_need) = (laser.name.clone(), Some(Arc::clone(&laser)), 5.0);
            (effect.range, effect.falloff, effect.tracking, effect.optimal_signature_radius) = (10_000.0, 5_000.0, 1.0, 40.0);
            effect.values = vec![(64, 2.0)];
            let crystal = Crystal { wears: true, chance: 1.0, damage_per_shot: 0.6, hp: 1.0, damage: 0.0 };
            module.charge = Some(ChargeProfile { item: 9101, type_id: 246, quantity: 1, capacitor_bonus: 0.0, damage: [28.0, 0.0, 0.0, 20.0], mining_specialty: None, crystal: Some(crystal), missile: None });
        }
        let seat = task.combat.seats.get_mut(&1001).unwrap();
        seat.slots = crate::space::combat::activation::Slot::stored(&profile);
        seat.profile = Arc::new(profile);
        seat.banks = WeaponBanks::from_rows(&[(9002, 9001)]);
        let fire = |task: &mut SystemTask, target: Option<i64>| {
            let (reply, mut done) = oneshot::channel();
            task.handle(Command::Activate { ship_id: 1001, module: 9001, effect: b"targetAttack".to_vec(), target, repeat: 1000, reply });
            done.try_recv().unwrap()
        };
        // No target, then a target not locked.
        assert_eq!(fire(&mut task, None), Err(ActivationRefusal::TargetNotPresent));
        assert_eq!(fire(&mut task, Some(1002)), Err(ActivationRefusal::TargetNotLocked { module_type: 3841, target: TargetName::Pilot(2) }));
        let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, 1001, 1002) else { panic!("lock not held") };
        after(&mut task, wait);
        assert!(done.try_recv().unwrap().is_ok());
        sent.clear();
        // Stopped ships well inside optimal: every shot hits, as one banked shot.
        fire(&mut task, Some(1002)).unwrap();
        let shield = task.combat.seats[&1002].shield(task.now);
        assert!(shield < 400.0 - 0.49 * (2.0 * 2.0 * 28.0 + 2.0 * 2.0 * 20.0 * 0.8) + 1.0, "{shield}");
        let shooter = sent.take(1);
        assert_eq!(names(&shooter).iter().filter(|n| **n == "OnDamageMessage").count(), 1);
        assert_eq!(names(&shooter).iter().filter(|n| **n == "OnSpecialFX").count(), 2);
        assert!(names(&sent.take(2)).contains(&"OnDamageMessage"));
        // Crystals are not used up; the second shot wears them out and the cycle
        // after stops with `CrystalDestroyed`.
        assert_eq!(task.combat.seats[&1001].slots[&9001].charge.map(|c| c.quantity), Some(1));
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].slots[&9001].charge.is_none());
        after(&mut task, Duration::from_millis(3_000));
        assert!(task.combat.seats[&1001].cycles.is_empty());
        assert_eq!(fire(&mut task, Some(1002)), Err(ActivationRefusal::NoCharges { module_type: 3841 }));
    }
    #[test]
    fn a_launcher_puts_a_missile_in_the_bubble_that_explodes_on_its_target() {
        use crate::dogma_service::activation::{ActivationPolicy, EFFECT_USE_MISSILES, EffectProgram, Event};
        use crate::space::combat::profile::{ChargeProfile, MissileProfile};
        use crucysian_protocol::destiny::{Mode, StateLimits, decode_state};
        use crucysian_simulation::destiny::FLAG_FREE;
        let (mut task, sent) = system();
        fitted_pilot(&mut task, 250.0, 400.0, 0.0);
        let at = near_gate(&task, [21_000.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        let witness = near_gate(&task, [20_000.0, 10_000.0, 0.0]);
        pilot(&mut task, 1003, 3, witness);
        task.tick();
        // A Cruise Missile Launcher (useMissiles 101) with Scourge Cruise Missiles
        // (203: missileLaunching 9, LaunchMissile at the start, 300 kinetic).
        let launching = Arc::new(EffectProgram {
            effect: 9,
            name: b"missileLaunching".as_slice().into(),
            policy: ActivationPolicy { category: 2, guid: Some(b"effects.MissileDeployment".as_slice().into()), offensive: true, ..ActivationPolicy::default() },
            modifiers: Arc::new([]),
            at_start: vec![Event::LaunchMissile],
            at_end: vec![],
        });
        let launcher = Arc::new(EffectProgram {
            effect: EFFECT_USE_MISSILES,
            name: b"useMissiles".as_slice().into(),
            policy: ActivationPolicy { category: 1, duration: Some(51), discharge: Some(6), ..ActivationPolicy::default() },
            modifiers: Arc::new([]),
            at_start: vec![],
            at_end: vec![],
        });
        let missile = MissileProfile {
            program: launching,
            radius: 300.0,
            mass: 1_250.0,
            agility: 1_000.0,
            max_velocity: 3_750.0,
            flight_ms: 20_000.0,
            aimed: true,
            explosion_radius: 300.0,
            explosion_velocity: 69.0,
            reduction_factor: 4.5,
            reduction_sensitivity: 5.5,
            hp: 70.0,
            field_range: 0.0,
        };
        // Two launchers grouped: the bank fires one missile with both charges' damage.
        let missile = Arc::new(missile);
        let mut profile = (*module_profile()).clone();
        for item in [9001, 9002] {
            let module = profile.modules.get_mut(&item).unwrap();
            let effect = module.effect.as_mut().unwrap();
            (effect.effect, effect.name, effect.program, effect.capacitor_need) = (EFFECT_USE_MISSILES, launcher.name.clone(), Some(Arc::clone(&launcher)), 0.0);
            effect.duration_ms = 22_000.0;
            module.charge = Some(ChargeProfile {
                item: item + 100,
                type_id: 203,
                quantity: 2,
                capacitor_bonus: 0.0,
                damage: [0.0, 0.0, 300.0, 0.0],
                mining_specialty: None,
                crystal: None,
                missile: Some(Arc::clone(&missile)),
            });
        }
        let seat = task.combat.seats.get_mut(&1001).unwrap();
        seat.slots = crate::space::combat::activation::Slot::stored(&profile);
        seat.profile = Arc::new(profile);
        seat.banks = WeaponBanks::from_rows(&[(9002, 9001)]);
        let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, 1001, 1002) else { panic!("lock not held") };
        after(&mut task, wait);
        assert!(done.try_recv().unwrap().is_ok());
        sent.clear();
        let (reply, mut done) = oneshot::channel();
        task.handle(Command::Activate { ship_id: 1001, module: 9001, effect: b"useMissiles".to_vec(), target: Some(1002), repeat: 0, reply });
        assert_eq!(done.try_recv().unwrap(), Ok(()));
        // One missile ball for the bank, shown to the bubble, from the master; one
        // charge used in each launcher.
        let missiles: Vec<i64> = task.missiles.keys().copied().collect();
        assert_eq!(missiles.len(), 1);
        let missile = missiles[0];
        assert!(crucysian_domain::ids::SPACE_TRANSIENT.contains(&missile));
        assert_eq!(task.missiles[&missile].slim.source_module, 9001);
        assert_eq!(task.missiles[&missile].damage, [0.0, 0.0, 600.0, 0.0]);
        for item in [9001, 9002] {
            assert_eq!(task.combat.seats[&1001].slots[&item].charge.map(|c| c.quantity), Some(1));
        }

        // The partial Destiny state enables stock collision detection on the missile.
        let actions = task.view_changes(Vec::new(), &[missile]);
        let [Action::AddBalls { chunk }] = actions.as_slice() else { panic!("missile AddBalls") };
        let Value::Tuple(fields) = &chunk.nodes[chunk.root] else { panic!("missile AddBalls tuple") };
        let Value::Bytes(stream) = &chunk.nodes[fields[0]] else { panic!("missile Destiny stream") };
        let state = decode_state(stream, StateLimits { bytes: stream.len(), balls: 1 }).unwrap();
        let ball = &state.balls[0];
        assert_eq!((ball.id, ball.flags), (missile, FLAG_FREE | FLAG_MASSIVE));
        assert!(matches!(ball.mode, Mode::Missile { target: 1002, owner: 1001, .. }));

        let shooter_view = sent.take(1);
        assert!(names(&shooter_view).contains(&"OnSpecialFX") && names(&shooter_view).contains(&"OnGodmaShipEffect"));
        for view in [shooter_view, sent.take(2), sent.take(3)] {
            assert_eq!(view.iter().filter(|(n, ids)| n == "AddBalls" && ids == &[missile]).count(), 1, "{view:?}");
        }
        // About 20 km at 3.75 km/s: it hits within a few evolutions, on a stopped
        // Rifter-sized target whose signature (35 m) is under the cloud (300 m).
        for _ in 0..10 {
            task.tick();
            if task.missiles[&missile].landed.is_some() {
                break;
            }
        }
        let seat = &task.combat.seats[&1002];
        let left = seat.shield(task.now);
        assert!(left < 400.0 - 600.0 * 35.0 / 300.0 * 0.6 + 1.0, "{left}");
        // The ball stays for the landing grace, so the client's own collision
        // shows the explosion before the removal reaches it.
        for _ in 0..missiles::LANDING_GRACE_TICKS {
            assert!(task.park.ball(missile).is_some());
            task.tick();
        }
        assert!(!task.missiles.contains_key(&missile) && task.park.ball(missile).is_none());
        for character in [1, 2, 3] {
            let view = sent.take(character);
            let missile_events: Vec<_> = view.iter().filter(|(_, ids)| ids == &[missile]).map(|(name, _)| name.as_str()).collect();
            assert_eq!(missile_events, ["TerminalExplosion", "RemoveBalls"]);
            let damage_notices = view.iter().filter(|(name, _)| name == "OnDamageMessage").count();
            assert_eq!(damage_notices, usize::from(character != 3));
        }
    }
    #[test]
    fn a_remote_shield_transfer_and_an_ecm_act_on_their_locked_target() {
        use crate::dogma_service::{EnvironmentItem, ModifierPlan, ModifierTarget, activation::{ActivationPolicy, EffectProgram, Event}};
        let (mut task, sent, jobs) = system_with_jobs();
        fitted_pilot(&mut task, 250.0, 400.0, 0.0);
        let at = near_gate(&task, [11_000.0, 0.0, 0.0]);
        pilot(&mut task, 1002, 2, at);
        task.tick();
        let now = task.now;
        task.combat.seats.get_mut(&1002).unwrap().adjust(1002, 264, -300.0, now).unwrap();
        // 9001 a shield transfer (18: `CurrentTarget->shieldCharge+=self.shieldBonus`
        // at the start); 9002 an ECM (1358: target `maxLockedTargets` PostMul
        // `ewTargetJam`, range and electronic chance) whose radar strength equals the
        // target's radar sensor strength, so every cycle lands.
        let targeted = |effect: u32, name: &[u8], policy: ActivationPolicy, modifiers: Vec<ModifierPlan>, at_start: Vec<Event>| {
            Arc::new(EffectProgram { effect, name: name.into(), policy, modifiers: modifiers.into(), at_start, at_end: vec![] })
        };
        let policy = ActivationPolicy { category: 2, duration: Some(73), discharge: Some(6), range: Some(54), ..ActivationPolicy::default() };
        let transfer = targeted(18, b"shieldTransfer", policy.clone(), vec![], vec![Event::Increment { env: EnvironmentItem::Target, attribute: 264, by: 68 }]);
        let jam = ModifierPlan { association: 5, target: ModifierTarget::Item(EnvironmentItem::Target), target_attribute: 192, source_attribute: 831 };
        let ecm_policy = ActivationPolicy { falloff: Some(158), range_chance: true, electronic_chance: true, offensive: true, ..policy };
        let ecm = targeted(1358, b"ewTestEffectJam", ecm_policy, vec![jam], vec![]);
        let mut profile = (*module_profile()).clone();
        for (module, program, values) in [(9001, &transfer, vec![(68, 60.0)]), (9002, &ecm, vec![(831, 0.0), (241, 12.0)])] {
            let effect = profile.modules.get_mut(&module).unwrap().effect.as_mut().unwrap();
            (effect.effect, effect.name, effect.program, effect.values) = (program.effect, program.name.clone(), Some(Arc::clone(program)), values);
            (effect.range, effect.falloff) = (20_000.0, 5_000.0);
        }
        let seat = task.combat.seats.get_mut(&1001).unwrap();
        seat.profile = Arc::new(profile);
        seat.world = Some(task_world());
        for (from, to) in [(1001, 1002), (1002, 1001)] {
            let Ok(LockStart::Held { wait, mut done }) = lock(&mut task, from, to) else { panic!("lock not held") };
            after(&mut task, wait);
            assert!(done.try_recv().unwrap().is_ok());
        }
        let activate_on = |task: &mut SystemTask, module: u64, effect: &[u8]| {
            let (reply, mut done) = oneshot::channel();
            task.handle(Command::Activate { ship_id: 1001, module, effect: effect.to_vec(), target: Some(1002), repeat: 0, reply });
            done.try_recv().unwrap()
        };
        // The transfer: 60 more shield on the target at once.
        let before = task.combat.seats[&1002].shield(task.now);
        assert_eq!(activate_on(&mut task, 9001, b"shieldTransfer"), Ok(()));
        assert!((task.combat.seats[&1002].shield(task.now) - before - 60.0).abs() < 1e-6);
        // The ECM: seeded, landed, the target's locks cleared and new ones refused,
        // and the target's profile asked for with the ECM incoming.
        sent.clear();
        jobs.0.lock().unwrap().clear();
        assert_eq!(activate_on(&mut task, 9002, b"ewTestEffectJam"), Ok(()));
        assert!(task.combat.seats[&1001].cycles[&9002].seed.is_some());
        let target = &task.combat.seats[&1002];
        assert!(target.jammers.contains(&9002) && target.incoming.contains_key(&9002) && target.locked().is_empty());
        assert!(names(&sent.take(2)).contains(&"OnTarget"));
        let asked = jobs.0.lock().unwrap();
        assert!(asked.iter().any(|j| j.ship == 1002 && j.incoming.iter().any(|i| i.item == 9002 && i.effect == 1358)));
        drop(asked);
        assert!(matches!(lock(&mut task, 1002, 1001), Err(TargetRefusal::Jammed(_))));
        // Its only cycle ends: the jam and the modifiers leave the target.
        after(&mut task, Duration::from_millis(3_000));
        let target = &task.combat.seats[&1002];
        assert!(target.jammers.is_empty() && target.incoming.is_empty());
        assert!(matches!(lock(&mut task, 1002, 1001), Ok(LockStart::Held { .. })));
    }
    /// An empty evaluated world, standing in for a worker's.
    fn task_world() -> Arc<crate::dogma_service::DogmaWorld> {
        Arc::new(crate::dogma_service::DogmaWorld::empty_for_tests())
    }
}
