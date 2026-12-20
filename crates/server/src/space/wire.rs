//! Destiny notification payloads in the shapes michelle reads (00318):
//! `DoDestinyUpdate(state, waitForBubble)` where `state` is a same-tick list of
//! `(tick, (method, args))` (00318:317-351); `SetState(bag)` reads the bag's
//! aggressors, droneState (`.Index('droneID')`), solItem, state stream, ego, slims,
//! damageState, effectStates and allianceBridges (00318:748-806); `AddBalls(chunk)`
//! is `(state, slims, damageDict)` (00318:1026-1066). Slim items are pass-by-value
//! `foo.SlimItem` instances whose absent attributes read as None (00231).
use super::statics::{FixedSlim, SystemStatics, TYPE_SOLAR_SYSTEM};
use crate::wire_rowset::{Cell, Column, rowset};
use anyhow::Result;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value,
    destiny::{self as stream, Dynamics, FreeMotion, State, StateKind, StateLimits},
    encode_legacy, push,
};
use crucysian_simulation::destiny::{Ball, Mode};

/// What a pilot's ship slim item says about it.
#[derive(Clone, Debug)]
pub(crate) struct ShipSlim {
    pub item_id: u64,
    pub type_id: u32,
    pub character_id: u64,
    pub corporation_id: u64,
    pub alliance_id: Option<u64>,
    pub war_faction_id: Option<u64>,
    pub security: f64,
    pub name: String,
    /// Fitted modules as `(moduleID, typeID)`, in slot order (see
    /// `dogma_service::slim_modules`).
    pub modules: Vec<(u64, u32)>,
}
/// A body's damage entry: `((shieldFraction, tau), armorFraction, structureFraction)`
/// (00318:808-830), each fraction what is left, 1.0 whole. Scenery is always whole;
/// ships and dummies take theirs from their combat seat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShipDamage {
    pub shield: f64,
    pub shield_recharge_ms: f64,
    pub armor: f64,
    pub hull: f64,
}
impl ShipDamage {
    pub(crate) fn whole(shield_recharge_ms: f64) -> Self {
        Self { shield: 1.0, shield_recharge_ms, armor: 1.0, hull: 1.0 }
    }
    /// A body with no shield that recharges (a wreck or a can): its shield entry is
    /// a plain number, which michelle reads as no shield (00318:824-825).
    pub(crate) fn unshielded() -> Self {
        Self { shield: 1.0, shield_recharge_ms: 0.0, armor: 1.0, hull: 1.0 }
    }
}
/// A GM dummy target's slim: no pilot, so the overview names it by its
/// `name`, the type's (00784:344-367); owned by EVE System.
#[derive(Clone, Debug)]
pub(crate) struct DummySlim {
    pub item_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    pub name: String,
}
/// A missile in flight's slim: the old missile object reads its
/// `typeID` and `ownerID` (00183:27-30), the new one also the ship and launcher it
/// left (`sourceShipID`, `sourceModuleID`, 00183:232-240); its target is its ball's
/// follow ID. Its group (a charge group the client fits as a missile,
/// `fittableNonSingleton`, 00216:246-250) follows from the type (00231:24-27).
#[derive(Clone, Debug)]
pub(crate) struct MissileSlim {
    pub item_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    pub source_ship: u64,
    pub source_module: u64,
}

/// Wreck, cargo container and corpse slims use the target's local models. A wreck
/// takes its rotation from the dying hull (00749:15-46); wrecks and cans expose
/// their loot status to brackets and michelle (00028:732, 00318:1170-1190).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DebrisSlim {
    pub item_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    /// `corpID`: a container owner's corporation, which the take confirmation reads
    /// (`item.corpID`, 00493:326-330).
    pub corporation_id: Option<u64>,
    /// `lootRights` of a wreck or can: who may take without theft; a `None` entry
    /// means anyone (abandoned; `IsAbandoned`, `HaveLootRight`, 00318:1170-1190).
    pub loot_rights: Option<Vec<Option<u64>>>,
    pub wreck: Option<WreckSlim>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WreckSlim {
    pub launcher_id: Option<i64>,
    pub empty: bool,
}

fn debris_slim(g: &mut Graph, slim: &DebrisSlim) -> NodeId {
    let mut fields = Vec::with_capacity(7);
    for (name, value) in [(b"itemID".as_slice(), slim.item_id), (b"typeID", u64::from(slim.type_id)), (b"ownerID", slim.owner_id)] {
        fields.push((key(g, name), int(g, value)));
    }
    if let Some(corporation) = slim.corporation_id {
        fields.push((key(g, b"corpID"), int(g, corporation)));
    }
    if let Some(wreck) = &slim.wreck {
        if let Some(launcher) = wreck.launcher_id {
            fields.push((key(g, b"launcherID"), push(g, Value::Int(launcher))));
        }
        fields.push((key(g, b"isEmpty"), push(g, Value::Bool(wreck.empty))));
    }
    if let Some(rights) = &slim.loot_rights {
        let rights = rights.iter().map(|&id| optional(g, id)).collect();
        fields.push((key(g, b"lootRights"), push(g, Value::List(rights))));
    }
    instance(g, b"foo.SlimItem", fields)
}

/// The drone-state rowset's columns, in OnDroneStateChange's order (00318:1214).
const DRONE_COLUMNS: [Column; 7] = [
    Column::Int(b"droneID"),
    Column::Int(b"ownerID"),
    Column::Int(b"controllerID"),
    Column::Int(b"activityState"),
    Column::Int(b"typeID"),
    Column::Int(b"controllerOwnerID"),
    Column::Int(b"targetID"),
];
/// A stargate's `jumps` rowset: each entry is read for `.toCelestialID` (the gate at
/// the far end) and `.locationID` (its system), by the Jump menu (00803:2573-2590),
/// the double-click jump (00803:4285-4302), Show Info (00067:1035-1045), autopilot
/// (00041:155-169) and the "Jumping to" message (00888:290-298).
const JUMP_COLUMNS: [Column; 2] = [Column::Int(b"toCelestialID"), Column::Int(b"locationID")];
/// The stream's "no formation" byte (`mFormationID` -1).
const NO_FORMATION: u8 = 0xff;
/// A ship's harmonic when it has none (2014 `IssueBall` default).
const NO_HARMONIC: i64 = -1;

