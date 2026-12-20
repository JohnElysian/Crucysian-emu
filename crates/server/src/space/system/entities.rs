//! AI sets targets and orders movement. Seats, locks, weapons, and damage are
//! the same paths that player commands drive.
use super::{Action, Owner, Seat, SeatEntry, SystemTask, Timer, id, law::{NPC_WARP_FACTOR, SECOND}, police::CUSTOMS_POST, surface_distance};
use super::super::{npc::{CAPTAIN, COMMANDER, CONCORD, NpcType}, statics::FixedSlim};
use super::losses::Cause;
use crucysian_storage::missions::Installations;
use crate::space::combat::{activation::{REPEAT_FOREVER, ticks}, targeting::Lock};
use anyhow::{Context, Result};
use crucysian_domain::ids::{MAX_GATE_PATROLS, gate_patrol_id, next_transient_id};
use crucysian_simulation::destiny::{Ball, FLAG_INTERACTIVE, FLAG_MASSIVE, Mode, Vector, normalize};
use crucysian_storage::{docked_capsule::CAPSULE_TYPE, npc_bounties::BountyKill};
use std::{collections::{BTreeMap, BTreeSet, VecDeque}, sync::Arc};
use tokio::sync::oneshot;

const SENTRY_SWITCH: i64 = 40 * SECOND;
const WAVE_PAUSE: u64 = 10;
const NPC_SPAWN_MIN_M: f64 = 10_000.0;
const NPC_SPAWN_MAX_M: f64 = 20_000.0;
const FLEET_ARRIVAL_MIN_M: f64 = 15_000.0;
const FLEET_ARRIVAL_MAX_M: f64 = 25_000.0;
const FLEET_WARP_STAGING_M: f64 = 1_000_000.0;
const ARRIVAL_EPSILON_M: f64 = 100.0;
const RECENT_ATTACKERS: usize = 4;
/// How far from a criminal a CONCORD ship lands.
pub(super) const CONCORD_LANDING_M: f64 = 15_000.0;
/// How long all the CONCORD ships on a criminal take to destroy it, and how long
/// they hold back for that (remote repairs cannot outlast them).
const CONCORD_KILL_SECONDS: f64 = 20.0;
const CONCORD_PATIENCE: i64 = 30 * SECOND;
/// Keep one large developer spawn from monopolizing the system's owner.
const GM_SPAWN_PER_TURN: usize = 32;
/// Gate patrols start on separate bearings and use distinct orbit radii: CONCORD's
/// three, then the customs' two.
const GATE_ORBITS: [(f32, Vector); MAX_GATE_PATROLS] = [
    (18_000.0, [0.0, 1.0, 0.0]),
    (24_000.0, [-1.0, 0.0, 0.0]),
    (30_000.0, [0.0, 0.0, -1.0]),
    (12_000.0, [0.0, 0.0, 1.0]),
    (36_000.0, [1.0, 0.0, 0.0]),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Gm,
    Mission { ticket:i64, room:usize, slot:u8, acquire:Option<u32>, orbit:Option<u32> },
    Installation { ticket: i64, slot: u8 },
    Wave { character: u64 },
    Concord { character: u64 },
    Belt { belt: u64, slot: usize },
    /// One of the local faction's ships, hunting this pilot.
    Hunter { character: u64 },
    Sentry,
    /// A ship of CONCORD's or the customs' on watch, orbiting `gate` at its place in
    /// `GATE_ORBITS`. It attacks whom the law wants on its grid.
    GatePatrol { gate: i64, post: usize },
}

pub(in crate::space) enum Operation {
    Spawn { types: Vec<Arc<NpcType>>, warp: bool },
    Waves(Vec<Vec<Arc<NpcType>>>),
    Concord,
    Clear,
    ClearWrecks,
    Nuke,
    Teleport(i64),
    Speed(f64),
    Boom,
}

pub(super) struct Entity {
    pub(super) slim: FixedSlim,
    pub(super) kind: Kind,
    ty: Arc<NpcType>,
    home: Vector,
    assigned: Option<i64>,
    recent: VecDeque<i64>,
    target: Option<i64>,
    targeted_at: i64,
    timer: Option<u64>,
    returning: bool,
    leaving: bool,
    /// When each of its chancy effects may next be tried.
    tries: BTreeMap<u64, i64>,
}

impl Entity {
    fn active(&self) -> bool {
        !matches!(self.kind, Kind::Installation { .. }) || !self.ty.profile.modules.is_empty()
    }
    /// A gun or a ship that acts on the law where it stands.
    fn guards(&self) -> bool { matches!(self.kind, Kind::Sentry | Kind::GatePatrol { .. }) }
    fn concord_ship(&self) -> bool { self.slim.owner_id == CONCORD && self.kind != Kind::Sentry }
    /// How likely a customs officer is to find contraband.
    pub(super) fn detection(&self) -> f64 { self.ty.detection }
    pub(super) fn scan_chance(&self) -> f64 { self.ty.scan_chance }
    pub(super) fn faction_loss(&self) -> f64 { self.ty.faction_loss }
}

struct Wave {
    ship: u64,
    stages: VecDeque<Vec<Arc<NpcType>>>,
    live: BTreeSet<i64>,
    seq: u64,
}
struct PendingSpawn {
    ship: u64,
    center: Vector,
    warp: bool,
    remaining: std::vec::IntoIter<Arc<NpcType>>,
    placed: usize,
    reply: oneshot::Sender<Result<String, &'static str>>,
}

#[derive(Default)]
pub(super) struct Entities {
    pub(super) by_ball: BTreeMap<i64, Entity>,
    by_bubble: BTreeMap<u64, BTreeSet<i64>>,
    engaging: BTreeMap<i64, BTreeSet<i64>>,
    wakes: BTreeSet<i64>,
    warps: Vec<(i64, Vector)>,
    waves: BTreeMap<u64, Wave>,
    gm_count: usize,
    pending_spawn: Option<PendingSpawn>,
}