fn int(g: &mut Graph, v: u64) -> NodeId {
    push(g, Value::Int(i64::try_from(v).unwrap_or(i64::MAX)))
}
fn key(g: &mut Graph, name: &[u8]) -> NodeId {
    push(g, Value::Bytes(name.to_vec()))
}
fn instance(g: &mut Graph, class: &[u8], fields: Vec<(NodeId, NodeId)>) -> NodeId {
    let class = push(g, Value::Bytes(class.to_vec()));
    let state = push(g, Value::Dict(fields));
    push(g, Value::Instance { class, state })
}
fn optional(g: &mut Graph, v: Option<u64>) -> NodeId {
    match v {
        Some(v) => int(g, v),
        None => push(g, Value::None),
    }
}

/// `GetCriminalTimeStamps` and the inner `michelle.aggressors` dict (00318:101-191).
pub(crate) fn aggression_inner(g: &mut Graph, entries: &[crucysian_storage::aggression::Aggression]) -> NodeId {
    let values = entries.iter().map(|entry| {
        (optional(g, entry.victim), push(g, Value::Int(entry.at)))
    }).collect();
    push(g, Value::Dict(values))
}

fn aggression_dict(g: &mut Graph, entries: &[(u64, Vec<crucysian_storage::aggression::Aggression>)]) -> NodeId {
    let rows = entries.iter().map(|(who, entries)| (int(g, *who), aggression_inner(g, entries))).collect();
    push(g, Value::Dict(rows))
}

pub(super) fn aggression_change(system: u64, entries: &[(u64, Vec<crucysian_storage::aggression::Aggression>)]) -> Graph {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let system = int(&mut graph, system);
    let rows = aggression_dict(&mut graph, entries);
    graph.root = push(&mut graph, Value::Tuple(vec![system, rows]));
    graph
}

/// `OnStandingSet(fromID, toID, standing)`: the client keeps its own security status
/// as CONCORD's standing to it (00063:33-54, 112-116).
pub(crate) fn standing_set(from: u64, character: u64, rating: f64) -> Graph {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let from = int(&mut graph, from);
    let to = int(&mut graph, character);
    let rating = push(&mut graph, Value::Float(rating));
    graph.root = push(&mut graph, Value::Tuple(vec![from, to, rating]));
    graph
}

/// `gameui.OnRemoteMessage(key, params)` (00924:247-254): one of the client's own
/// messages, shown to a pilot.
pub(super) fn remote_message(message: &str, params: &crucysian_protocol::exceptions::MessageParams) -> Graph {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let message = key(&mut graph, message.as_bytes());
    let fields = crucysian_protocol::exceptions::message_param_entries(&mut graph, params);
    let params = push(&mut graph, Value::Dict(fields));
    graph.root = push(&mut graph, Value::Tuple(vec![message, params]));
    graph
}
pub(super) fn self_destruct_message(message: &str, ship_type: u32, pilot: Option<u64>) -> Graph {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let message = key(&mut graph, message.as_bytes());
    let mut args = vec![(key(&mut graph, b"shipTypeID"), int(&mut graph, u64::from(ship_type)))];
    if let Some(pilot) = pilot { args.push((key(&mut graph, b"charID"), int(&mut graph, pilot))); }
    let args = push(&mut graph, Value::Dict(args));
    graph.root = push(&mut graph, Value::Tuple(vec![message, args]));
    graph
}

pub(crate) fn fixed_slim(g: &mut Graph, slim: &FixedSlim, limits: Limits) -> Result<NodeId> {
    fixed_slim_with_placement(g, slim, None, limits)
}
/// Only dungeon scenery needs this data. Keep ordinary fixed bodies compact.
pub(crate) struct EncounterSlim {
    pub fixed: FixedSlim,
    pub gate_direction: Option<[f64; 3]>,
    pub rotation: Option<[f64; 3]>,
}
fn fixed_slim_with_placement(g: &mut Graph, slim: &FixedSlim, placement: Option<&EncounterSlim>, limits: Limits) -> Result<NodeId> {
    let mut fields = Vec::with_capacity(6);
    for (name, value) in [
        (b"itemID".as_slice(), slim.item_id),
        (b"typeID", u64::from(slim.type_id)),
        (b"groupID", u64::from(slim.group_id)),
        (b"ownerID", slim.owner_id),
    ] {
        let k = key(g, name);
        let v = int(g, value);
        fields.push((k, v));
    }
    if let Some(corporation) = slim.corporation_id {
        let k = key(g, b"corpID");
        let v = int(g, corporation);
        fields.push((k, v));
    }
    if let Some(link) = slim.jumps {
        let row = vec![Cell::Int(i64::try_from(link.gate)?), Cell::Int(i64::try_from(link.system)?)];
        let k = key(g, b"jumps");
        let v = embed(g, &rowset(&JUMP_COLUMNS, vec![row], limits)?);
        fields.push((k, v));
    }
    if let Some(direction) = placement.and_then(|p| p.gate_direction) {
        // WarpGate.Assemble calls SetStaticDirection (00139, 00745).
        let xyz = direction.into_iter().map(|v| push(g, Value::Float(v))).collect();
        fields.push((key(g, b"dunDirection"), push(g, Value::Tuple(xyz))));
        // The gate effect reads this before playing its Activation animation.
        fields.push((key(g, b"dunMusicUrl"), push(g, Value::None)));
    } else if let Some(rotation) = placement.and_then(|p| p.rotation) {
        // SetStaticRotation consumes the authored yaw/pitch/roll in degrees.
        let angles = rotation.into_iter().map(|v| push(g, Value::Float(v))).collect();
        fields.push((key(g, b"dunRotation"), push(g, Value::Tuple(angles))));
    }
    Ok(instance(g, b"foo.SlimItem", fields))
}
pub(crate) fn ship_slim(g: &mut Graph, slim: &ShipSlim) -> NodeId {
    let mut fields = Vec::with_capacity(10);
    for (name, value) in [
        (b"itemID".as_slice(), Some(slim.item_id)),
        (b"typeID", Some(u64::from(slim.type_id))),
        (b"ownerID", Some(slim.character_id)),
        (b"charID", Some(slim.character_id)),
        (b"corpID", Some(slim.corporation_id)),
        (b"allianceID", slim.alliance_id),
        (b"warFactionID", slim.war_faction_id),
    ] {
        let k = key(g, name);
        let v = optional(g, value);
        fields.push((k, v));
    }
    let k = key(g, b"name");
    let v = push(g, Value::Unicode(slim.name.clone()));
    fields.push((k, v));
    fields.push((key(g, b"securityStatus"), push(g, Value::Float(slim.security))));
    // Exactly two-element (moduleID, typeID) tuples (unpacked as such at
    // 00545:168, 177): other pilots' turrets are fitted from them (00568:347-376)
    // and Tech 3 hulls built from their subsystems (00545:41-53).
    let modules = slim
        .modules
        .iter()
        .map(|(module, type_id)| {
            let module = int(g, *module);
            let type_id = int(g, u64::from(*type_id));
            push(g, Value::Tuple(vec![module, type_id]))
        })
        .collect();
    let k = key(g, b"modules");
    let v = push(g, Value::List(modules));
    fields.push((k, v));
    instance(g, b"foo.SlimItem", fields)
}
/// A shield's recharge time constant is a fifth of its recharge time: godma builds
/// its charged attribute with `rechargeTime / 5.0` (00109:1711), and michelle's damage
/// curve `(1 + (sqrt(f) - 1) * exp(dt / dgmTauConstant / tau))^2` (00318:819-825) must
/// agree with it.
const SHIELD_TAU_DIVISOR: f64 = 5.0;
fn damage_entry(g: &mut Graph, damage: ShipDamage) -> NodeId {
    let fraction = push(g, Value::Float(damage.shield));
    let shield = if damage.shield_recharge_ms > 0.0 {
        let tau = push(g, Value::Float(damage.shield_recharge_ms / SHIELD_TAU_DIVISOR));
        push(g, Value::Tuple(vec![fraction, tau]))
    } else {
        fraction
    };
    let armor = push(g, Value::Float(damage.armor));
    let structure = push(g, Value::Float(damage.hull));
    push(g, Value::Tuple(vec![shield, armor, structure]))
}
fn missile_slim(g: &mut Graph, slim: &MissileSlim) -> NodeId {
    let mut fields = Vec::with_capacity(5);
    for (name, value) in [
        (b"itemID".as_slice(), slim.item_id),
        (b"typeID", u64::from(slim.type_id)),
        (b"ownerID", slim.owner_id),
        (b"sourceShipID", slim.source_ship),
        (b"sourceModuleID", slim.source_module),
    ] {
        let k = key(g, name);
        let v = int(g, value);
        fields.push((k, v));
    }
    instance(g, b"foo.SlimItem", fields)
}
fn dummy_slim(g: &mut Graph, slim: &DummySlim) -> NodeId {
    let mut fields = Vec::with_capacity(4);
    for (name, value) in [(b"itemID".as_slice(), slim.item_id), (b"typeID", u64::from(slim.type_id)), (b"ownerID", slim.owner_id)] {
        let k = key(g, name);
        let v = int(g, value);
        fields.push((k, v));
    }
    let k = key(g, b"name");
    let v = push(g, Value::Unicode(slim.name.clone()));
    fields.push((k, v));
    instance(g, b"foo.SlimItem", fields)
}

/// The stream record for one ball.
pub(crate) fn stream_ball(ball: &Ball) -> stream::Ball {
    let mode = match ball.mode {
        Mode::Goto => stream::Mode::Goto(ball.goal),
        Mode::Follow { target, range } => stream::Mode::Follow { target, range },
        Mode::Orbit { target, range } => stream::Mode::Orbit { target, range },
        Mode::Stop => stream::Mode::Stop,
        Mode::Warp { min_range, factor } => stream::Mode::Warp {
            destination: ball.goal,
            effect_stamp: ball.effect_stamp,
            total_distance: ball.warp_distance,
            minimum_range: min_range,
            warp_factor: factor,
        },
        Mode::Rigid => stream::Mode::Rigid,
        Mode::Missile { target, range, owner } => stream::Mode::Missile {
            target,
            range,
            owner,
            effect_stamp: ball.effect_stamp,
            destination: ball.goal,
        },
    };
    let rigid = matches!(ball.mode, Mode::Rigid);
    stream::Ball {
        id: ball.id,
        radius: ball.radius,
        position: ball.position,
        flags: ball.flags,
        dynamics: (!rigid).then(|| Dynamics {
            mass: ball.mass,
            cloaked: ball.cloaked,
            harmonic: if ball.harmonic == 0 { NO_HARMONIC } else { ball.harmonic },
            corporation: ball.corporation,
            alliance: ball.alliance,
        }),
        free: ball.is_free().then(|| FreeMotion {
            max_velocity: ball.max_velocity,
            velocity: ball.velocity,
            agility: ball.agility,
            speed_fraction: ball.speed_fraction,
        }),
        formation: NO_FORMATION,
        mode,
        miniballs: Vec::new(),
    }
}
fn encode_stream(kind: StateKind, tick: i32, balls: Vec<stream::Ball>, limits: Limits) -> Result<Vec<u8>> {
    let state = State { kind, tick, balls };
    Ok(stream::encode_state(
        &state,
        // The reply budget may exceed what one stream may carry.
        StateLimits {
            bytes: limits.bytes.min(stream::MAX_STATE_BYTES),
            balls: limits.container_items.min(stream::MAX_STATE_BALLS),
        },
    )?)
}