fn forget(index: &mut BTreeMap<i64, BTreeSet<i64>>, key: i64, ball: i64) {
    if let std::collections::btree_map::Entry::Occupied(mut entry) = index.entry(key) {
        entry.get_mut().remove(&ball);
        if entry.get().is_empty() { entry.remove(); }
    }
}

fn distance_sq(a: Vector, b: Vector) -> f64 {
    a.into_iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum()
}

impl SystemTask {
    pub(super) fn install_gate_security(&mut self) -> Result<()> {
        let statics = Arc::clone(&self.statics);
        for gun in &statics.sentries {
            // Synthetic parks use an empty catalog. The main startup checks all
            // required sentry templates when preparing the catalog.
            if let Some(ty) = self.npc_catalog.get(gun.type_id) {
                self.install_entity(gun.ball_id, gun.owner_id, ty, Kind::Sentry, gun.position, None)?;
            }
        }
        // The local high-security gate watch is a separate presence from the
        // criminal-response fleet: it attacks the criminals it sees, and an offense
        // also launches that fleet.
        if self.high_security() {
            let concord = [CAPTAIN, CAPTAIN, COMMANDER].map(|ty| self.npc_catalog.get(ty).map(|ty| (ty, CONCORD)));
            let faction = statics.rows.faction_id;
            let customs = faction.and_then(|faction| self.npc_catalog.forces.get(&faction)).map(|forces| forces.customs.clone()).unwrap_or_default();
            let customs: Vec<_> = customs.into_iter().map(|ty| { let owner = self.npc_catalog.owner(&ty, faction); (ty, owner) }).collect();
            let mut posts: Vec<_> = concord.into_iter().enumerate().filter_map(|(post, ship)| Some((post, ship?))).collect();
            posts.extend((CUSTOMS_POST..MAX_GATE_PATROLS).zip(customs));
            let mut gates: Vec<_> = statics.gates.values().collect();
            gates.sort_unstable_by_key(|gate| gate.id);
            for gate in gates {
                let gate_id = i64::try_from(gate.id)?;
                for &(index, (ref ty, owner)) in &posts {
                    let (range, direction) = GATE_ORBITS[index];
                    let ball = gate_patrol_id(gate_id, index).context("gate patrol ID unavailable")?;
                    let distance = gate.radius + f64::from(ty.radius + range);
                    let home = std::array::from_fn(|axis| gate.position[axis] + direction[axis] * distance);
                    let mut body = Ball::free(ball, ty.radius, ty.mass, ty.speed, ty.agility,
                        home, [0.0; 3], FLAG_MASSIVE | FLAG_INTERACTIVE);
                    body.corporation = i32::try_from(owner)?;
                    self.park.add(body)?;
                    self.park.orbit(ball, gate_id, range)?;
                    self.park.set_speed_fraction(ball, ty.cruise)?;
                    let kind = Kind::GatePatrol { gate: gate_id, post: index };
                    self.install_entity(ball, owner, Arc::clone(ty), kind, home, None)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn random_point(&mut self, center: Vector, distance: f64) -> Vector {
        let z = self.combat.rng.next_f64() * 2.0 - 1.0;
        let angle = self.combat.rng.next_f64() * std::f64::consts::TAU;
        let across = (1.0 - z * z).max(0.0).sqrt() * distance;
        [center[0] + across * angle.cos(), center[1] + across * angle.sin(), center[2] + z * distance]
    }
    pub(super) fn install_entity(
        &mut self, ball: i64, owner: u64, ty: Arc<NpcType>, kind: Kind, home: Vector, assigned: Option<i64>,
    ) -> Result<()> {
        // The client sees the hull as the module (00578:75, 00391:64,
        // 00183:342). Internally each effect needs an independent cycle and a
        // source identity for other ships' incoming modifier sets.
        let mut profile = ty.profile.clone();
        let mut modules = BTreeMap::new();
        for (_, mut module) in std::mem::take(&mut profile.modules) {
            let key = next_transient_id().context("entity effect ID exhausted")? as u64;
            module.item = key;
            modules.insert(key, module);
        }
        profile.modules = modules;
        let seat = Seat::new(Owner::Entity { corporation: owner }, SeatEntry::whole(Arc::new(profile)), self.now)?;
        // `corpID` only for an owning corporation: the client names an attacker by
        // its corporation's ticker unless `util.IsNPC` (00028:686-689, 00682:1129),
        // and the system owner 1 is neither (run 8: KeyError RecordNotFound 1).
        let corporation_id = crucysian_domain::ids::is_npc_corporation(owner).then_some(owner);
        let slim = FixedSlim { item_id: ball as u64, type_id: ty.id, group_id: ty.group, owner_id: owner, corporation_id, jumps: None };
        self.combat.seats.insert(ball, seat);
        self.entities.by_ball.insert(ball, Entity {
            slim, kind, ty, home, assigned, recent: VecDeque::new(), target: None,
            targeted_at: 0, timer: None, returning: false, leaving: false, tries: BTreeMap::new(),
        });
        if self.entities.by_ball[&ball].active() && let Some(bubble) = self.park.bubble_of(ball) {
            self.entities.by_bubble.entry(bubble).or_default().insert(ball);
        }
        if matches!(kind, Kind::Gm | Kind::Wave { .. }) { self.entities.gm_count += 1; }
        Ok(())
    }
    pub(super) fn add_entity(
        &mut self, ty: Arc<NpcType>, kind: Kind, position: Vector, landing: Option<Vector>, assigned: Option<i64>,
    ) -> Result<i64> {
        let ball = next_transient_id().context("entity ID exhausted")?;
        let owner = self.npc_catalog.owner(&ty, self.statics.rows.faction_id);
        let mut body = Ball::free(ball, ty.radius, ty.mass, ty.speed, ty.agility, position, [0.0; 3], FLAG_MASSIVE | FLAG_INTERACTIVE);
        body.corporation = i32::try_from(owner).unwrap_or(0);
        // The park's add can fail before anything is installed. Conversely an
        // invalid template or exhausted effect ID rolls the unannounced ball back.
        self.park.add(body)?;
        if let Err(error) = self.install_entity(ball, owner, ty, kind, landing.unwrap_or(position), assigned) {
            self.park.remove(ball);
            return Err(error);
        }
        if let Some(point) = landing {
            if let Err(error) = self.park.entity_warp_in(ball, point, NPC_WARP_FACTOR) {
                self.remove_entity(ball, None);
                return Err(error.into());
            }
            self.entities.warps.push((ball, point));
        }
        self.wake_entity(ball);
        Ok(ball)
    }
    pub(super) fn wake_entity(&mut self, ball: i64) {
        if self.entities.by_ball.get(&ball).is_some_and(Entity::active) { self.entities.wakes.insert(ball); }
    }
    /// A pilot here has broken the law: the grid's sentry guns and CONCORD watch look.
    pub(super) fn wake_guards(&mut self, pilot: i64) {
        if let Some(ids) = self.park.bubble_of(pilot).and_then(|b| self.entities.by_bubble.get(&b)) {
            self.entities.wakes.extend(ids.iter().copied().filter(|id| self.entities.by_ball.get(id).is_some_and(Entity::guards)));
        }
    }
    /// Whether the law sets this guard on the ship.
    fn wanted(&self, entity: &Entity, ship: i64) -> bool {
        match entity.kind {
            Kind::Sentry => self.sentry_target(entity.slim.owner_id, ship),
            Kind::GatePatrol { .. } => self.patrol_target(entity.slim.owner_id, ship),
            _ => false,
        }
    }
    /// The share of its target's whole shield, armor and hull that one volley of a
    /// CONCORD ship takes, so that all of them together destroy any ship in
    /// `CONCORD_KILL_SECONDS`. None once they have been at it longer than
    /// `CONCORD_PATIENCE`, and for everyone else: the guns' own damage lands.
    pub(super) fn concord_volley(&self, ball: i64, target: i64, cycle_ms: f64) -> Option<f64> {
        let entity = self.entities.by_ball.get(&ball).filter(|entity| entity.concord_ship())?;
        if self.now.0.saturating_sub(entity.targeted_at) > CONCORD_PATIENCE { return None; }
        let ships = self.entities.engaging.get(&target).into_iter().flatten()
            .filter(|ball| self.entities.by_ball.get(ball).is_some_and(Entity::concord_ship)).count();
        Some(cycle_ms / 1000.0 / CONCORD_KILL_SECONDS / ships.max(1) as f64)
    }
    pub(super) fn entity_transitions(&mut self, transitions: &[(i64, Option<u64>, Option<u64>)]) {
        // Install all of this wake's membership changes before waking any AI.
        for &(ball, from, to) in transitions {
            if !self.entities.by_ball.get(&ball).is_some_and(Entity::active) { continue; }
            if let Some(from) = from { self.unplace_entity(ball, from); }
            if let Some(to) = to { self.entities.by_bubble.entry(to).or_default().insert(ball); }
            self.wake_entity(ball);
        }
        for &(ball, _, to) in transitions {
            if let Some(affected) = self.entities.engaging.get(&ball) { self.entities.wakes.extend(affected); }
            if !self.ships.contains_key(&(ball as u64)) { continue; }
            if let Some(ids) = to.and_then(|b| self.entities.by_bubble.get(&b)) {
                self.entities.wakes.extend(ids.iter().copied().filter(|id| self.entities.by_ball.get(id).is_some_and(|e| e.target.is_none())));
            }
        }
    }
    fn unplace_entity(&mut self, ball: i64, bubble: u64) {
        if let std::collections::btree_map::Entry::Occupied(mut entry) = self.entities.by_bubble.entry(bubble) {
            entry.get_mut().remove(&ball);
            if entry.get().is_empty() { entry.remove(); }
        }
    }
    pub(super) fn flush_entity_wakes(&mut self) {
        for (ball, point) in std::mem::take(&mut self.entities.warps) {
            if self.park.ball(ball).is_some() {
                self.broadcast(&self.pilots_seeing(ball), &[Action::EntityWarpIn { id: ball, point, factor: NPC_WARP_FACTOR }]);
            }
        }
        for ball in std::mem::take(&mut self.entities.wakes) { self.think_entity(ball); }
    }
    fn schedule_entity(&mut self, ball: i64) {
        let Some(entity) = self.entities.by_ball.get_mut(&ball).filter(|e| e.timer.is_none()) else { return };
        let seq = self.combat.next_seq();
        entity.timer = Some(seq);
        self.combat.schedule(self.after_seconds(1), seq, Timer::Entity { ball, seq });
    }
    pub(super) fn entity_due(&mut self, ball: i64, seq: u64) {
        let Some(entity) = self.entities.by_ball.get_mut(&ball).filter(|e| e.timer == Some(seq)) else { return };
        entity.timer = None;
        self.wake_entity(ball);
    }
    fn candidate(&self, ball: i64, entity: &Entity, target: i64) -> Option<f64> {
        let source = self.park.ball(ball)?;
        let goal = self.park.ball(target)?;
        let ship = self.ships.get(&(target as u64))?;
        if self.park.bubble_of(ball) != self.park.bubble_of(target) || self.park.in_warp(target)
            || self.hidden(target) || ship.jumping || self.departure_in_progress(target) || self.combat.seats.get(&target)?.dying {
            return None;
        }
        let pod = u64::from(ship.slim.type_id) == CAPSULE_TYPE;
        let dist = distance_sq(source.position, goal.position);
        match entity.kind {
            Kind::GatePatrol { .. } => self.wanted(entity, target).then_some(dist),
            Kind::Concord { .. } => (!pod && self.quarry(entity.kind) == Some(target)).then_some(dist),
            Kind::Hunter { .. } => (!pod && (self.quarry(entity.kind) == Some(target) || entity.recent.contains(&target))).then_some(dist),
            Kind::Sentry => (dist <= self.npc_settings.sentry_range.powi(2) && self.wanted(entity, target)).then_some(dist),
            Kind::Installation { .. } => (!pod && dist <= entity.ty.acquire.powi(2)).then_some(dist),
            _ => (!(pod && entity.ty.pirate)).then_some(dist),
        }
    }
    /// What a friend-or-foe missile of the ship's picks: the nearest attacker it may
    /// shoot back at, no guard of the law's.
    pub(super) fn attacker_near(&self, ship: i64, range: f64) -> Option<i64> {
        let body = self.park.ball(ship)?;
        self.combat.seats.get(&ship)?.lockers.iter().copied().filter(|locker| {
            let Some(seat) = self.combat.seats.get(locker).filter(|seat| !seat.dying) else { return false };
            match self.entities.by_ball.get(locker) {
                Some(entity) => !entity.guards() && !entity.concord_ship() && matches!(seat.locks.get(&ship), Some(Lock::Locked)),
                None => seat.cycles.values().any(|cycle| cycle.program.policy.offensive && cycle.target == Some(ship)),
            }
        }).filter(|attacker| self.sees(ship, *attacker)).filter_map(|attacker| {
            let other = self.park.ball(attacker)?;
            let distance = surface_distance(body, other.position, f64::from(other.radius));
            (distance <= range).then_some((distance, attacker))
        }).min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, attacker)| attacker)
    }
    /// Ships near one that has come into sight look at it.
    pub(super) fn wake_grid(&mut self, ship: i64) {
        if let Some(ids) = self.park.bubble_of(ship).and_then(|bubble| self.entities.by_bubble.get(&bubble)) {
            self.entities.wakes.extend(ids);
        }
    }
    /// Whom a ship was sent after.
    fn quarry(&self, kind: Kind) -> Option<i64> {
        match kind {
            Kind::Concord { character } => self.concord_target(character),
            Kind::Hunter { character } => self.hunted_ship(character),
            _ => None,
        }
    }
    fn choose_target(&self, ball: i64, entity: &Entity) -> Option<i64> {
        let usable = |id| self.candidate(ball, entity, id).is_some();
        if matches!(entity.kind, Kind::Concord { .. } | Kind::Hunter { .. }) {
            let quarry = self.quarry(entity.kind).filter(|id| usable(*id));
            if quarry.is_some() || matches!(entity.kind, Kind::Concord { .. }) { return quarry; }
        }
        if entity.kind == Kind::Sentry && self.now.0.saturating_sub(entity.targeted_at) < SENTRY_SWITCH
            && let Some(target) = entity.target.filter(|id| usable(*id)) { return Some(target); }
        if let Some(target) = entity.assigned.filter(|id| usable(*id)) { return Some(target); }
        if let Some(target) = entity.recent.iter().rev().copied().find(|id| usable(*id)) { return Some(target); }
        if entity.kind != Kind::Sentry && let Some(target) = entity.target.filter(|id| usable(*id)) { return Some(target); }
        let bubble = self.park.bubble_of(ball)?;
        let limit = match entity.kind {
            Kind::Sentry => self.npc_settings.sentry_range,
            // A guard radius belongs to the scenery anchor, not necessarily
            // to the ship chosen for it. The outpost in Angel Extravaganza
            // guards 10 km, while a Gist General can engage out to 77 km.
            Kind::Mission { acquire: Some(range), .. } => entity.ty.acquire.max(f64::from(range)),
            _ => entity.ty.acquire,
        };
        self.park.bubble_members(bubble).filter_map(|target| {
            self.candidate(ball, entity, target).filter(|d| *d <= limit * limit).map(|d| (d, target))
        }).min_by(|(a, aid), (b, bid)| a.total_cmp(b).then(aid.cmp(bid))).map(|(_, id)| id)
    }
    fn retarget_entity(&mut self, ball: i64, target: Option<i64>) {
        let Some(entity) = self.entities.by_ball.get_mut(&ball) else { return };
        let previous = entity.target;
        if previous == target { return; }
        entity.target = target;
        entity.targeted_at = self.now.0;
        entity.returning = false;
        if let Some(old) = previous {
            forget(&mut self.entities.engaging, old, ball);
            // The client merges this NPC's turret effect across targets. Stop
            // the old trigger before a new cycle uses the same module identity.
            self.stop_all_cycles(ball, true);
            self.lose(ball, old, false);
        }
        if let Some(target) = target {
            self.entities.engaging.entry(target).or_default().insert(ball);
            let entity = &self.entities.by_ball[&ball];
            if !entity.ty.stationary {
                let range = match entity.kind {
                    Kind::Mission{orbit:Some(range),..} if range>0 => range as f32,
                    _=>entity.ty.orbit,
                };
                let fraction = self.entity_pace(ball, target);
                if self.park.orbit(ball, target, range).is_ok() && self.park.set_speed_fraction(ball, fraction).is_ok() {
                    self.broadcast(&self.pilots_seeing(ball), &[Action::SetSpeedFraction { id: ball, fraction }, Action::Orbit { id: ball, target, range }]);
                }
            }
        }
    }
    fn think_entity(&mut self, ball: i64) {
        let Some(entity) = self.entities.by_ball.get(&ball) else { return };
        let idle = entity.target.is_none() && entity.recent.is_empty();
        if matches!(entity.kind, Kind::GatePatrol { .. }) && idle && !self.any_criminal() && !self.any_hunt() { return; }
        if entity.leaving {
            if self.pilots_seeing(ball).is_empty() {
                self.remove_entity(ball, None);
                self.route_bubbles(Vec::new());
            } else { self.schedule_entity(ball); }
            return;
        }
        if self.park.in_warp(ball) { self.schedule_entity(ball); return; }
        let target = self.choose_target(ball, entity);
        self.retarget_entity(ball, target);
        if let Some(target) = target {
            self.pace_entity(ball, target);
        }
        let Some(target) = target else {
            let entity = &self.entities.by_ball[&ball];
            // A flagged pilot can close the gun's engagement range without
            // crossing the larger visibility bubble, or stop jumping. Track only
            // those bubbles where there is an actual eligible pilot.
            let watch = entity.guards() && self.park.bubble_of(ball).is_some_and(|bubble| {
                self.park.bubble_members(bubble).any(|pilot| self.wanted(entity, pilot))
            });
            let watching_mission = matches!(entity.kind, Kind::Mission { .. } | Kind::Installation { .. }) && self.park.bubble_of(ball)
                .is_some_and(|b| self.park.bubble_members(b).any(|v| self.ships.contains_key(&(v as u64))));
            if let Some(quarry) = self.quarry(entity.kind) { self.pursue(ball, quarry); }
            self.return_entity(ball);
            if watch || watching_mission { self.schedule_entity(ball); }
            return;
        };
        match self.combat.seats.get(&ball).and_then(|s| s.locks.get(&target)) {
            None => { let _ = self.lock(ball as u64, target); }
            Some(Lock::Locked) => self.use_effects(ball, Some(target)),
            Some(Lock::Locking { .. }) => self.use_effects(ball, None),
        }
        self.schedule_entity(ball);
    }
    /// Start what the entity has that is not running: its weapons and electronic warfare
    /// on the target it has locked, its repairs while it is hurt. What it only uses now
    /// and then is tried once per its own cycle time, for one cycle.
    fn use_effects(&mut self, ball: i64, locked: Option<i64>) {
        let now = self.now;
        let (Some(entity), Some(seat)) = (self.entities.by_ball.get(&ball), self.combat.seats.get(&ball)) else { return };
        let mut starts = Vec::new();
        for (&item, module) in &seat.profile.modules {
            let Some((effect, program)) = module.effect.as_ref().and_then(|effect| Some((effect, effect.program.as_ref()?))) else { continue };
            let wanted = if program.targeted() { locked.is_some() } else { seat.can_repair(program, now) };
            if !wanted || seat.cycles.contains_key(&item) { continue; }
            let chance = entity.ty.chances.get(&effect.effect).copied();
            if chance.is_some() && entity.tries.get(&item).is_some_and(|at| *at > now.0) { continue; }
            starts.push((item, effect.name.clone(), chance.map(|chance| (chance, ticks(effect.duration_ms)))));
        }
        for (item, effect, try_out) in starts {
            let mut repeat = i64::from(REPEAT_FOREVER);
            if let Some((chance, pause)) = try_out {
                if let Some(entity) = self.entities.by_ball.get_mut(&ball) { entity.tries.insert(item, now.0.saturating_add(pause)); }
                if self.combat.rng.next_f64() >= chance { continue; }
                repeat = 0;
            }
            let _ = self.activate(ball as u64, item, &effect, locked, repeat);
        }
    }
    /// The speed fraction an entity flies at against `target`: its cruise speed
    /// (`entityCruiseSpeed`), or full speed while the target is more than its chase
    /// distance beyond its orbit (`entityChaseMaxDistance`).
    fn entity_pace(&self, ball: i64, target: i64) -> f32 {
        let Some(entity) = self.entities.by_ball.get(&ball) else { return 1.0 };
        let ty = &entity.ty;
        let (Some(body), Some(other)) = (self.park.ball(ball), self.park.ball(target)) else { return ty.cruise };
        let reach = f64::from(ty.orbit) + f64::from(ty.chase) + f64::from(body.radius) + f64::from(other.radius);
        if ty.chase > 0.0 && distance_sq(body.position, other.position) > reach * reach { 1.0 } else { ty.cruise }
    }
    /// Keep an orbiting entity at its pace as its target moves away or closes in.
    fn pace_entity(&mut self, ball: i64, target: i64) {
        if self.entities.by_ball.get(&ball).is_none_or(|e| e.ty.stationary) { return; }
        let fraction = self.entity_pace(ball, target);
        let Some(body) = self.park.ball(ball) else { return };
        if !matches!(body.mode, Mode::Orbit { .. }) || body.speed_fraction == fraction { return; }
        if self.park.set_speed_fraction(ball, fraction).is_ok() {
            self.broadcast(&self.pilots_seeing(ball), &[Action::SetSpeedFraction { id: ball, fraction }]);
        }
    }
    /// A ship whose quarry is on another grid warps there. It looks again each second
    /// until the quarry is out of warp.
    fn pursue(&mut self, ball: i64, target: i64) {
        let apart = self.park.bubble_of(ball) != self.park.bubble_of(target);
        if apart && !self.park.in_warp(target) && !self.hidden(target) && let Some(position) = self.park.ball(target).map(|body| body.position) {
            let point = self.random_point(position, CONCORD_LANDING_M);
            let witnesses = self.pilots_seeing(ball);
            if self.park.entity_warp_in(ball, point, NPC_WARP_FACTOR).is_ok() {
                self.broadcast(&witnesses, &[Action::EntityWarpIn { id: ball, point, factor: NPC_WARP_FACTOR }]);
            }
        }
        self.schedule_entity(ball);
    }
    fn return_entity(&mut self, ball: i64) {
        let Some(entity) = self.entities.by_ball.get_mut(&ball) else { return };
        if entity.ty.stationary || matches!(entity.kind, Kind::Concord { .. } | Kind::Hunter { .. }) { return; }
        if let Kind::GatePatrol { gate, post } = entity.kind {
            if entity.returning { return; }
            entity.returning = true;
            let (range, fraction) = (GATE_ORBITS[post].0, entity.ty.cruise);
            if self.park.orbit(ball, gate, range).is_ok() && self.park.set_speed_fraction(ball, fraction).is_ok() {
                self.broadcast(&self.pilots_seeing(ball), &[Action::SetSpeedFraction { id: ball, fraction }, Action::Orbit { id: ball, target: gate, range }]);
            }
            return;
        }
        let Some(body) = self.park.ball(ball) else { return };
        if distance_sq(body.position, entity.home) <= f64::from(entity.ty.orbit).max(ARRIVAL_EPSILON_M).powi(2) {
            if body.mode != Mode::Stop { self.quiet_entity(ball); }
            return;
        }
        if !entity.returning {
            entity.returning = true;
            let point = entity.home;
            if self.park.goto_point(ball, point).is_ok() {
                self.broadcast(&self.pilots_seeing(ball), &[Action::GotoPoint { id: ball, point }]);
            }
        }
        self.schedule_entity(ball);
    }
    pub(super) fn quiet_entity(&mut self, ball: i64) {
        self.retarget_entity(ball, None);
        if self.park.stop(ball).is_ok() { self.broadcast(&self.pilots_seeing(ball), &[Action::Stop { id: ball }]); }
    }
    pub(super) fn entity_warp_out(&mut self, ball: i64, point: Vector) {
        self.quiet_entity(ball);
        if let Some(entity) = self.entities.by_ball.get_mut(&ball) { entity.leaving = true; }
        if self.park.set_speed_fraction(ball, 1.0).is_ok() && self.park.warp_to(ball, point, 0.0, NPC_WARP_FACTOR).is_ok() {
            self.broadcast(&self.pilots_seeing(ball), &[Action::SetSpeedFraction { id: ball, fraction: 1.0 },
                Action::WarpTo { id: ball, point, min_range: 0.0, factor: NPC_WARP_FACTOR }]);
        }
        self.schedule_entity(ball);
    }
    pub(super) fn note_entity_attacker(&mut self, target: i64, attacker: i64) {
        let Some(entity) = self.entities.by_ball.get_mut(&target) else { return };
        if !self.ships.contains_key(&(attacker as u64)) { return; }
        entity.recent.retain(|&id| id != attacker);
        if entity.recent.len() >= RECENT_ATTACKERS { entity.recent.pop_front(); }
        entity.recent.push_back(attacker);
        self.wake_entity(target);
    }
    /// The final blow on an entity with a bounty records it for the pilot who
    /// landed it; the bounty sweep pays it later.
    pub(super) fn award_bounty(&mut self, target: i64, attacker: i64) {
        let Some(entity) = self.entities.by_ball.get(&target) else { return };
        // A mission kill and its bounty use one durable receipt.
        if matches!(entity.kind, Kind::Mission{..} | Kind::Installation { .. }) {return;}
        let (type_id, amount_minor) = (entity.ty.id, entity.ty.bounty_minor);
        if amount_minor <= 0 { return; }
        let Some(character_id) = self.pilot_character(attacker) else { return };
        let Some(now_filetime) = crucysian_domain::clock::filetime_now().ok().and_then(|now| i64::try_from(now).ok()) else {
            return;
        };
        let kill = BountyKill { character_id, solar_system_id: self.statics.system_id(), type_id, amount_minor, now_filetime };
        self.record_event(crucysian_storage::space_events::SpaceEvent::Bounty(kill));
    }
    pub(super) fn remove_entity(&mut self, ball: i64, cause: Option<Cause>) {
        let Some(entity) = self.entities.by_ball.remove(&ball) else { return };
        if let Some(bubble) = self.park.bubble_of(ball) { self.unplace_entity(ball, bubble); }
        if let Some(target) = entity.target { forget(&mut self.entities.engaging, target, ball); }
        if let Some(affected) = self.entities.engaging.remove(&ball) { self.entities.wakes.extend(affected); }
        self.entities.wakes.remove(&ball);
        self.stop_all_cycles(ball, false);
        self.forget_targeting(ball);
        self.combat.seats.remove(&ball);
        let position = self.park.remove(ball).map(|body| body.position);
        if matches!(entity.kind, Kind::Gm | Kind::Wave { .. }) { self.entities.gm_count -= 1; }
        if matches!(entity.kind, Kind::Installation { .. }) {
            self.encounters.scenery.remove(&ball);
        }
        if let Some(cause) = cause {
            self.mission_destruction(ball, entity.kind, cause, &entity.ty);
            if let Some(position) = position {
                self.npc_wreck(ball, position, &entity.ty, entity.slim.owner_id, cause);
            }
        }
        match entity.kind {
            Kind::Concord { character } => self.concord_removed(character, ball),
            Kind::Hunter { character } => self.hunter_removed(character, ball),
            Kind::Wave { character } if cause.is_some() => self.wave_kill(character, ball),
            Kind::Belt { belt, slot } => self.belt_rat_removed(belt, slot, ball),
            _ => {}
        }
    }
    pub(super) fn check_spawn_capacity(&self, count: usize) -> Result<(), &'static str> {
        let reserved = self.entities.pending_spawn.as_ref().map_or(0, |pending| pending.remaining.len());
        if count == 0 || self.entities.gm_count.saturating_add(self.encounters.reserved).saturating_add(reserved).saturating_add(count) > self.npc_settings.system_max {
            return Err("This system has reached its NPC limit.");
        }
        Ok(())
    }
    fn spawn_batch(&mut self, ship: u64, types: Vec<Arc<NpcType>>, kind: Kind, warp: bool) -> Result<Vec<i64>, &'static str> {
        let center = self.spawn_center(ship)?;
        self.check_spawn_capacity(types.len())?;
        self.place_batch(ship, center, types, kind, warp)
    }
    fn place_batch(&mut self, ship: u64, center: Vector,
        types: Vec<Arc<NpcType>>, kind: Kind, warp: bool,
    ) -> Result<Vec<i64>, &'static str> {
        let mut placed = Vec::with_capacity(types.len());
        let (min_range, max_range) = if warp {
            (FLEET_ARRIVAL_MIN_M, FLEET_ARRIVAL_MAX_M)
        } else {
            (NPC_SPAWN_MIN_M, NPC_SPAWN_MAX_M)
        };
        for ty in types {
            let distance = min_range + self.combat.rng.next_f64() * (max_range - min_range);
            let home = self.random_point(center, distance);
            let position = if warp { self.random_point(home, FLEET_WARP_STAGING_M) } else { home };
            match self.add_entity(ty, kind, position, warp.then_some(home), Some(id(ship))) {
                Ok(ball) => placed.push(ball),
                Err(error) => {
                    for ball in placed { self.remove_entity(ball, None); }
                    eprintln!("space: NPC spawn refused: {error:#}");
                    self.route_bubbles(Vec::new());
                    return Err("The system could not place these NPCs.");
                }
            }
        }
        self.route_bubbles(Vec::new());
        Ok(placed)
    }
    fn spawn_center(&self, ship: u64) -> Result<Vector, &'static str> {
        let Some(pilot) = self.ships.get(&ship) else { return Err("Use this in space.") };
        if pilot.jumping || self.departure_in_progress(id(ship)) || self.park.in_warp(id(ship))
            || self.combat.seats.get(&id(ship)).is_none_or(|seat| seat.dying) {
            return Err("Your ship must be present and out of warp.");
        }
        self.park.ball(id(ship)).map(|ball| ball.position).ok_or("Use this in space.")
    }
    pub(super) fn pending_npc_spawn(&self) -> bool {
        self.entities.pending_spawn.is_some()
    }
    pub(super) fn submit_npc(
        &mut self, ship: u64, action: Operation, reply: oneshot::Sender<Result<String, &'static str>>,
    ) {
        match action {
            Operation::Spawn { types, warp } if types.len() > GM_SPAWN_PER_TURN => {
                let ready = self.spawn_center(ship).and_then(|center| {
                    if self.pending_npc_spawn() { return Err("A large NPC spawn is already in progress."); }
                    self.check_spawn_capacity(types.len())?;
                    Ok(center)
                });
                match ready {
                    Ok(center) => {
                        self.entities.pending_spawn = Some(PendingSpawn {
                            ship, center, warp, remaining: types.into_iter(), placed: 0, reply,
                        });
                    }
                    Err(reason) => { let _ = reply.send(Err(reason)); }
                }
            }
            action => { let _ = reply.send(self.npc_command(ship, action)); }
        }
    }
    pub(super) fn place_pending_npcs(&mut self) {
        let Some(mut pending) = self.entities.pending_spawn.take() else { return };
        if pending.reply.is_closed() { return; }
        let result = self.spawn_center(pending.ship).and_then(|_| {
            let types = pending.remaining.by_ref().take(GM_SPAWN_PER_TURN).collect();
            self.place_batch(pending.ship, pending.center, types, Kind::Gm, pending.warp)
        });
        match result {
            Ok(placed) => pending.placed += placed.len(),
            Err(reason) => {
                let response = if pending.placed == 0 {
                    Err(reason)
                } else {
                    Ok(format!("Spawned {} NPCs before stopping. {reason}", pending.placed))
                };
                let _ = pending.reply.send(response);
                return;
            }
        }
        if pending.remaining.len() == 0 {
            let _ = pending.reply.send(Ok(format!("Spawned {} NPCs.", pending.placed)));
        } else {
            self.entities.pending_spawn = Some(pending);
        }
    }
    /// Snapshot the system owner's live entities before the first explosion.
    /// Queued ships and reinforcements are separate, later spawn events.
    /// Players (including headless local players) never enter either registry.
    fn nuke_system(&mut self, ship: u64) -> usize {
        let pilot = &self.ships[&ship].slim;
        let cause = Cause::Nuke { character: pilot.character_id, corporation: pilot.corporation_id };
        let mut live = self.entities.by_ball.keys().chain(self.dummies.keys())
            .copied().filter(|ball| self.combat.seats.get(ball).is_some_and(|seat| !seat.dying)
                && self.park.ball(*ball).is_some()).collect::<Vec<_>>();
        live.sort_unstable();
        let mut sites = BTreeMap::<i64, Installations>::new();
        for &ball in &live {
            if let Some(Kind::Installation { ticket, slot }) = self.entities.by_ball.get(&ball).map(|e| e.kind) {
                sites.entry(ticket).or_default().insert(slot);
            }
            self.begin_loss(ball, cause);
        }
        for (ticket, hits) in sites {
            self.destroy_installations(ticket, hits, None);
        }
        self.route_bubbles(Vec::new());
        live.len()
    }
    fn clear_grid(&mut self, ship: u64) -> usize {
        let Some(bubble) = self.park.bubble_of(id(ship)) else { return 0 };
        let Some(pilot) = self.ships.get(&ship).map(|s| s.slim.character_id) else { return 0 };
        if self.entities.pending_spawn.as_ref().is_some_and(|spawn| spawn.ship == ship)
            && let Some(spawn) = self.entities.pending_spawn.take()
        {
            let _ = spawn.reply.send(Ok(format!("Spawned {} NPCs before clearing the grid.", spawn.placed)));
        }
        let balls = self.park.bubble_members(bubble).filter(|ball| {
            self.dummies.contains_key(ball) || self.entities.by_ball.get(ball)
                .is_some_and(|e| matches!(e.kind, Kind::Gm | Kind::Wave { .. }))
        }).collect::<Vec<_>>();
        self.entities.waves.remove(&pilot);
        for ball in &balls {
            if let Some(Kind::Wave { character }) = self.entities.by_ball.get(ball).map(|e| e.kind) { self.entities.waves.remove(&character); }
        }
        for &ball in &balls {
            if self.dummies.remove(&ball).is_some() {
                self.forget_targeting(ball);
                self.combat.seats.remove(&ball);
                self.park.remove(ball);
            } else { self.remove_entity(ball, None); }
        }
        self.route_bubbles(Vec::new());
        balls.len()
    }
    fn begin_waves(&mut self, character: u64, ship: u64, stages: Vec<Vec<Arc<NpcType>>>) -> Result<usize, &'static str> {
        if self.entities.waves.contains_key(&character) { return Err("A wave is already active. Use /clear to stop it."); }
        let mut stages = VecDeque::from(stages);
        let first = stages.pop_front().ok_or("No waves were prepared.")?;
        let live = self.spawn_batch(ship, first, Kind::Wave { character }, true)?;
        let count = live.len();
        self.entities.waves.insert(character, Wave { ship, stages, live: live.into_iter().collect(), seq: 0 });
        Ok(count)
    }
    pub(super) fn cancel_wave(&mut self, character: u64) { self.entities.waves.remove(&character); }
    fn wave_kill(&mut self, character: u64, ball: i64) {
        let Some(wave) = self.entities.waves.get_mut(&character) else { return };
        if !wave.live.remove(&ball) || !wave.live.is_empty() { return; }
        if wave.stages.is_empty() { self.entities.waves.remove(&character); return; }
        let seq = self.combat.next_seq();
        wave.seq = seq;
        self.combat.schedule(self.after_seconds(WAVE_PAUSE), seq, Timer::Wave { character, seq });
    }
    pub(super) fn wave_due(&mut self, character: u64, seq: u64) {
        if self.entities.waves.get(&character).is_none_or(|w| w.seq != seq) { return; }
        let mut wave = self.entities.waves.remove(&character).expect("live wave");
        if self.ships.get(&wave.ship).is_none_or(|s| s.jumping || s.slim.character_id != character) { return; }
        let Some(next) = wave.stages.pop_front() else { return };
        if let Ok(live) = self.spawn_batch(wave.ship, next, Kind::Wave { character }, true) {
            wave.live.extend(live);
            self.entities.waves.insert(character, wave);
        }
    }
    pub(super) fn npc_command(&mut self, ship: u64, action: Operation) -> Result<String, &'static str> {
        self.spawn_center(ship)?;
        let character = self.ships[&ship].slim.character_id;
        match action {
            Operation::Spawn { types, warp } => {
                let count = self.spawn_batch(ship, types, Kind::Gm, warp)?.len();
                Ok(format!("Spawned {count} NPCs."))
            }
            Operation::Waves(stages) => Ok(format!("Started the first wave with {} NPCs.", self.begin_waves(character, ship, stages)?)),
            Operation::Concord => { self.test_concord(ship)?; Ok("CONCORD response requested.".to_owned()) }
            Operation::Clear => Ok(format!("Cleared {} NPCs and dummies.", self.clear_grid(ship))),
            Operation::ClearWrecks => {
                let (cleared, retiring) = self.clear_wrecks(ship);
                Ok(if retiring == 0 {
                    format!("Destroyed {cleared} wrecks on this grid.")
                } else {
                    format!("Destroyed {cleared} wrecks. Clearing {retiring} stored wrecks and their contents.")
                })
            }
            Operation::Nuke => Ok(format!("Destroyed {} NPCs, installations and dummies across this solar system. Their wrecks are yours.", self.nuke_system(ship))),
            Operation::Teleport(target) => self.teleport_gm(ship, target),
            Operation::Speed(scale) => self.speed_gm(ship, scale),
            Operation::Boom => {
                self.gm_destruction_message(ship);
                self.begin_loss(id(ship), Cause::Other);
                Ok("Self-destruct initiated.".to_owned())
            }
        }
    }
    fn teleport_gm(&mut self, ship: u64, target: i64) -> Result<String, &'static str> {
        let ball = id(ship);
        if ball == target { return Err("Choose another target in this system."); }
        let source = self.park.ball(ball).ok_or("Your ship is unavailable.")?;
        let goal = self.park.ball(target).ok_or("Target is unavailable in this system.")?;
        let position = goal.position;
        let offset = std::array::from_fn(|axis| source.position[axis] - position[axis]);
        let direction = if offset == [0.0; 3] { [1.0, 0.0, 0.0] } else { normalize(offset) };
        let range = f64::from(source.radius) + f64::from(goal.radius) + super::INTERACTION_RANGE;
        let point = std::array::from_fn(|axis| position[axis] + direction[axis] * range);
        let witnesses = self.pilots_seeing(ball);
        self.park.stop(ball).and_then(|()| self.park.set_velocity(ball, [0.0; 3])).and_then(|()| self.park.set_position(ball, point))
            .map_err(|_| "Your ship could not be moved.")?;
        self.broadcast(&witnesses, &[Action::Stop { id: ball }, Action::SetBallVelocity { id: ball, velocity: [0.0; 3] }, Action::SetBallPosition { id: ball, point }]);
        self.route_bubbles(Vec::new());
        self.drop_unreachable_locks();
        Ok("Moved to the target's approach range.".to_owned())
    }
    fn speed_gm(&mut self, ship: u64, scale: f64) -> Result<String, &'static str> {
        let ball = id(ship);
        let base = self.combat.seats.get(&ball).and_then(|s| s.profile.motion).ok_or("Ship speed is unavailable.")?.max_velocity;
        let old = self.ships[&ship].speed_scale;
        let speed = base * scale;
        self.park.set_max_velocity(ball, speed as f32).map_err(|_| "Ship speed could not be changed.")?;
        self.ships.get_mut(&ship).expect("GM ship present").speed_scale = scale;
        self.broadcast(&self.pilots_seeing(ball), &[Action::SetMaxSpeed { id: ball, speed: speed as f32 }]);
        if old != scale {
            self.attribute_changes(ball, Some(crucysian_storage::dogma::DogmaAttributeDelta {
                item_id: ship, attribute_id: crate::dogma_service::MAX_VELOCITY_ATTRIBUTE, old_value: base * old, new_value: speed,
            }));
        }
        Ok(format!("Ship speed multiplier is {scale}."))
    }
    fn gm_destruction_message(&self, ship: u64) {
        let Some(pilot) = self.ships.get(&ship) else { return };
        let character = pilot.slim.character_id;
        let viewers: Vec<_> = self.pilots_seeing(id(ship)).into_iter().filter(|id| *id != character).collect();
        for (recipients, key, other) in [(&[character][..], "SelfDestructImmediate", false), (&viewers, "SelfDestructImmediateOther", true)] {
            let arguments = super::wire::self_destruct_message(key, pilot.slim.type_id, other.then_some(character));
            self.hub.notify(recipients, &Arc::new(super::SelectedEvent { name: "OnRemoteMessage", arguments: Arc::new(arguments) }));
        }
    }
}