/// One action of a same-tick update: its method and arguments.
pub(crate) enum Action {
    SetState { bag: Graph },
    AddBalls { chunk: Graph },
    RemoveBalls { ids: Vec<i64> },
    GotoDirection { id: i64, direction: [f64; 3] },
    GotoPoint { id: i64, point: [f64; 3] },
    /// `WarpTo(id, x, y, z, minRange, warpFactor)` ("Lddd|di", 2014 Thunkers.cpp:218).
    WarpTo { id: i64, point: [f64; 3], min_range: f64, factor: i64 },
    EntityWarpIn { id: i64, point: [f64; 3], factor: i64 },
    SetBallPosition { id: i64, point: [f64; 3] },
    SetBallVelocity { id: i64, velocity: [f64; 3] },
    FollowBall { id: i64, target: i64, range: f32 },
    Orbit { id: i64, target: i64, range: f32 },
    Stop { id: i64 },
    SetSpeedFraction { id: i64, fraction: f32 },
    /// `OnSpecialFX(shipID, moduleID, moduleTypeID, targetID, otherTypeID, area,
    /// guid, isOffensive, start, active)`: michelle runs it from the update itself
    /// (Park.nonDestinyCriticalFunctions, 00318:599 constants 13-19) and the FX
    /// sequencer starts `guid` when `start` is 1, as a toggle while `active` is 1
    /// (00042:272-320). The client stops the warp tunnel itself when its ship leaves
    /// warp (effects.Warping.WarpLoop, 00630:265).
    SpecialFx { ship: i64, target: Option<i64>, guid: &'static [u8], start: bool, active: bool },
    /// `OnDamageStateChange(shipID, damageState)`: a ball's new damage tuple, run
    /// straight from the update (a non-critical function, 00318:599, 1243-1253).
    DamageStateChange { id: i64, damage: ShipDamage },
    /// A module's effect, the same call with its module and timing (see `ModuleFx`).
    ModuleFx(ModuleFx),
    /// `SetMaxSpeed(ballID, speed)` and `SetBallMass(ballID, mass)`: Destiny's own
    /// methods ("Lf" and "Ld", 2014 Thunkers.cpp:343-358, 429-444), which michelle
    /// runs by name from an update (`getattr(self, funcName)`, 00318:994-1011).
    SetMaxSpeed { id: i64, speed: f32 },
    SetBallMass { id: i64, mass: f64 },
    /// `SetBallAgility`, `SetBallFree` and `SetBallRigid`: a tractor beam takes hold of a
    /// fixed ball, and lets it go.
    SetBallAgility { id: i64, agility: f64 },
    SetBallFree { id: i64, free: bool },
    SetBallRigid { id: i64 },
    /// `CloakBall(id, mode, range)` and `UncloakBall(id)`, for the ship's own pilot.
    CloakBall { id: i64, range: f64 },
    UncloakBall { id: i64 },
    /// `TerminalExplosion(ballID)`: a ball removed in the same update explodes
    /// (michelle marks every RemoveBalls ID named by one as terminal,
    /// 00318:1004-1008, 1140-1149; only the first argument is read, 00318:1022).
    TerminalExplosion { id: i64 },
    /// `OnSlimItemChange(itemID, newSlim)`: michelle replaces the ball's slim and
    /// tells its bracket (a non-critical function run from the update, 00318:599,
    /// 1192-1200), as when a wreck is emptied or a container abandoned.
    SlimItemChange { slim: DebrisSlim },
    /// The same for a pilot's ship, as when their security status changes: overviews
    /// colour it by its slim's (00006:724-733).
    ShipSlimChange { slim: ShipSlim },
}
/// `OnSpecialFX(shipID, moduleID, moduleTypeID, targetID, otherTypeID, area, guid,
/// isOffensive, start, active, duration, repeat, startTime)` (00042:272; michelle
/// forwards it, 00318:1262-1269): the FX sequencer runs `guid` on the module's own
/// turret or hull, repeating every `duration` ms for `repeat` more triggers
/// (00042:272-375). `otherTypeID` is the loaded charge (a laser's crystal colours
/// its beam, 00285:7-87).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleFx {
    pub ship: i64,
    pub module: u64,
    pub module_type: u32,
    pub target: Option<i64>,
    pub other_type: Option<u32>,
    pub guid: Box<[u8]>,
    pub offensive: bool,
    pub start: bool,
    pub active: bool,
    pub duration_ms: f64,
    pub repeat: i64,
    pub start_time: i64,
}
/// The warp tunnel and "Warp Drive Active" indication (`effects.Warping`, 00630).
pub(crate) const FX_WARPING: &[u8] = b"effects.Warping";
/// A jettison from the ship: a ship effect positioned on its ball, playing
/// `res:/Model/Effect3/Jettison.red` (00945:158-163).
pub(crate) const FX_JETTISON: &[u8] = b"effects.Jettison";
/// A ship fading out of sight, and back.
pub(crate) const FX_CLOAK: &[u8] = b"effects.Cloak";
pub(crate) const FX_UNCLOAK: &[u8] = b"effects.Uncloak";
/// `CloakBall`'s mode.
const CLOAKED: i64 = 1;
/// A ship leaving through a gate: `ballIDs = (shipID, targetID)`, plays the gate's
/// activation and hides the ship after 880 ms; a one-shot (00541:61-98,
/// 00945:200-206). For one's own ship spaceMgr prints "Jumping to ..." from the
/// target gate's `jumps` (00888:290-298).
pub(crate) const FX_JUMP_OUT: &[u8] = b"effects.JumpOut";
/// A ship arriving through a gate grows from 0.5 % (00541:51-57, 00945:193-199).
pub(crate) const FX_JUMP_IN: &[u8] = b"effects.JumpIn";
/// A gate's activation animation and jump sound (00541:124-143, 00945:144-150).
pub(crate) const FX_GATE_ACTIVITY: &[u8] = b"effects.GateActivity";
fn embed(g: &mut Graph, sub: &Graph) -> NodeId {
    let offset = g.nodes.len();
    for node in &sub.nodes {
        g.nodes.push(shift(node, offset));
    }
    offset + sub.root
}
/// Re-base a value's node references by `offset` (a graph appended to another).
fn shift(value: &Value, offset: usize) -> Value {
    let s = |n: &NodeId| *n + offset;
    match value {
        Value::Tuple(v) => Value::Tuple(v.iter().map(s).collect()),
        Value::List(v) => Value::List(v.iter().map(s).collect()),
        Value::Dict(v) => Value::Dict(v.iter().map(|(a, b)| (s(a), s(b))).collect()),
        Value::Instance { class, state } => Value::Instance { class: s(class), state: s(state) },
        Value::Reduce { data, list, dict } => Value::Reduce {
            data: s(data),
            list: list.iter().map(s).collect(),
            dict: dict.iter().map(|(a, b)| (s(a), s(b))).collect(),
        },
        Value::NewObj { data, list, dict } => Value::NewObj {
            data: s(data),
            list: list.iter().map(s).collect(),
            dict: dict.iter().map(|(a, b)| (s(a), s(b))).collect(),
        },
        Value::Callback { data } => Value::Callback { data: s(data) },
        Value::DbRow { descriptor, packed, objects } => Value::DbRow {
            descriptor: s(descriptor),
            packed: packed.clone(),
            objects: objects.iter().map(s).collect(),
        },
        other => other.clone(),
    }
}
/// `DoDestinyUpdate` arguments: `([(tick, (method, args)), ...], waitForBubble)`.
pub(crate) fn destiny_update(tick: i32, actions: &[Action], limits: Limits) -> Result<Graph> {
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let stamp = push(&mut g, Value::Int(i64::from(tick)));
    let mut entries = Vec::with_capacity(actions.len());
    for action in actions {
        let f = |g: &mut Graph, v: f64| push(g, Value::Float(v));
        let i = |g: &mut Graph, v: i64| push(g, Value::Int(v));
        let (name, args): (&[u8], Vec<NodeId>) = match action {
            Action::SetState { bag } => (b"SetState", vec![embed(&mut g, bag)]),
            Action::AddBalls { chunk } => (b"AddBalls", vec![embed(&mut g, chunk)]),
            Action::RemoveBalls { ids } => {
                let ids = ids.iter().map(|id| i(&mut g, *id)).collect();
                (b"RemoveBalls", vec![push(&mut g, Value::List(ids))])
            }
            Action::GotoDirection { id, direction: [x, y, z] } => {
                (b"GotoDirection", vec![i(&mut g, *id), f(&mut g, *x), f(&mut g, *y), f(&mut g, *z)])
            }
            Action::GotoPoint { id, point: [x, y, z] } => {
                (b"GotoPoint", vec![i(&mut g, *id), f(&mut g, *x), f(&mut g, *y), f(&mut g, *z)])
            }
            Action::WarpTo { id, point: [x, y, z], min_range, factor } => (
                b"WarpTo",
                vec![
                    i(&mut g, *id),
                    f(&mut g, *x),
                    f(&mut g, *y),
                    f(&mut g, *z),
                    f(&mut g, *min_range),
                    i(&mut g, *factor),
                ],
            ),
            Action::EntityWarpIn { id, point: [x, y, z], factor } => (
                b"EntityWarpIn", vec![i(&mut g, *id), f(&mut g, *x), f(&mut g, *y), f(&mut g, *z), i(&mut g, *factor)],
            ),
            Action::SetBallPosition { id, point: [x, y, z] } => (
                b"SetBallPosition", vec![i(&mut g, *id), f(&mut g, *x), f(&mut g, *y), f(&mut g, *z)],
            ),
            Action::SetBallVelocity { id, velocity: [x, y, z] } => (
                b"SetBallVelocity", vec![i(&mut g, *id), f(&mut g, *x), f(&mut g, *y), f(&mut g, *z)],
            ),
            Action::FollowBall { id, target, range } => (
                b"FollowBall",
                vec![i(&mut g, *id), i(&mut g, *target), f(&mut g, f64::from(*range))],
            ),
            Action::Orbit { id, target, range } => (
                b"Orbit",
                vec![i(&mut g, *id), i(&mut g, *target), f(&mut g, f64::from(*range))],
            ),
            Action::Stop { id } => (b"Stop", vec![i(&mut g, *id)]),
            Action::SetSpeedFraction { id, fraction } => (
                b"SetSpeedFraction",
                vec![i(&mut g, *id), f(&mut g, f64::from(*fraction))],
            ),
            Action::SpecialFx { ship, target, guid, start, active } => {
                (b"OnSpecialFX", special_fx_fields(&mut g, *ship, *target, guid, *start, *active))
            }
            Action::DamageStateChange { id, damage } => {
                (b"OnDamageStateChange", vec![i(&mut g, *id), damage_entry(&mut g, *damage)])
            }
            Action::ModuleFx(fx) => {
                let none = push(&mut g, Value::None);
                let area = push(&mut g, Value::List(Vec::new()));
                let optional = |g: &mut Graph, v: Option<i64>| v.map_or(none, |v| i(g, v));
                let module = i(&mut g, i64::try_from(fx.module).unwrap_or(i64::MAX));
                (
                    b"OnSpecialFX",
                    vec![
                        i(&mut g, fx.ship),
                        module,
                        i(&mut g, i64::from(fx.module_type)),
                        optional(&mut g, fx.target),
                        optional(&mut g, fx.other_type.map(i64::from)),
                        area,
                        push(&mut g, Value::Bytes(fx.guid.to_vec())),
                        i(&mut g, i64::from(fx.offensive)),
                        i(&mut g, i64::from(fx.start)),
                        i(&mut g, i64::from(fx.active)),
                        f(&mut g, fx.duration_ms),
                        i(&mut g, fx.repeat),
                        i(&mut g, fx.start_time),
                    ],
                )
            }
            Action::SetMaxSpeed { id, speed } => (b"SetMaxSpeed", vec![i(&mut g, *id), f(&mut g, f64::from(*speed))]),
            Action::SetBallMass { id, mass } => (b"SetBallMass", vec![i(&mut g, *id), f(&mut g, *mass)]),
            Action::SetBallAgility { id, agility } => (b"SetBallAgility", vec![i(&mut g, *id), f(&mut g, *agility)]),
            Action::SetBallFree { id, free } => (b"SetBallFree", vec![i(&mut g, *id), i(&mut g, i64::from(*free))]),
            Action::SetBallRigid { id } => (b"SetBallRigid", vec![i(&mut g, *id)]),
            Action::CloakBall { id, range } => (b"CloakBall", vec![i(&mut g, *id), i(&mut g, CLOAKED), f(&mut g, *range)]),
            Action::UncloakBall { id } => (b"UncloakBall", vec![i(&mut g, *id)]),
            Action::TerminalExplosion { id } => (b"TerminalExplosion", vec![i(&mut g, *id)]),
            Action::SlimItemChange { slim } => {
                let item = int(&mut g, slim.item_id);
                (b"OnSlimItemChange", vec![item, debris_slim(&mut g, slim)])
            }
            Action::ShipSlimChange { slim } => {
                let item = int(&mut g, slim.item_id);
                (b"OnSlimItemChange", vec![item, ship_slim(&mut g, slim)])
            }
        };
        let name = push(&mut g, Value::Bytes(name.to_vec()));
        let args = push(&mut g, Value::Tuple(args));
        let call = push(&mut g, Value::Tuple(vec![name, args]));
        entries.push(push(&mut g, Value::Tuple(vec![stamp, call])));
    }
    let list = push(&mut g, Value::List(entries));
    let wait = push(&mut g, Value::Bool(false));
    g.root = push(&mut g, Value::Tuple(vec![list, wait]));
    encode_legacy(&g, limits)?;
    Ok(g)
}

fn special_fx_fields(g: &mut Graph, ship: i64, target: Option<i64>, guid: &[u8], start: bool, active: bool) -> Vec<NodeId> {
    let i = |g: &mut Graph, value| push(g, Value::Int(value));
    let none = push(g, Value::None);
    let area = push(g, Value::List(Vec::new()));
    let target = target.map_or(none, |target| i(g, target));
    vec![
        i(g, ship), none, none, target, none, area,
        push(g, Value::Bytes(guid.to_vec())), i(g, 0),
        i(g, i64::from(start)), i(g, i64::from(active)),
    ]
}

pub(super) fn jump_out_arguments(ship: i64, gate: i64) -> Graph {
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let args = special_fx_fields(&mut g, ship, Some(gate), FX_JUMP_OUT, true, false);
    g.root = push(&mut g, Value::Tuple(args));
    g
}

/// A ship's or a scenery body's slim facts.
#[derive(Clone, Copy)]
pub(crate) enum SlimRef<'a> {
    Ship(&'a ShipSlim),
    Fixed(&'a FixedSlim),
    Encounter(&'a EncounterSlim),
    Dummy(&'a DummySlim),
    Missile(&'a MissileSlim),
    Debris(&'a DebrisSlim),
}
/// One non-global ball a bag or chunk carries: ships and scenery alike, with their
/// slim facts and damage (none for a missile).
pub(crate) struct BallView<'a> {
    pub ball: &'a Ball,
    pub slim: SlimRef<'a>,
    pub damage: Option<ShipDamage>,
}
/// The slims and the damage dict of `views`, appended to `slims` and `damage`.
fn view_slims(
    g: &mut Graph,
    views: &[BallView<'_>],
    slims: &mut Vec<NodeId>,
    damage: &mut Vec<(NodeId, NodeId)>,
    limits: Limits,
) -> Result<()> {
    for view in views {
        let (slim, item) = match view.slim {
            SlimRef::Ship(slim) => (ship_slim(g, slim), slim.item_id),
            SlimRef::Fixed(slim) => (fixed_slim(g, slim, limits)?, slim.item_id),
            SlimRef::Encounter(prop) => (
                fixed_slim_with_placement(g, &prop.fixed, Some(prop), limits)?,
                prop.fixed.item_id,
            ),
            SlimRef::Dummy(slim) => (dummy_slim(g, slim), slim.item_id),
            SlimRef::Missile(slim) => (missile_slim(g, slim), slim.item_id),
            SlimRef::Debris(slim) => (debris_slim(g, slim), slim.item_id),
        };
        slims.push(slim);
        if let Some(state) = view.damage {
            let k = int(g, item);
            let v = damage_entry(g, state);
            damage.push((k, v));
        }
    }
    Ok(())
}
/// SetState's bag for a pilot whose ship is `ego`: every global body, and the
/// non-global balls of the ego's bubble (`views`, the ego among them).
pub(crate) fn set_state_bag(
    tick: i32,
    statics: &SystemStatics,
    views: &[BallView<'_>],
    ego: u64,
    limits: Limits,
    aggression: &[(u64, Vec<crucysian_storage::aggression::Aggression>)],
) -> Result<Graph> {
    let mut balls: Vec<stream::Ball> = statics.balls.iter().map(stream_ball).collect();
    balls.extend(views.iter().map(|s| stream_ball(s.ball)));
    let state = encode_stream(StateKind::Full, tick, balls, limits)?;
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let mut slims = Vec::with_capacity(statics.slims.len() + views.len());
    for slim in &statics.slims {
        slims.push(fixed_slim(&mut g, slim, limits)?);
    }
    let mut damage = Vec::with_capacity(views.len());
    view_slims(&mut g, views, &mut slims, &mut damage, limits)?;
    let drones = embed(&mut g, &rowset(&DRONE_COLUMNS, Vec::new(), limits)?);
    let sol = {
        let mut fields = Vec::with_capacity(3);
        for (name, value) in [
            (b"itemID".as_slice(), statics.system_id()),
            (b"typeID", u64::from(TYPE_SOLAR_SYSTEM)),
            (b"locationID", statics.rows.constellation_id),
        ] {
            let k = key(&mut g, name);
            let v = int(&mut g, value);
            fields.push((k, v));
        }
        instance(&mut g, b"util.KeyVal", fields)
    };
    let mut fields = Vec::with_capacity(9);
    let aggressors = aggression_dict(&mut g, aggression);
    fields.push((key(&mut g, b"aggressors"), aggressors));
    let entries: Vec<(&[u8], Value)> = vec![
        (b"state", Value::Bytes(state)),
        (b"ego", Value::Int(i64::try_from(ego)?)),
        (b"slims", Value::List(slims)),
        (b"damageState", Value::Dict(damage)),
        (b"effectStates", Value::List(Vec::new())),
        (b"allianceBridges", Value::List(Vec::new())),
    ];
    for (name, value) in entries {
        let k = key(&mut g, name);
        let v = push(&mut g, value);
        fields.push((k, v));
    }
    let k = key(&mut g, b"droneState");
    fields.push((k, drones));
    let k = key(&mut g, b"solItem");
    fields.push((k, sol));
    g.root = instance(&mut g, b"util.KeyVal", fields);
    Ok(g)
}
/// AddBalls' chunk for balls entering pilots' view.
pub(crate) fn add_balls_chunk(tick: i32, views: &[BallView<'_>], limits: Limits) -> Result<Graph> {
    let state = encode_stream(
        StateKind::Balls,
        tick,
        views.iter().map(|s| stream_ball(s.ball)).collect(),
        limits,
    )?;
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let state = push(&mut g, Value::Bytes(state));
    let mut slims = Vec::with_capacity(views.len());
    let mut damage = Vec::with_capacity(views.len());
    view_slims(&mut g, views, &mut slims, &mut damage, limits)?;
    let slims = push(&mut g, Value::List(slims));
    let damage = push(&mut g, Value::Dict(damage));
    g.root = push(&mut g, Value::Tuple(vec![state, slims, damage]));
    Ok(g)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::space::statics::{SceneryTypes, SystemStatics, UndockCatalog};
    use crucysian_protocol::destiny::decode_state;
    use crucysian_simulation::destiny::{FLAG_INTERACTIVE, FLAG_MASSIVE};
    use crucysian_storage::space::{CelestialRow, GateLink, StationRow, SystemStaticRows};

    /// Jita-like rows: a sun, a belt, a gate to 30000144's gate 50000056, and a
    /// station; security 0.9 and the Caldari State.
    pub(crate) fn system_rows() -> SystemStaticRows {
        SystemStaticRows {
            solar_system_id: 30000142,
            constellation_id: 20000020,
            region_id: 10000002,
            security: 0.9,
            faction_id: Some(500001),
            celestials: vec![
                CelestialRow { id: 40009076, type_id: 3796, group_id: 6, radius: 5.131e8, position: [0.0; 3], destination: None },
                CelestialRow { id: 40009077, type_id: 15, group_id: 9, radius: 1.0, position: [1e11, 0.0, 0.0], destination: None },
                CelestialRow {
                    id: 50001248,
                    type_id: 16,
                    group_id: 10,
                    radius: 3532.0,
                    position: [-4.0e12, -7.1e11, -3.9e12],
                    destination: Some(GateLink { system: 30000144, gate: 50000056 }),
                },
            ],
            stations: vec![StationRow { id: 60003760, type_id: 1529, owner_id: 1000035, position: [-1e11, 2e10, 4e11], radius: 15000.0 }],
        }
    }
    pub(crate) fn statics() -> SystemStatics {
        let catalog = UndockCatalog::from_types(vec![(1529, [-170.0, 3217.0, 12112.0], [0.0, 0.0, 1.0])]);
        SystemStatics::prepare(system_rows(), &catalog, &SceneryTypes::target_values()).unwrap()
    }
    pub(crate) fn ship_slim(item_id: u64, character_id: u64) -> ShipSlim {
        ShipSlim {
            item_id,
            type_id: 587,
            character_id,
            corporation_id: 1000044,
            alliance_id: None,
            war_faction_id: None,
            security: 0.0,
            name: "Rifter".into(),
            modules: vec![(1000000007001, 2873), (1000000007002, 3634)],
        }
    }
    /// An instance's fields by name.
    fn fields(g: &Graph, node: NodeId) -> Vec<(Vec<u8>, NodeId)> {
        let Value::Instance { state, .. } = &g.nodes[node] else { panic!("instance") };
        let Value::Dict(items) = &g.nodes[*state] else { panic!("instance state") };
        items
            .iter()
            .map(|(k, v)| match &g.nodes[*k] {
                Value::Bytes(b) => (b.clone(), *v),
                other => panic!("field name {other:?}"),
            })
            .collect()
    }
    fn field(g: &Graph, node: NodeId, name: &[u8]) -> Option<NodeId> {
        fields(g, node).into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    #[test]
    fn set_state_carries_every_ball_its_slims_name_and_decodes_as_the_client_reads() {
        let statics = statics();
        let station = &statics.stations[&60003760];
        assert_eq!(station.undock_point, [-1e11 - 170.0, 2e10 + 3217.0, 4e11 + 12112.0]);
        let mut ball = Ball::free(1000000006889, 50.0, 1.2e6, 300.0, 3.0, station.undock_point, [0.0, 0.0, 300.0], FLAG_MASSIVE | FLAG_INTERACTIVE);
        ball.speed_fraction = 1.0;
        ball.mode = crucysian_simulation::destiny::Mode::Goto;
        ball.goal = [0.0, 0.0, 1e17];
        let slim = ship_slim(1000000006889, 90000001);
        let sentry = &statics.scenery[1];
        let views = [
            BallView { ball: &ball, slim: SlimRef::Ship(&slim), damage: Some(ShipDamage::whole(625000.0)) },
            BallView { ball: &sentry.ball, slim: SlimRef::Fixed(&sentry.slim), damage: Some(sentry.damage) },
        ];
        // The configured reply budget (32 MiB) is larger than one stream may be.
        let limits = Limits { bytes: 32 * 1024 * 1024, ..Limits::default() };
        let bag = set_state_bag(1234, &statics, &views, 1000000006889, limits, &[]).unwrap();
        let update = destiny_update(1234, &[Action::SetState { bag: bag.clone() }], limits).unwrap();
        encode_legacy(&update, limits).unwrap();
        // The bag's stream holds the 4 global balls, then the ship and the sentry.
        let bag_field = |name: &[u8]| field(&bag, bag.root, name).unwrap();
        let Value::Bytes(stream) = &bag.nodes[bag_field(b"state")] else { panic!("state") };
        let decoded = decode_state(stream, StateLimits { bytes: stream::MAX_STATE_BYTES, balls: 100 }).unwrap();
        assert_eq!(decoded.tick, 1234);
        let ids: Vec<i64> = decoded.balls.iter().map(|b| b.id).collect();
        assert_eq!(ids, vec![40009076, 40009077, 50001248, 60003760, 1000000006889, sentry.ball.id]);
        assert!(decoded.balls[4].free.is_some() && decoded.balls[0].free.is_none());
        let Value::List(slims) = &bag.nodes[bag_field(b"slims")] else { panic!("slims") };
        assert_eq!(slims.len(), ids.len(), "every ball has a slim item (BallNotInPark otherwise)");
        assert!(matches!(&bag.nodes[bag_field(b"ego")], Value::Int(1000000006889)));
        // The gate's jumps: one row (toCelestialID, locationID).
        let jumps = field(&bag, slims[2], b"jumps").expect("gate jumps");
        let expected = rowset(&JUMP_COLUMNS, vec![vec![Cell::Int(50000056), Cell::Int(30000144)]], limits).unwrap();
        let embedded = Graph { root: jumps, nodes: bag.nodes.clone() };
        assert_eq!(encode_legacy(&embedded, limits).unwrap(), encode_legacy(&expected, limits).unwrap());
        assert!(field(&bag, slims[0], b"jumps").is_none(), "only gates have jumps");
        // The ship's modules are (moduleID, typeID) pairs.
        let Value::List(modules) = &bag.nodes[field(&bag, slims[4], b"modules").unwrap()] else { panic!("modules") };
        let pairs: Vec<(i64, i64)> = modules
            .iter()
            .map(|m| match &bag.nodes[*m] {
                Value::Tuple(v) if v.len() == 2 => match (&bag.nodes[v[0]], &bag.nodes[v[1]]) {
                    (Value::Int(a), Value::Int(b)) => (*a, *b),
                    other => panic!("module pair {other:?}"),
                },
                other => panic!("module {other:?}"),
            })
            .collect();
        assert_eq!(pairs, vec![(1000000007001, 2873), (1000000007002, 3634)]);
        // Scenery has no name, so the client names it by type (00318:782-785, 00784:362-367).
        assert!(field(&bag, slims[5], b"name").is_none());
        assert!(matches!(&bag.nodes[field(&bag, slims[5], b"ownerID").unwrap()], Value::Int(500001)));
        let Value::Dict(damage) = &bag.nodes[bag_field(b"damageState")] else { panic!("damage") };
        assert_eq!(damage.len(), 2, "the ship and the sentry");
    }

    #[test]
    fn a_jump_out_names_its_gate_as_the_effect_target() {
        let limits = Limits::default();
        let update = destiny_update(
            7,
            &[Action::SpecialFx { ship: 1000000006889, target: Some(50001248), guid: FX_JUMP_OUT, start: true, active: false }],
            limits,
        )
        .unwrap();
        // ([(7, ('OnSpecialFX', args))], False)
        let Value::Tuple(root) = &update.nodes[update.root] else { panic!("root") };
        let Value::List(entries) = &update.nodes[root[0]] else { panic!("entries") };
        let Value::Tuple(entry) = &update.nodes[entries[0]] else { panic!("entry") };
        let Value::Tuple(call) = &update.nodes[entry[1]] else { panic!("call") };
        let Value::Tuple(args) = &update.nodes[call[1]] else { panic!("args") };
        let ints: Vec<Option<i64>> = args
            .iter()
            .map(|a| match &update.nodes[*a] {
                Value::Int(v) => Some(*v),
                _ => None,
            })
            .collect();
        // shipID, moduleID, moduleTypeID, targetID, otherTypeID, area, guid, isOffensive, start, active
        assert_eq!(ints, vec![Some(1000000006889), None, None, Some(50001248), None, None, None, Some(0), Some(1), Some(0)]);
        assert!(matches!(&update.nodes[args[6]], Value::Bytes(b) if b == b"effects.JumpOut"));
    }
}
