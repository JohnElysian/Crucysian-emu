//! Authoritative Destiny movement for one solar system: the same per-tick evolution
//! the build-360229 client runs in its own `bin\destiny.dll`, so a client replaying
//! the server's actions from the same state reaches the same positions.
//!
//! Source: the official Carbon Destiny repository (MIT, CCP Games), earliest import
//! `0b19680` (2014-02-06, CL 714680), `destiny/Ballpark.cpp` `Evolve`, `Integrate`,
//! `GotoThrust`, `EvolveFollow`, `EvolveOrbit`, `EvolveStop` and the mode setters,
//! checked against the target DLL: the stop damping touches only the velocity's y
//! component (0x1001c64b-0x1001c66b), the goto thrust's distance is
//! radius + speedFraction * maxVelocity * dt (0x1001b80d-0x1001b8a3), the friction
//! is 1e6 (0x1001a7a1) and a direction goal is 1e17 m out (0x10021691). Warp is the
//! target's own model (WarpDistance 0x100209f0), which differs from the 2014 source:
//! see `warp_distance`. Missiles are the source's `PyLaunchMissile`, `MissileFollow`
//! and `EvolveMissile` (Thunkers.cpp:687-780, Ballpark.cpp:680-719, 2177-2254); their
//! contact with the target is a swept-sphere test, see `missile_contact`. Collisions
//! are the source's `Gradient` and `Potential` (Ballpark.cpp:1030-1335), checked
//! against the target (0x1001d870 and 0x1001d9e0), see `Ballpark::gradient`; the
//! balls a collision weighs come from the space partition (`crate::partition`).
//! Formations are later work. Arithmetic keeps the source's
//! operation order and float/double types: vector division multiplies by the
//! reciprocal, and radius, maximum velocity, agility, speed fraction and follow
//! range are 32-bit floats.
use crate::bubbles::{Bubbles, Transition};
use crate::partition::{Partition, Spot, Walk};
use crate::GridMap;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

mod prediction;
pub use prediction::ShipPrediction;

/// Default ballpark friction constant (`Ballpark::mFriction`).
pub const FRICTION: f64 = 1_000_000.0;
/// One Destiny tick, in seconds (`mTickInterval` 1000 ms).
pub const TICK_SECONDS: f64 = 1.0;
/// A direction goal is this far along the direction (`GotoDirection`).
pub const DIRECTION_DISTANCE: f64 = 1.0e17;
/// The astronomical unit (0x1005f948 in the target).
pub const AU: f64 = 149_597_870_700.0;
/// A warp goal closer than this (100 km) is simply flown to (`WarpTo`, 1e10 m^2).
pub const WARP_MINIMUM_SQ: f64 = 1.0e10;
/// Aligned for warp: heading within this of the goal (`|1 - v.d|`, 0x1001b741)...
const ALIGN_DOT: f64 = 0.01;
/// ...at more than 75% of maximum velocity (0.5625 = 0.75^2, 0x1001b78a).
const ALIGN_SPEED_SQ: f64 = 0.5625;
/// Effect stamp of a warp still aligning (`mEffectStamp = -1`).
const NOT_WARPING: i32 = -1;
/// A missile flies straight along its launch direction while no more than this many
/// milliseconds have passed since its effect stamp (`EvolveMissile`, Ballpark.cpp:682).
const MISSILE_STRAIGHT_MS: f64 = 800.0;
/// A missile's straight-flight goal is its launch direction this far from the origin
/// (`mGoto = velocity.Normalize() * 1.e16`, Ballpark.cpp:2246).
const MISSILE_GOAL_DISTANCE: f64 = 1.0e16;
/// An unaimed missile leaves at least this fast relative to its launcher
/// (`max(150.0, maxVelocity)`, Thunkers.cpp:756).
const MISSILE_MIN_LAUNCH_SPEED: f64 = 150.0;

pub type Vector = [f64; 3];

fn add(a: Vector, b: Vector) -> Vector {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: Vector, c: f64) -> Vector {
    [a[0] * c, a[1] * c, a[2] * c]
}
/// `Vector3d / c` multiplies by the reciprocal.
fn divide(a: Vector, c: f64) -> Vector {
    scale(a, 1.0 / c)
}
fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn length_sq(a: Vector) -> f64 {
    a[0] * a[0] + a[1] * a[1] + a[2] * a[2]
}
fn length(a: Vector) -> f64 {
    length_sq(a).sqrt()
}
/// `Vector3d::Normalize`: unchanged when zero, else multiplied by 1/length.
pub fn normalize(a: Vector) -> Vector {
    let norm = length(a);
    if norm == 0.0 {
        return a;
    }
    scale(a, 1.0 / norm)
}
fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn finite(a: Vector) -> bool {
    a.iter().all(|v| v.is_finite())
}
/// The source's `(double)((__int64)(v*10000000))/10000000` truncation.
fn truncate_seven(value: f64) -> f64 {
    ((value * 10_000_000.0) as i64) as f64 / 10_000_000.0
}

/// A ball's movement mode (the stream's mode byte and its data).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Goto,
    Follow { target: i64, range: f32 },
    Stop,
    Orbit { target: i64, range: f32 },
    /// Warping to `goal`: aligning while `effect_stamp` is -1, then in warp from that
    /// tick. `min_range` stops it short of the goal; `factor` sets its top speed.
    Warp { min_range: f64, factor: i64 },
    /// Fixed scenery: celestials, stations, stargates.
    Rigid,
    /// A missile homing on `target` (`DSTBALL_MISSILE`): `range` is its follow range
    /// (negative, so it aims at the target's centre), `owner` the ship that launched
    /// it; it flies straight for the goal from `effect_stamp`, then leads its target.
    Missile { target: i64, range: f32, owner: i64 },
}

impl Mode {
    fn target(self) -> Option<i64> {
        match self {
            Self::Follow { target, .. } | Self::Orbit { target, .. } | Self::Missile { target, .. } => Some(target),
            _ => None,
        }
    }
}

/// How a missile's flight ended in an evolution (Ballpark.cpp:466-479).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MissileEnd {
    /// It reached its target `fraction` of the way through the tick.
    Hit { missile: i64, target: i64, fraction: f64 },
    /// Its owner left the park or its bubble, or cloaked: it explodes harmlessly
    /// (the server's self-collision).
    Orphaned { missile: i64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ball {
    pub id: i64,
    pub radius: f32,
    pub mass: f64,
    pub max_velocity: f32,
    pub agility: f32,
    pub speed_fraction: f32,
    /// Stream flag bits (free, global, massive, interactive, ...).
    pub flags: u8,
    pub cloaked: u8,
    pub harmonic: i64,
    pub corporation: i32,
    pub alliance: i32,
    pub position: Vector,
    pub velocity: Vector,
    /// The current goal point (`mGoto`), also kept by follow and orbit.
    pub goal: Vector,
    pub mode: Mode,
    /// The tick a warp began (`mEffectStamp`); -1 while aligning.
    pub effect_stamp: i32,
    /// A warp's total distance (`mLastCollision` in warp).
    pub warp_distance: f64,
    time_factor: f64,
}

pub const FLAG_FREE: u8 = 0x01;
pub const FLAG_GLOBAL: u8 = 0x02;
pub const FLAG_MASSIVE: u8 = 0x04;
pub const FLAG_INTERACTIVE: u8 = 0x08;
/// `isSpaceJunk`, the fifth flag the target passes to `AddBall` (0x1003a75b): junk
/// never pushes a ball that is not junk itself (`Gradient`, 0x1001d95b).
pub const FLAG_SPACE_JUNK: u8 = 0x10;
/// The mass a fixed ball counts with in a collision (`Potential`, 0x1001dac6).
const FIXED_MASS: f64 = 1.0e34;
/// The share of the escape acceleration a collision applies (0x1001e93a).
const COLLISION_DAMPING: f64 = 0.85;
/// Overlapping balls are pushed apart by their overlap plus this, so the escape always
/// makes progress (`dist = collRadius - distance + 1`, 0x1001e578).
const COLLISION_CLEARANCE: f64 = 1.0;
/// A ball this many times lighter than the one it overlaps takes the whole escape
/// (`m2/m1 > 25`, 0x1001e71f).
const LIGHT_PARTY_RATIO: f64 = 25.0;
/// Speed along the line of centres above which overlapping balls are separating
/// (the square root of the 0.0001 threshold at 0x1001e7b2, in m/s).
const SEPARATING_SPEED: f64 = 0.01;
/// `Potential` re-runs an overlap at most this deep (0x1001e5b8).
const MAX_COLLISION_DEPTH: u8 = 2;

impl Ball {
    /// A ball that moves (a ship). Starts stopped at `position` with `velocity`.
    #[allow(clippy::too_many_arguments)]
    pub fn free(
        id: i64,
        radius: f32,
        mass: f64,
        max_velocity: f32,
        agility: f32,
        position: Vector,
        velocity: Vector,
        flags: u8,
    ) -> Self {
        let mut ball = Self {
            id,
            radius,
            mass,
            max_velocity,
            agility,
            speed_fraction: 0.0,
            flags: flags | FLAG_FREE,
            cloaked: 0,
            harmonic: -1,
            corporation: 0,
            alliance: 0,
            position,
            velocity,
            goal: [0.0; 3],
            mode: Mode::Stop,
            effect_stamp: 0,
            warp_distance: 0.0,
            time_factor: 1.0,
        };
        ball.update_time_factor(FRICTION, TICK_SECONDS);
        ball
    }
    /// Fixed scenery at `position`.
    pub fn rigid(id: i64, radius: f32, position: Vector, flags: u8) -> Self {
        Self {
            id,
            radius,
            mass: 0.0,
            max_velocity: 0.0,
            agility: 0.0,
            speed_fraction: 0.0,
            flags: flags & !FLAG_FREE,
            cloaked: 0,
            harmonic: -1,
            corporation: 0,
            alliance: 0,
            position,
            velocity: [0.0; 3],
            goal: [0.0; 3],
            mode: Mode::Rigid,
            effect_stamp: 0,
            warp_distance: 0.0,
            time_factor: 1.0,
        }
    }
    pub fn is_free(&self) -> bool {
        self.flags & FLAG_FREE != 0
    }
    /// `Ballpark::SetBallTimeFactor`.
    fn update_time_factor(&mut self, friction: f64, dt: f64) {
        let mass = self.mass * f64::from(self.agility);
        self.time_factor = if mass <= 0.0 {
            0.0
        } else {
            (-friction * dt / mass).exp()
        };
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DestinyError {
    #[error("ball already in the ballpark")]
    Duplicate,
    #[error("no such ball")]
    Missing,
    #[error("the ball cannot move")]
    Fixed,
    #[error("invalid movement argument")]
    Invalid,
    #[error("ballpark capacity reached")]
    Capacity,
}

/// One solar system's balls and its tick counter (`currentTime`).
pub struct Ballpark {
    // Only ShipPrediction can turn this off. It has one ship, no
    // observers and at most one non-solid reference point.
    spatial: bool,
    tick: i32,
    friction: f64,
    dt: f64,
    capacity: usize,
    // Lookup only. Hash bucket order must never enter a movement pass.
    balls: GridMap<i64, Ball>,
    /// Ascending id order, restricted to bodies that evolve.
    /// Fixed scenery remains in the collision and bubble indices.
    mobile: BTreeSet<i64>,
    /// Movement followers by target, in ball order. Removing a target only
    /// needs to visit these balls.
    followers: BTreeMap<i64, BTreeSet<i64>>,
    bubbles: Bubbles,
    /// The boxes every ball sits in, which pick the balls a collision weighs.
    partition: Partition,
    /// Missile flights that ended in the evolutions since the last take.
    missile_ends: Vec<MissileEnd>,
    /// Owned by this park, even when its task migrates between workers.
    scratch: Option<Box<FrameBuffers>>,
}

impl Ballpark {
    pub fn new(tick: i32, capacity: usize) -> Self {
        Self {
            spatial: true,
            tick,
            friction: FRICTION,
            dt: TICK_SECONDS,
            capacity,
            balls: GridMap::default(),
            mobile: BTreeSet::new(),
            followers: BTreeMap::new(),
            bubbles: Bubbles::new(),
            partition: Partition::new(),
            missile_ends: Vec::new(),
            scratch: None,
        }
    }
    /// `InsertBallInBoxes`: the ball's bubble and its partition boxes.
    fn place(&mut self, id: i64) {
        if !self.spatial { return; }
        if let Some(ball) = self.balls.get(&id) {
            Self::index(&mut self.bubbles, &mut self.partition, ball, self.dt);
        }
    }
    fn index(bubbles: &mut Bubbles, partition: &mut Partition, ball: &Ball, dt: f64) {
        let global = ball.flags & FLAG_GLOBAL != 0;
        bubbles.insert(ball.id, ball.position, f64::from(ball.radius), global);
        partition.insert(ball.id, ball.position, length(ball.velocity), ball.radius, dt);
    }
    /// The bubble a ball is in.
    pub fn bubble_of(&self, id: i64) -> Option<u64> {
        self.bubbles.bubble_of(id)
    }
    /// The non-global balls of a bubble, in id order.
    pub fn bubble_members(&self, bubble: u64) -> impl Iterator<Item = i64> + '_ {
        self.bubbles.members(bubble)
    }
    pub fn in_bubble(&self, bubble: u64, id: i64) -> bool {
        self.bubbles.contains(bubble, id)
    }
    /// Bubble changes since the last call.
    pub fn take_bubble_transitions(&mut self) -> Vec<Transition> {
        self.bubbles.take_transitions()
    }
    /// The tick the next evolution will compute from (the client's `currentTime`).
    pub fn tick(&self) -> i32 {
        self.tick
    }
    pub fn len(&self) -> usize {
        self.balls.len()
    }
    pub fn is_empty(&self) -> bool {
        self.balls.is_empty()
    }
    pub fn ball(&self, id: i64) -> Option<&Ball> {
        self.balls.get(&id)
    }
    pub fn balls(&self) -> impl Iterator<Item = &Ball> {
        let mut bodies: Vec<_> = self.balls.values().collect();
        bodies.sort_unstable_by_key(|b| b.id);
        bodies.into_iter()
    }
    pub fn add(&mut self, mut ball: Ball) -> Result<(), DestinyError> {
        if self.balls.contains_key(&ball.id) {
            return Err(DestinyError::Duplicate);
        }
        if self.balls.len() >= self.capacity {
            return Err(DestinyError::Capacity);
        }
        if !finite(ball.position) || !finite(ball.velocity) {
            return Err(DestinyError::Invalid);
        }
        ball.update_time_factor(self.friction, self.dt);
        let id = ball.id;
        Self::update_follow_target(&mut self.followers, id, None, ball.mode.target());
        if ball.is_free() {
            self.mobile.insert(id);
        }
        self.balls.insert(id, ball);
        self.place(id);
        Ok(())
    }
    /// Remove a ball and release any remaining followers in the same tick.
    pub fn remove(&mut self, id: i64) -> Option<Ball> {
        let ball = self.balls.remove(&id)?;
        self.mobile.remove(&id);
        self.bubbles.remove(id);
        self.partition.remove(id);
        Self::update_follow_target(&mut self.followers, id, ball.mode.target(), None);
        self.stop_followers(id);
        Some(ball)
    }
    /// `StopAllFollowers` (360229 0x10022ef1–0x10022f40, Ballpark.cpp:3700–3714).
    /// An interactive ship losing its orbit target flies on along its velocity.
    /// A normal follow or a noninteractive orbiter stops.
    fn stop_followers(&mut self, id: i64) {
        for follower in self.followers.remove(&id).into_iter().flatten() {
            let other = self.balls.get_mut(&follower).expect("indexed follower");
            debug_assert_eq!(other.mode.target(), Some(id));
            let fly_on = match other.mode {
                Mode::Follow { .. } => false,
                Mode::Orbit { .. } => other.flags & FLAG_INTERACTIVE != 0,
                Mode::Missile { .. } => {
                    other.flags &= !FLAG_MASSIVE;
                    true
                }
                _ => unreachable!("indexed mode has a target"),
            };
            // The old target bucket has already been removed. Clear the link
            // before changing course, including when the direction is invalid.
            other.mode = Mode::Stop;
            if fly_on {
                let velocity = other.velocity;
                let _ = self.goto_direction(follower, velocity);
            }
        }
    }
    /// `CloakBall`: nothing follows it any more, and nothing touches it.
    pub fn cloak(&mut self, id: i64) -> Result<(), DestinyError> {
        let ball = self.balls.get_mut(&id).ok_or(DestinyError::Missing)?;
        ball.cloaked = 1;
        ball.flags &= !FLAG_MASSIVE;
        self.stop_followers(id);
        Ok(())
    }
    /// `UncloakBall`: solid again, unless it is in warp.
    pub fn uncloak(&mut self, id: i64) -> Result<(), DestinyError> {
        let warping = self.in_warp(id);
        let ball = self.balls.get_mut(&id).ok_or(DestinyError::Missing)?;
        ball.cloaked = 0;
        if !warping { ball.flags |= FLAG_MASSIVE; }
        Ok(())
    }
    /// `SetBallFree` on a fixed ball, with the motion it is given first
    /// (`SetBallMass`, `SetBallAgility`, `SetMaxSpeed`).
    pub fn set_free(&mut self, id: i64, mass: f64, agility: f32, max_velocity: f32) -> Result<(), DestinyError> {
        if !(mass > 0.0 && agility > 0.0 && max_velocity >= 0.0 && mass.is_finite()) {
            return Err(DestinyError::Invalid);
        }
        let (friction, dt) = (self.friction, self.dt);
        let ball = self.balls.get_mut(&id).ok_or(DestinyError::Missing)?;
        (ball.mass, ball.agility, ball.max_velocity) = (mass, agility, max_velocity);
        ball.flags |= FLAG_FREE;
        self.mobile.insert(id);
        ball.mode = Mode::Stop;
        ball.update_time_factor(friction, dt);
        self.place(id);
        Ok(())
    }
    /// `SetBallFree(0)` and `SetBallRigid`: the ball stays where it is.
    pub fn set_rigid(&mut self, id: i64) -> Result<(), DestinyError> {
        let ball = Self::free_mut(&mut self.balls, id)?;
        Self::set_mode(&mut self.followers, ball, Mode::Rigid);
        ball.flags &= !FLAG_FREE;
        self.mobile.remove(&id);
        ball.velocity = [0.0; 3];
        self.place(id);
        Ok(())
    }
    /// `PyLaunchMissile` then `MissileFollow` (Thunkers.cpp:687-780,
    /// Ballpark.cpp:2177-2254): `missile` (its size and motion; position, velocity
    /// and mode are set here) leaves `owner`'s centre toward `target`. An aimed
    /// missile (`aimedLaunch`) starts with a unit velocity at the target; any other
    /// with the launcher's velocity plus `max(150, launcher maxVelocity)` along it.
    /// The source takes a stopped launcher's facing, which this park does not keep:
    /// such a launcher's missile leaves toward the target (reconstruction). It then
    /// flies straight for `MISSILE_STRAIGHT_MS` and homes on the target's centre.
    pub fn launch_missile(&mut self, mut missile: Ball, target: i64, owner: i64, aimed: bool) -> Result<(), DestinyError> {
        if missile.id == target || missile.id == owner || target == owner {
            return Err(DestinyError::Invalid);
        }
        let launcher = self.balls.get(&owner).ok_or(DestinyError::Missing)?;
        let goal = self.balls.get(&target).ok_or(DestinyError::Missing)?;
        let at_target = normalize(sub(goal.position, launcher.position));
        let velocity = if aimed {
            at_target
        } else {
            let heading = normalize(launcher.velocity);
            let direction = if length_sq(heading) == 0.0 { at_target } else { heading };
            let speed = MISSILE_MIN_LAUNCH_SPEED.max(f64::from(launcher.max_velocity));
            add(launcher.velocity, scale(direction, speed))
        };
        missile.position = launcher.position;
        missile.velocity = velocity;
        missile.goal = scale(normalize(velocity), MISSILE_GOAL_DISTANCE);
        missile.speed_fraction = 1.0;
        missile.effect_stamp = self.tick;
        missile.flags |= FLAG_FREE;
        missile.mode = Mode::Missile { target, range: -(missile.radius + goal.radius), owner };
        self.add(missile)
    }
    /// Missile flights ended since the last call, in evolution order.
    pub fn take_missile_ends(&mut self) -> Vec<MissileEnd> {
        std::mem::take(&mut self.missile_ends)
    }
    fn free_mut(balls: &mut GridMap<i64, Ball>, id: i64) -> Result<&mut Ball, DestinyError> {
        let ball = balls.get_mut(&id).ok_or(DestinyError::Missing)?;
        if !ball.is_free() {
            return Err(DestinyError::Fixed);
        }
        Ok(ball)
    }
    fn update_follow_target(
        followers: &mut BTreeMap<i64, BTreeSet<i64>>,
        ball: i64,
        before: Option<i64>,
        after: Option<i64>,
    ) {
        if before == after {
            return;
        }
        if let Some(target) = before
            && let Entry::Occupied(mut entry) = followers.entry(target)
        {
            entry.get_mut().remove(&ball);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
        if let Some(target) = after {
            followers.entry(target).or_default().insert(ball);
        }
    }
    fn set_mode(followers: &mut BTreeMap<i64, BTreeSet<i64>>, ball: &mut Ball, mode: Mode) {
        Self::update_follow_target(followers, ball.id, ball.mode.target(), mode.target());
        ball.mode = mode;
    }
    /// Whether `warp_to` that point would warp rather than fly (100 km or more).
    pub fn would_warp(&self, id: i64, point: Vector) -> bool {
        self.balls
            .get(&id)
            .is_some_and(|b| length_sq(sub(b.position, point)) >= WARP_MINIMUM_SQ)
    }
    /// In warp proper (aligned and away), not merely aligning for it.
    pub fn in_warp(&self, id: i64) -> bool {
        self.balls
            .get(&id)
            .is_some_and(|b| matches!(b.mode, Mode::Warp { .. }) && b.effect_stamp != NOT_WARPING)
    }
    /// `Ballpark::Stop`.
    pub fn stop(&mut self, id: i64) -> Result<(), DestinyError> {
        let ball = Self::free_mut(&mut self.balls, id)?;
        if matches!(ball.mode, Mode::Warp { .. }) && ball.effect_stamp != NOT_WARPING {
            // A ball in warp cannot stop until it drops out.
            return Err(DestinyError::Invalid);
        }
        Self::set_mode(&mut self.followers, ball, Mode::Stop);
        ball.effect_stamp = 0;
        Ok(())
    }
    /// A terminally damaged body keeps its position while the loss commits.
    pub fn freeze(&mut self, id: i64) -> Result<(), DestinyError> {
        let ball = Self::free_mut(&mut self.balls, id)?;
        Self::set_mode(&mut self.followers, ball, Mode::Stop);
        ball.effect_stamp = 0;
        ball.velocity = [0.0; 3];
        ball.speed_fraction = 0.0;
        ball.flags &= !FLAG_MASSIVE;
        Ok(())
    }
    /// `Ballpark::WarpTo`: align to `point` and warp there, stopping `min_range` short.
    /// A goal within 100 km is flown to instead.
    pub fn warp_to(&mut self, id: i64, point: Vector, min_range: f64, factor: i64) -> Result<(), DestinyError> {
        if !finite(point) || !min_range.is_finite() {
            return Err(DestinyError::Invalid);
        }
        let position = Self::free_mut(&mut self.balls, id)?.position;
        if length_sq(sub(position, point)) < WARP_MINIMUM_SQ {
            return self.goto_point(id, point);
        }
        let ball = Self::free_mut(&mut self.balls, id)?;
        ball.goal = point;
        ball.effect_stamp = NOT_WARPING;
        Self::set_mode(&mut self.followers, ball, Mode::Warp {
            min_range: min_range.max(0.0),
            factor: factor.max(1),
        });
        Ok(())
    }
    /// `EntityWarpIn` (2014 Ballpark.cpp:2728-2764) starts past alignment with
    /// a backdated stamp. A destination inside ordinary flight range stays Goto.
    pub fn entity_warp_in(&mut self, id: i64, point: Vector, factor: i64) -> Result<(), DestinyError> {
        self.warp_to(id, point, 0.0, factor)?;
        let stamp = self.tick.saturating_sub(5).max(0);
        let ball = Self::free_mut(&mut self.balls, id)?;
        if matches!(ball.mode, Mode::Warp { .. }) {
            ball.effect_stamp = stamp;
            ball.velocity = scale(normalize(point), AU);
            ball.warp_distance = length(sub(ball.position, ball.goal));
            ball.flags &= !FLAG_MASSIVE;
        }
        Ok(())
    }
    /// SetBallPosition also updates the bubble index (2014 Ballpark.cpp:3078-3101).
    pub fn set_position(&mut self, id: i64, position: Vector) -> Result<(), DestinyError> {
        if !finite(position) {
            return Err(DestinyError::Invalid);
        }
        let ball = self.balls.get_mut(&id).ok_or(DestinyError::Missing)?;
        ball.position = position;
        self.place(id);
        Ok(())
    }
    pub fn set_velocity(&mut self, id: i64, velocity: Vector) -> Result<(), DestinyError> {
        if !finite(velocity) { return Err(DestinyError::Invalid); }
        Self::free_mut(&mut self.balls, id)?.velocity = velocity;
        Ok(())
    }
    /// Number of Evolves from a backdated EntityWarpIn to the first ordinary
    /// step at its destination, using the exact same warp distance function.
    pub fn entity_warp_steps(distance: f64, speed: f32, factor: i64) -> u64 {
        let mut ball = Ball::rigid(0, 1.0, [distance, 0.0, 0.0], 0);
        ball.warp_distance = distance;
        ball.max_velocity = speed;
        (0..120).find(|step| Self::warp_distance(&ball, factor, 5.0 + *step as f64).2)
            .map_or(120, |step| step + 1)
    }
    /// `Ballpark::GotoPoint`: stop, aim at `point`, and move at full speed if stopped.
    pub fn goto_point(&mut self, id: i64, point: Vector) -> Result<(), DestinyError> {
        if !finite(point) {
            return Err(DestinyError::Invalid);
        }
        let ball = Self::free_mut(&mut self.balls, id)?;
        ball.goal = point;
        if ball.speed_fraction == 0.0 {
            ball.speed_fraction = 1.0;
        }
        Self::set_mode(&mut self.followers, ball, Mode::Goto);
        Ok(())
    }
    /// `Ballpark::GotoDirection`: a goal 1e17 m along the normalised direction.
    pub fn goto_direction(&mut self, id: i64, direction: Vector) -> Result<(), DestinyError> {
        if !finite(direction) {
            return Err(DestinyError::Invalid);
        }
        let position = self.balls.get(&id).ok_or(DestinyError::Missing)?.position;
        let goal = add(position, scale(normalize(direction), DIRECTION_DISTANCE));
        self.goto_point(id, goal)
    }
    fn follow_like(&mut self, id: i64, target: i64, range: f32, orbit: bool) -> Result<(), DestinyError> {
        if !range.is_finite() || id == target || !self.balls.contains_key(&target) {
            return Err(DestinyError::Invalid);
        }
        let ball = Self::free_mut(&mut self.balls, id)?;
        let mode = if orbit {
            Mode::Orbit { target, range }
        } else {
            Mode::Follow { target, range }
        };
        Self::set_mode(&mut self.followers, ball, mode);
        Ok(())
    }
    /// `Ballpark::FollowBall` (approach / keep at range).
    pub fn follow(&mut self, id: i64, target: i64, range: f32) -> Result<(), DestinyError> {
        self.follow_like(id, target, range, false)
    }
    /// `Ballpark::Orbit`.
    pub fn orbit(&mut self, id: i64, target: i64, range: f32) -> Result<(), DestinyError> {
        self.follow_like(id, target, range, true)
    }
    /// `Ballpark::SetSpeedFraction`, clamped to [0, 1].
    pub fn set_speed_fraction(&mut self, id: i64, fraction: f32) -> Result<(), DestinyError> {
        if !fraction.is_finite() {
            return Err(DestinyError::Invalid);
        }
        Self::free_mut(&mut self.balls, id)?.speed_fraction = fraction.clamp(0.0, 1.0);
        Ok(())
    }
    /// `Ballpark::SetMaxSpeed`, which places the ball in the partition again
    /// (Ballpark.cpp:3053-3072, the target's 0x10021b63).
    pub fn set_max_velocity(&mut self, id: i64, speed: f32) -> Result<(), DestinyError> {
        if !(speed >= 0.0) {
            return Err(DestinyError::Invalid);
        }
        Self::free_mut(&mut self.balls, id)?.max_velocity = speed;
        self.place(id);
        Ok(())
    }
    /// `Ballpark::SetBallMass` (Ballpark.cpp:3005-3020): a positive mass, then the
    /// ball's time factor again.
    pub fn set_mass(&mut self, id: i64, mass: f64) -> Result<(), DestinyError> {
        if !(mass > 0.0 && mass.is_finite()) {
            return Err(DestinyError::Invalid);
        }
        let (friction, dt) = (self.friction, self.dt);
        let ball = Self::free_mut(&mut self.balls, id)?;
        ball.mass = mass;
        ball.update_time_factor(friction, dt);
        Ok(())
    }

    /// Update an existing pilot's affiliation without recreating the ball or
    /// changing its motion, bubble or pending orders.
    pub fn set_affiliation(&mut self, id: i64, corporation: i32, alliance: i32) -> Result<(), DestinyError> {
        let ball = Self::free_mut(&mut self.balls, id)?;
        ball.corporation = corporation;
        ball.alliance = alliance;
        Ok(())
    }

    /// `GotoThrust`: full thrust toward `target`, eased within one tick's reach.
    fn goto_thrust(&self, ball: &Ball, target: Vector) -> Vector {
        self.thrust(ball, target, false)
    }
    /// `GotoThrust(ball, target, missile)`: a homing missile never eases.
    fn thrust(&self, ball: &Ball, target: Vector, missile: bool) -> Vector {
        let a = sub(target, ball.position);
        let length2 = length_sq(a);
        let dist = f64::from(ball.radius)
            + f64::from(ball.speed_fraction) * f64::from(ball.max_velocity) * self.dt;
        let max_thrust = self.friction * f64::from(ball.speed_fraction) * f64::from(ball.max_velocity)
            / (ball.mass * f64::from(ball.agility));
        let a = normalize(a);
        if !missile && length2 < dist * dist {
            let coff = length2 / (dist * dist);
            scale(a, max_thrust * coff * coff)
        } else {
            scale(a, max_thrust)
        }
    }
    /// `EvolveFollow`: the goal is `range` beyond both surfaces, on our side.
    fn follow_goal(&self, ball: &Ball, target: i64, range: f32) -> Option<Vector> {
        let other = self.balls.get(&target)?;
        let delta = sub(ball.position, other.position);
        let dist = length(delta);
        let r = f64::from(range) + f64::from(ball.radius) + f64::from(other.radius);
        Some(if dist == 0.0 {
            add(other.position, scale([1.0, 0.0, 0.0], r))
        } else {
            add(other.position, divide(scale(delta, r), dist))
        })
    }
    /// `EvolveMissile` (Ballpark.cpp:680-719): straight for the launch goal at
    /// first, then toward where the target will be when a missile at full speed
    /// could reach it, offset by the follow range. Returns the thrust and the goal.
    fn missile_thrust(&self, ball: &Ball, target: i64, range: f32) -> (Vector, Vector) {
        let flown_ms = f64::from(self.tick.wrapping_sub(ball.effect_stamp)) * self.dt * 1000.0;
        let Some(other) = self.balls.get(&target).filter(|_| flown_ms > MISSILE_STRAIGHT_MS) else {
            return (self.goto_thrust(ball, ball.goal), ball.goal);
        };
        let delta = sub(ball.position, other.position);
        let dist = length(delta);
        let lead = dist / f64::from(ball.max_velocity);
        let ahead = add(other.position, scale(other.velocity, lead));
        let r = f64::from(range) + f64::from(ball.radius) + f64::from(other.radius);
        let goal = if dist == 0.0 {
            add(other.position, scale([1.0, 0.0, 0.0], r))
        } else {
            add(ahead, divide(scale(delta, r), dist))
        };
        (self.thrust(ball, goal, true), goal)
    }
    /// `EvolveOrbit`, including its 1e-7 truncations and per-ball phase.
    fn orbit_thrust(&self, ball: &Ball, target: i64, range: f32) -> Option<(Vector, Vector)> {
        let other = self.balls.get(&target)?;
        let cruise = f64::from(ball.speed_fraction) * f64::from(ball.max_velocity);
        let k = self.friction;
        let max_thrust = k * cruise / (ball.mass * f64::from(ball.agility));
        let r = f64::from(range) + f64::from(ball.radius) + f64::from(other.radius);
        let mut to = sub(other.position, ball.position);
        let dist = length(to);
        to = normalize(to);
        let precession = if r != 0.0 { self.dt * 0.01 * cruise / r } else { 0.0 };
        let now = f64::from(self.tick);
        let phi1 = now * precession;
        let phi2 = (ball.id & 0xffff) as f64 + now * precession * 0.7;
        let mut radial = [
            phi1.cos() * phi2.cos(),
            phi2.sin(),
            phi1.sin() * phi2.cos(),
        ];
        radial = radial.map(truncate_seven);
        radial = normalize(cross(radial, to));
        let to_comp = dist * dist - r * r;
        if to_comp >= 0.0 {
            let rad_comp = r * to_comp.sqrt() / dist;
            to = normalize(add(scale(to, to_comp / dist), scale(radial, rad_comp)));
        }
        let radial_factor = truncate_seven((-(r - dist) * (r - dist) / 40000.0).exp());
        let phi = -dot(to, radial);
        let mut transverse = 1.0 + radial_factor * radial_factor * (phi * phi - 1.0);
        transverse = if transverse > 0.0 {
            radial_factor * phi + transverse.sqrt()
        } else {
            radial_factor * phi
        };
        transverse *= if dist - r > 0.0 {
            1.0
        } else if dist - r < 0.0 {
            -1.0
        } else {
            0.0
        };
        let a = scale(add(scale(radial, radial_factor), scale(to, transverse)), max_thrust);
        let goal = add(ball.position, scale(a, 10.0 * AU));
        Some((a, goal))
    }
    /// `IsAlignedForWarp` (0x1001b6e0-0x1001b7a0).
    fn aligned_for_warp(ball: &Ball) -> bool {
        let dir = normalize(sub(ball.goal, ball.position));
        let heading = normalize(ball.velocity);
        let max = f64::from(ball.max_velocity);
        (1.0 - dot(heading, dir)).abs() < ALIGN_DOT
            && length_sq(ball.velocity) > ALIGN_SPEED_SQ * max * max
    }
    /// The target's `WarpDistance` (0x100209f0): where a ball `t` seconds into its
    /// warp is and how fast it moves, and whether it has dropped out. Phases: speed
    /// grows as e^(3t) until T1 = ln(S/3)/3, cruises at S until T2 =
    /// (L*S - 2S + 3D)/(3S), then decays as e^(T2-t)*S/3 until below the ball's
    /// maximum velocity. The target computes the factor product and the exponentials
    /// in x87 extended precision; here they are doubles (sub-metre differences).
    fn warp_distance(ball: &Ball, factor: i64, t: f64) -> (Vector, Vector, bool) {
        let d_total = ball.warp_distance;
        // Alignment can take us exactly to the requested standoff. There is no
        // travel phase in this case and the logarithmic profile requires S > 0.
        if d_total == 0.0 {
            return (ball.goal, [0.0; 3], true);
        }
        let full = factor as f64 * 0.1 * AU;
        let s = if full < 1.5 * d_total { full } else { 1.5 * d_total };
        let l = (s / 3.0).ln();
        let t1 = l / 3.0;
        let t2 = (l * s - 2.0 * s + 3.0 * d_total) / (3.0 * s);
        let delta = sub(ball.position, ball.goal);
        let len = length(delta);
        let dir = if len != 0.0 { scale(delta, 1.0 / len) } else { delta };
        let at = |travelled: f64| add(ball.goal, scale(dir, d_total - travelled));
        if t1 > t {
            let travelled = (3.0 * t).exp();
            (at(travelled), scale(dir, travelled * -3.0), false)
        } else if t2 > t {
            // The target uses 3*T1 here, not L.
            let travelled = (3.0 * t1 - (3.0 * t + 1.0)) * s / -3.0;
            (at(travelled), scale(dir, -s), false)
        } else {
            let e = ((3.0 * s * t1 - 3.0 * t * s - 2.0 * s + 3.0 * d_total) / s / 3.0).exp();
            let third = s * (1.0 / 3.0);
            let travelled = (d_total * 3.0 - s - e * (third * 3.0) + third * 3.0) / 3.0;
            let speed = (e * third).abs();
            let dropped = f64::from(ball.max_velocity) > speed;
            (at(travelled), scale(dir, -speed), dropped)
        }
    }
    /// `Integrate`: the closed-form step under acceleration `a` and friction.
    fn integrate(&self, p: Vector, v: Vector, a: Vector, m: f64, time_factor: f64) -> (Vector, Vector) {
        self.integrate_for(p, v, a, m, time_factor, self.dt)
    }
    /// `Integrate` over `t` seconds: no time changes nothing, and part of a tick
    /// decays by its own `exp(-k/m*t)` (0x1001d5fb-0x1001d632).
    fn integrate_for(&self, p: Vector, v: Vector, a: Vector, m: f64, time_factor: f64, t: f64) -> (Vector, Vector) {
        if t == 0.0 {
            return (p, v);
        }
        let k = self.friction;
        let time_factor = if t == self.dt { time_factor } else { (-(k / m * t)).exp() };
        let k2 = k * k;
        let mut np = [0.0; 3];
        let mut nv = [0.0; 3];
        for i in 0..3 {
            let inner = m * a[i] * (time_factor - 1.0) + k * (a[i] * t + v[i] - time_factor * v[i]);
            np[i] = (m * inner + p[i] * k2) * (1.0 / k2);
            nv[i] = (m * a[i] - (m * a[i] - v[i] * k) * time_factor) * (1.0 / k);
        }
        (np, nv)
    }

    /// Advance every free ball by one tick and return the new tick. Every ball's
    /// behaviour is computed from the current state first, then the collisions it
    /// meets, then every ball is integrated (`Ballpark::Evolve`, Ballpark.cpp:318-392).
    pub fn evolve(&mut self) -> i32 {
        if self.mobile.is_empty() {
            self.tick = self.tick.wrapping_add(1);
            return self.tick;
        }
        let mut buffers = self.scratch.take().unwrap_or_default();
        let FrameBuffers { accelerations, homing, next, pass } = buffers.as_mut();
        accelerations.clear();
        accelerations.reserve(self.mobile.len());
        homing.clear();
        next.clear();
        next.reserve(self.mobile.len());
        for &id in &self.mobile {
            let ball = &self.balls[&id];
            let real_warp = matches!(ball.mode, Mode::Warp { .. })
                && ball.effect_stamp == NOT_WARPING
                && Self::aligned_for_warp(ball);
            let (a, goal, velocity) = match ball.mode {
                Mode::Goto => (self.goto_thrust(ball, ball.goal), ball.goal, ball.velocity),
                Mode::Follow { target, range } => match self.follow_goal(ball, target, range) {
                    Some(goal) => (self.goto_thrust(ball, goal), goal, ball.velocity),
                    None => ([0.0; 3], ball.goal, ball.velocity),
                },
                Mode::Orbit { target, range } => match self.orbit_thrust(ball, target, range) {
                    Some((a, goal)) => (a, goal, ball.velocity),
                    None => ([0.0; 3], ball.goal, ball.velocity),
                },
                Mode::Stop => {
                    let mut v = ball.velocity;
                    v[1] = (v[1] - 0.07 * v[1]) * 0.934_579_439_252_336_4;
                    ([0.0; 3], ball.goal, v)
                }
                // In warp: no thrust; aligned: the warp proper starts this tick
                // (RealWarp, below); otherwise thrust toward the goal to align.
                Mode::Warp { .. } if ball.effect_stamp != NOT_WARPING => ([0.0; 3], ball.goal, ball.velocity),
                Mode::Warp { .. } if real_warp => ([0.0; 3], ball.goal, ball.velocity),
                Mode::Warp { .. } => (self.goto_thrust(ball, ball.goal), ball.goal, ball.velocity),
                Mode::Rigid => ([0.0; 3], ball.goal, ball.velocity),
                Mode::Missile { target, range, owner } => {
                    if let Some(other) = self.balls.get(&target) {
                        homing.push((id, target, owner, ball.position, other.position));
                    }
                    let (a, goal) = self.missile_thrust(ball, target, range);
                    (a, goal, ball.velocity)
                }
            };
            accelerations.push(Behaviour { id, thrust: a, goal, velocity, real_warp });
        }
        let tick = self.tick;
        // The behaviour writes its goal, velocity and warp start in place before any
        // collision is weighed (`EvolveBehaviorForBall`, Ballpark.cpp:541-584).
        for behaviour in accelerations.iter() {
            let ball = self.balls.get_mut(&behaviour.id).expect("listed ball");
            ball.goal = behaviour.goal;
            ball.velocity = behaviour.velocity;
            if behaviour.real_warp {
                // RealWarp: stop min_range short, measured from the ball's side.
                let Mode::Warp { min_range, .. } = ball.mode else { unreachable!() };
                let toward = normalize(sub(ball.position, ball.goal));
                ball.goal = add(ball.goal, scale(toward, min_range));
                ball.effect_stamp = tick;
                ball.warp_distance = length(sub(ball.goal, ball.position));
                ball.flags &= !FLAG_MASSIVE;
            }
        }
        // Gradient and integration share one pass in id order (Ballpark.cpp:334-386,
        // the target's 0x1001c705-0x1001cb82). A ball's next state takes effect only
        // after the pass, so the balls after it still meet it where it was; but a
        // ball dropping out of warp is solid at its warp exit at once (`WarpDistance`
        // sets `isMassive` and the drop writes `mNewPos` and `mNewVel`), so the balls
        // after it meet it there this same tick.
        pass.begin(accelerations.len());
        for (slot, behaviour) in accelerations.iter().enumerate() {
            let id = behaviour.id;
            let ball = &self.balls[&id];
            let a = add(behaviour.thrust, self.gradient(slot, ball, accelerations, pass));
            let inertia = ball.mass * f64::from(ball.agility);
            let time_factor = ball.time_factor;
            let (p, v) = match ball.mode {
                Mode::Warp { factor, .. } if ball.effect_stamp != NOT_WARPING => {
                    let t = f64::from(tick.wrapping_sub(ball.effect_stamp)) * self.dt;
                    let (wp, wv, dropped) = Self::warp_distance(ball, factor, t);
                    if dropped {
                        // Later balls in this pass query the exit, even when the
                        // ordinary step below moves less than one box width.
                        let ball = self.balls.get_mut(&id).expect("listed ball");
                        ball.mode = Mode::Stop;
                        ball.effect_stamp = 0;
                        if ball.cloaked == 0 {
                            ball.flags |= FLAG_MASSIVE;
                        }
                        ball.position = wp;
                        ball.velocity = wv;
                        if self.spatial {
                            Self::index(&mut self.bubbles, &mut self.partition, ball, self.dt);
                        }
                        pass.forget(slot);
                        self.integrate(wp, wv, a, inertia, time_factor)
                    } else {
                        (wp, wv)
                    }
                }
                _ => self.integrate(ball.position, ball.velocity, a, inertia, time_factor),
            };
            next.push((id, p, v));
        }
        for &(id, p, v) in next.iter() {
            let ball = self.balls.get_mut(&id).expect("listed ball");
            // Even the last few centimetres of a coast can cross a box face.
            // Both indexes skip unchanged box configurations themselves.
            let moved = p != ball.position;
            ball.position = p;
            ball.velocity = v;
            if moved && self.spatial {
                Self::index(&mut self.bubbles, &mut self.partition, ball, self.dt);
            }
        }
        for &(missile, target, owner, missile_was, target_was) in homing.iter() {
            self.end_missile(missile, target, owner, missile_was, target_was);
        }
        // Never pin a rare dense grid's quadratic high-water mark in an
        // otherwise small system. No collision candidates survive a frame.
        if pass.candidates.capacity() > 4096 {
            pass.candidates = Vec::new();
        }
        self.scratch = Some(buffers);
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }
    /// After an evolution: a missile whose owner is gone, in another bubble or
    /// cloaked is orphaned (the server's self-collision, Ballpark.cpp:466-474); one
    /// that touched its target during the tick hit it.
    fn end_missile(&mut self, missile: i64, target: i64, owner: i64, missile_was: Vector, target_was: Vector) {
        let (Some(ball), Some(other)) = (self.balls.get(&missile), self.balls.get(&target)) else { return };
        let bubble = self.bubbles.bubble_of(missile);
        let orphaned = self
            .balls
            .get(&owner)
            .is_none_or(|o| o.cloaked != 0 || (bubble.is_some() && self.bubbles.bubble_of(owner) != bubble));
        let end = if orphaned {
            MissileEnd::Orphaned { missile }
        } else {
            let reach = f64::from(ball.radius) + f64::from(other.radius);
            let before = sub(missile_was, target_was);
            let after = sub(ball.position, other.position);
            match missile_contact(before, after, reach) {
                Some(fraction) => MissileEnd::Hit { missile, target, fraction },
                None => return,
            }
        };
        self.missile_ends.push(end);
    }
}

/// One ball's behaviour this tick (`EvolveBehaviorForBall`): its thrust (`mLastG`),
/// goal and velocity, and whether its warp proper starts now.
struct Behaviour {
    id: i64,
    thrust: Vector,
    goal: Vector,
    velocity: Vector,
    real_warp: bool,
}

/// What `Potential` reads of one ball, after every behaviour of the tick.
#[derive(Clone, Copy)]
struct Body {
    id: i64,
    free: bool,
    radius: f32,
    mass: f64,
    agility: f32,
    time_factor: f64,
    position: Vector,
    velocity: Vector,
    /// This tick's thrust (`mLastG`); none for a fixed ball.
    thrust: Vector,
    /// Where it would be a whole tick on with no collision (`Potential`'s first
    /// `Integrate` of each ball).
    ahead: Vector,
}

impl Body {
    fn of(park: &Ballpark, ball: &Ball, thrust: Vector) -> Self {
        let body = Self {
            id: ball.id,
            free: ball.is_free(),
            radius: ball.radius,
            mass: ball.mass,
            agility: ball.agility,
            time_factor: ball.time_factor,
            position: ball.position,
            velocity: ball.velocity,
            thrust,
            ahead: ball.position,
        };
        body.at(park, ball.position)
    }
    /// The same ball placed at `position`.
    fn at(self, park: &Ballpark, position: Vector) -> Self {
        let (ahead, _) = park.integrate(position, self.velocity, self.thrust, self.inertia(), self.time_factor);
        Self { position, ahead, ..self }
    }
    /// The mass a collision weighs (`Potential`, 0x1001d9ed-0x1001dace): a free
    /// ball's `mMass * mAgility`, a fixed one's `FIXED_MASS`.
    fn inertia(&self) -> f64 {
        if self.free {
            self.mass * f64::from(self.agility)
        } else {
            FIXED_MASS
        }
    }
}

/// The collision a ball keeps this tick: the push (`mLastC`) and the fraction of
/// the tick its contact came (`mLastCollision`, -1 for none yet).
struct Contact {
    push: Vector,
    at: f64,
}

/// A pair farther apart than the sum of their radii and their moves this tick, by
/// more than this many metres plus `SWEEP_SLACK` of their distance, cannot touch:
/// `Potential` would find no contact (rounding in its quadratic is far smaller).
const SWEEP_MARGIN: f64 = 1.0;
const SWEEP_SLACK: f64 = 1.0e-6;

/// A solid ball as the collision sweep sees it: its body, how far it can reach this
/// tick (radius plus its own predicted move) and whether it is space junk.
#[derive(Clone, Copy)]
struct Swept {
    body: Body,
    extent: f64,
    junk: bool,
}

impl Swept {
    fn of(park: &Ballpark, ball: &Ball, thrust: Vector) -> Self {
        let body = Body::of(park, ball, thrust);
        let junk = ball.flags & FLAG_SPACE_JUNK != 0;
        Self { body, extent: f64::from(body.radius) + length(sub(body.ahead, body.position)), junk }
    }
    /// Whether `other` could push this ball this tick: junk never pushes a ball that
    /// is not junk (`Gradient`, 0x1001d95b), and a pair farther apart than their
    /// reaches plus the margin cannot touch.
    fn may_touch(&self, other: &Swept) -> bool {
        if other.junk && !self.junk {
            return false;
        }
        let limit = (self.extent + other.extent + SWEEP_MARGIN) / (1.0 - SWEEP_SLACK);
        length_sq(sub(self.body.position, other.body.position)) <= limit * limit
    }
}

#[derive(Default)]
struct FrameBuffers {
    accelerations: Vec<Behaviour>,
    /// Each homing missile with its target and owner, and both positions now.
    homing: Vec<(i64, i64, i64, Vector, Vector)>,
    next: Vec<(i64, Vector, Vector)>,
    pass: Pass,
}

/// What the collision pass works out once a tick: each ball's swept body (a free
/// ball's from its behaviour's thrust, a fixed ball's with none) and, for each spot
/// in the partition and bubble, the solid balls met there.
#[derive(Default)]
struct Pass {
    free: Vec<Option<Swept>>,
    met: GridMap<(Option<u64>, Spot), std::ops::Range<usize>>,
    candidates: Vec<Swept>,
    walk: Walk,
    near: Vec<i64>,
}

impl Pass {
    fn begin(&mut self, count: usize) {
        self.free.clear();
        self.free.resize(count, None);
        self.met.clear();
        self.candidates.clear();
    }
    fn mobile(&mut self, park: &Ballpark, ball: &Ball, slot: usize, thrust: Vector) -> Swept {
        *self.free[slot].get_or_insert_with(|| Swept::of(park, ball, thrust))
    }
    /// The balls a ball meets, itself among them, in the order it weighs them
    /// (`GetNearbyBalls` with `collisionCase1`, 0x100331b0-0x10033305): near it in the
    /// partition, solid, visible, not missiles, and in its bubble unless global. The
    /// same for every ball at its spot in its bubble.
    fn met(&mut self, park: &Ballpark, behaviours: &[Behaviour], id: i64) -> std::ops::Range<usize> {
        let Some(spot) = park.partition.spot(id) else { return 0..0 };
        let bubble = park.bubbles.bubble_of(id);
        let at = (bubble, spot);
        if let Some(range) = self.met.get(&at) {
            range.clone()
        } else {
            park.partition.near(id, &mut self.walk, &mut self.near);
            // Nothing else in this walk can use a cached candidate list.
            // Skip the collision prediction but still integrate the ball.
            if self.near.as_slice() == [id] {
                return 0..0;
            }
            let start = self.candidates.len();
            for i in 0..self.near.len() {
                let id = self.near[i];
                let other = &park.balls[&id];
                if other.flags & FLAG_MASSIVE != 0
                    && other.cloaked == 0
                    && !matches!(other.mode, Mode::Missile { .. })
                    && (other.flags & FLAG_GLOBAL != 0 || park.bubbles.bubble_of(id) == bubble)
                {
                    // A fixed body never has a behaviour. Reuse the ball
                    // we just checked, preserving the partition walk order.
                    let swept = if other.is_free() {
                        let slot = behaviours.binary_search_by_key(&id, |b| b.id)
                            .expect("every free ball has a behaviour");
                        self.mobile(park, other, slot, behaviours[slot].thrust)
                    } else {
                        Swept::of(park, other, [0.0; 3])
                    };
                    self.candidates.push(swept);
                }
            }
            let range = start..self.candidates.len();
            self.met.insert(at, range.clone());
            range
        }
    }
    /// The ball in `slot` changed during the pass (it dropped out of warp): forget
    /// everything worked out from it.
    fn forget(&mut self, slot: usize) {
        self.free[slot] = None;
        self.met.clear();
        self.candidates.clear();
    }
}

/// `Quadratic` (Ballpark.cpp:1437-1452), inlined in the target at 0x1001de41-0x1001deda.
fn quadratic(a: f64, b: f64, c: f64) -> Option<(f64, f64)> {
    if a == 0.0 {
        return None;
    }
    let det = b * b - 4.0 * a * c;
    if det < 0.0 {
        return None;
    }
    let det = det.sqrt();
    Some(((-b + det) * 0.5 / a, (-b - det) * 0.5 / a))
}

impl Ballpark {
    /// `Gradient` (Ballpark.cpp:1030-1061, the target's 0x1001d870) for the ball in
    /// `slot`: the push (`mLastC`) of the latest contact it meets this tick, from the
    /// state every behaviour of the tick has written. None for a ball that is not
    /// solid, or a missile: a missile's own contact never moves it (`Potential` keeps
    /// no push against its target, the only ball it meets, Partition.cpp:308-318).
    ///
    /// It meets what `GetCollisionCandidates` finds (`GetNearbyBalls` with
    /// `collisionCase1`, Partition.cpp:344-445, the target's 0x10032f90; see
    /// `Pass::met`), less those `Gradient` skips (0x1001d8f5-0x1001d965):
    /// space junk never pushes a ball that is not junk. The order they are weighed in
    /// counts: `Potential` keeps the first of two equal contacts, and a ball overlapping
    /// a far heavier free one rescales whatever push it already held. A pair too far
    /// apart to touch this tick is passed over, as `Potential` would find no contact.
    fn gradient(&self, slot: usize, ball: &Ball, behaviours: &[Behaviour], pass: &mut Pass) -> Vector {
        if !self.spatial || self.balls.len() == 1 {
            return [0.0; 3];
        }
        let id = ball.id;
        if ball.flags & FLAG_MASSIVE == 0 || matches!(ball.mode, Mode::Missile { .. }) {
            return [0.0; 3];
        }
        let range = pass.met(self, behaviours, id);
        if range.is_empty() || (range.len() == 1 && pass.candidates[range.start].body.id == id) {
            return [0.0; 3];
        }
        let me = pass.mobile(self, ball, slot, behaviours[slot].thrust);
        let mut contact = Contact { push: [0.0; 3], at: -1.0 };
        for other in &pass.candidates[range] {
            if other.body.id != id && me.may_touch(other) {
                self.potential(&me.body, &other.body, 0, &mut contact);
            }
        }
        contact.push
    }

    /// `Potential` (Ballpark.cpp:1066-1335), checked against the target at 0x1001d9e0:
    /// the push `me` takes from `other` this tick. Both are predicted a whole tick on
    /// to find when their spheres first touch; at a later contact `me` bounces (off a
    /// fixed ball, or elastically by base mass), and the push is the acceleration
    /// that carries it there. Balls already overlapping are pushed apart instead:
    /// two free ones by re-running the contact from just outside each other, pro rata
    /// of their masses; otherwise by force. The latest contact of the tick wins, the
    /// stronger of two at once.
    fn potential(&self, me: &Body, other: &Body, depth: u8, contact: &mut Contact) {
        let dt = self.dt;
        let reach = f64::from(me.radius) + f64::from(other.radius);
        let (m1, m2) = (me.inertia(), other.inertia());
        let (p1, q1) = (me.ahead, other.ahead);
        let p0q0 = sub(me.position, other.position);
        let dpq = sub(sub(p1, me.position), sub(q1, other.position));
        let p0q0_2 = dot(p0q0, p0q0);
        let reach_2 = reach * reach;
        let mut s = -1.0;
        match quadratic(dot(dpq, dpq), 2.0 * dot(p0q0, dpq), p0q0_2 - reach_2) {
            Some((s1, s2)) => {
                if (0.0..=1.0).contains(&s1) {
                    s = s1;
                }
                if (0.0..=1.0).contains(&s2) && s2 < s1 {
                    s = s2;
                }
                if p0q0_2 < reach_2 {
                    s = 0.0;
                }
                if s < 0.0 {
                    return;
                }
            }
            None if p0q0_2 < reach_2 => s = 0.0,
            None => return,
        }
        let a1 = if s > 0.0 {
            let (p1, vp1) = self.integrate_for(me.position, me.velocity, me.thrust, m1, me.time_factor, dt * s);
            let (q1, vq1) = self.integrate_for(other.position, other.velocity, other.thrust, m2, other.time_factor, dt * s);
            let normal = normalize(sub(q1, p1));
            let v1 = dot(vp1, normal);
            let bounced = if other.free {
                let (mm1, mm2) = (me.mass, other.mass);
                let v2 = dot(vq1, normal);
                let v1p = (mm1 * v1 - mm2 * v1 + 2.0 * mm2 * v2) / (mm1 + mm2);
                add(vp1, scale(normal, v1p - v1))
            } else {
                sub(vp1, scale(normal, 2.0 * v1))
            };
            let (_, after) = self.integrate_for(p1, bounced, me.thrust, m1, me.time_factor, (1.0 - s) * dt);
            // The acceleration that reaches `after` in one tick:
            // -(-m1*G + tf*m1*G - tf*v*k + after*k) / m1 / (tf - 1).
            let (k, tf) = (self.friction, me.time_factor);
            let sum = add(
                sub(add(scale(me.thrust, -m1), scale(me.thrust, tf * m1)), scale(scale(me.velocity, tf), k)),
                scale(after, k),
            );
            divide(divide(scale(sum, -1.0), m1), tf - 1.0)
        } else {
            let normal = if p0q0_2 == 0.0 {
                [if me.id > other.id { 1.0 } else { -1.0 }, 0.0, 0.0]
            } else {
                normalize(sub(other.position, me.position))
            };
            let dist = reach - p0q0_2.sqrt() + COLLISION_CLEARANCE;
            let d1 = m2 / (m1 + m2) * dist;
            let d2 = m1 / (m1 + m2) * dist;
            let escape = -d1 / (dt * (1.0 / (m1 + dt * self.friction)) * m1);
            if me.free && other.free && depth < MAX_COLLISION_DEPTH {
                let clear_me = me.at(self, sub(me.position, scale(normal, d1)));
                let clear_other = other.at(self, add(other.position, scale(normal, d2)));
                self.potential(&clear_me, &clear_other, depth + 1, contact);
                if m2 / m1 > LIGHT_PARTY_RATIO {
                    contact.push = scale(normalize(contact.push), dist);
                }
                let separating = dot(sub(other.velocity, me.velocity), normal);
                if separating > SEPARATING_SPEED {
                    return;
                }
                // Slow closing pairs may never cross the artificial clearance
                // during the recursive sweep. Push in the pair's moving frame,
                // preserving the shared forward motion and all lateral velocity.
                scale(normal, (escape + separating * (m2 / (m1 + m2))) / dt)
            } else {
                let along = dot(me.thrust, normal);
                sub(divide(sub(scale(normal, escape), me.velocity), dt), scale(normal, along))
            }
        };
        if s >= contact.at {
            let push = scale(a1, COLLISION_DAMPING);
            if s != contact.at {
                contact.push = push;
                contact.at = s;
            } else if length_sq(push) > length_sq(contact.push) {
                contact.push = push;
            }
        }
    }
}

/// The first fraction of a tick at which a missile touches its target, from their
/// separation (`missile - target`) before and after it: the spheres meet when their
/// centres are `reach` (the sum of the radii) apart, each moving in a straight line
/// over the tick. The source finds the same contact through its box partition
/// (`DispatchCollisions`); the straight-line sweep is this server's test.
pub fn missile_contact(before: Vector, after: Vector, reach: f64) -> Option<f64> {
    let c = length_sq(before) - reach * reach;
    if c <= 0.0 {
        return Some(0.0);
    }
    let d = sub(after, before);
    let a = length_sq(d);
    let b = 2.0 * dot(before, d);
    if a == 0.0 || b >= 0.0 {
        return None;
    }
    // When still approaching at the end, that endpoint is the segment's
    // closest point. Test it directly rather than rounding an exact hit past 1.
    let end = length_sq(after) - reach * reach;
    if dot(after, d) <= 0.0 && end >= 0.0 {
        return (end == 0.0).then_some(1.0);
    }
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return (end <= 0.0).then_some(1.0);
    }
    // Equivalent first root without subtracting nearly equal magnitudes.
    let s = 2.0 * c / (-b + disc.sqrt());
    (s <= 1.0 || end <= 0.0).then_some(s.min(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_bodies_follow_the_full_ball_order_through_refits_and_removals() {
        let mut park = Ballpark::new(i32::MAX, 100);
        let check = |park: &Ballpark| {
            let all: Vec<_> = park.balls().filter(|b| b.is_free()).map(|b| b.id).collect();
            assert_eq!(park.mobile.iter().copied().collect::<Vec<_>>(), all);
        };
        for id in [30, 9, 12, -20, 19] {
            park.add(Ball::rigid(id, 10.0, [id as f64 * 100.0, 0., 0.], FLAG_MASSIVE)).unwrap();
        }
        assert_eq!(park.balls().map(|b| b.id).collect::<Vec<_>>(), [-20, 9, 12, 19, 30]);
        check(&park);
        assert_eq!(park.evolve(), i32::MIN);
        for id in [9, 30, -20] {
            park.set_free(id, 1_000_000., 1., 100.).unwrap();
            check(&park);
        }
        park.set_rigid(30).unwrap();
        check(&park);
        let ball = park.remove(9).unwrap();
        check(&park);
        park.add(ball).unwrap();
        check(&park);
        park.evolve();
        check(&park);
    }

    fn ship(position: Vector) -> Ball {
        // A frigate-like hull: 1,200,000 kg, agility 3.2, 330 m/s, 40 m.
        Ball::free(1, 40.0, 1_200_000.0, 330.0, 3.2, position, [0.0; 3], FLAG_MASSIVE | FLAG_INTERACTIVE)
    }

    #[test]
    fn a_warp_already_at_its_standoff_ends_without_entering_the_travel_curve() {
        for distance in [99_999.0, 100_000.0, 100_001.0] {
            let mut park = Ballpark::new(101, 1);
            let mut hull = ship([0.0; 3]);
            hull.velocity = [330.0, 0.0, 0.0];
            park.add(hull).unwrap();
            park.set_speed_fraction(1, 1.0).unwrap();
            park.warp_to(1, [distance, 0.0, 0.0], 100_000.0, 30).unwrap();
            park.evolve();
            let ball = park.ball(1).unwrap();
            assert!(finite(ball.position) && finite(ball.velocity));
            if distance == 100_000.0 {
                assert_eq!(ball.position, [0.0; 3]);
                assert_eq!(ball.mode, Mode::Stop);
            }
            park.stop(1).unwrap();
        }
    }

    #[test]
    fn later_balls_meet_the_ship_at_its_warp_exit_only_when_visible() {
        // The ordinary exit straddles a partition face. The preceding position
        // misses the neighbour even though it overlaps the actual exit.
        let origin = 1_536_000_000_880.0;
        for cloaked in [false, true] {
            let mut park = Ballpark::new(100, 3);
            park.add(ship([origin, 7_000.0, 7_000.0])).unwrap();
            if cloaked { park.cloak(1).unwrap(); }
            park.set_speed_fraction(1, 1.0).unwrap();
            park.warp_to(1, [origin + AU, 7_000.0, 7_000.0], 0.0, 30).unwrap();
            let mut exit = None;
            for _ in 0..90 {
                let ball = park.ball(1).unwrap();
                if park.in_warp(1) {
                    let t = f64::from(park.tick() - ball.effect_stamp);
                    let (point, _, dropped) = Ballpark::warp_distance(ball, 30, t);
                    if dropped {
                        exit = Some(point);
                        break;
                    }
                }
                park.evolve();
            }
            let mut other = ship(add(exit.expect("warp ended"), [60.0, 0.0, 0.0]));
            other.id = 2;
            park.add(other).unwrap();
            park.evolve();
            let ball = park.ball(1).unwrap();
            assert_eq!(ball.mode, Mode::Stop);
            assert_eq!(ball.flags & FLAG_MASSIVE != 0, !cloaked);
            assert_eq!(park.ball(2).unwrap().velocity[0] > 100.0, !cloaked);
            if cloaked {
                park.uncloak(1).unwrap();
                assert_ne!(park.ball(1).unwrap().flags & FLAG_MASSIVE, 0);
            }
        }
    }

    #[test]
    fn the_last_fraction_of_a_metre_of_coasting_can_change_bubbles() {
        let width = crate::bubbles::TOP_BOX_WIDTH;
        let face = 1_536_000_000_000.0 + width;
        for (speed, distance) in [(0.25, 0.5), (330.0, 1_266.7)] {
            let mut park = Ballpark::new(100, 3);
            let neighbour = Ball { id: 2, ..ship([face + 500.0, 500.0, 500.0]) };
            let outside = Ball { id: 3, ..ship([face - width - 1_000.0, 500.0, 500.0]) };
            park.add(neighbour).unwrap();
            park.add(outside).unwrap();
            let mut coast = ship([face - distance, 500.0, 500.0]);
            coast.velocity = [speed, 0.0, 0.0];
            park.add(coast).unwrap();
            let (from, to) = (park.bubble_of(3), park.bubble_of(2));
            assert_ne!(from, to);
            assert_eq!(park.bubble_of(1), from);
            park.take_bubble_transitions();
            for _ in 0..90 { park.evolve(); }
            assert!(park.ball(1).unwrap().position[0] > face);
            assert_eq!(park.bubble_of(1), to);
            assert_eq!(park.take_bubble_transitions(), [Transition { ball: 1, from, to }]);
        }
    }

    #[test]
    fn a_slow_overtake_cannot_pass_through_another_ship() {
        let origin = 1_536_000_000_000.0;
        for speed in [329.25, 329.5, 329.67, 329.75] {
            let mut park = Ballpark::new(100, 2);
            let mut rear = ship([origin, 120.0, 120.0]);
            rear.velocity = [330.0, 0.0, 0.0];
            let mut front = ship([origin + 90.0, 120.0, 120.0]);
            front.id = 2;
            front.max_velocity = speed;
            front.velocity = [f64::from(speed), 0.0, 0.0];
            for ball in [rear, front] {
                let id = ball.id;
                park.add(ball).unwrap();
                park.goto_direction(id, [1.0, 0.0, 0.0]).unwrap();
            }
            for _ in 0..500 {
                park.evolve();
                let (rear, front) = (park.ball(1).unwrap(), park.ball(2).unwrap());
                let gap = front.position[0] - rear.position[0];
                assert!(gap > 79.0, "centre separation {gap} at {speed} m/s");
                assert!(rear.velocity[0] > 320.0 && front.velocity[0] > 320.0);
            }
        }
    }

    #[test]
    fn a_ship_heading_somewhere_reaches_its_speed_along_the_direction() {
        let mut park = Ballpark::new(100, 16);
        park.add(ship([0.0; 3])).unwrap();
        park.goto_direction(1, [0.0, 0.0, 1.0]).unwrap();
        assert_eq!(park.ball(1).unwrap().speed_fraction, 1.0);
        for _ in 0..60 {
            park.evolve();
        }
        let ball = park.ball(1).unwrap();
        assert_eq!(park.tick(), 160);
        assert!(ball.velocity[0].abs() < 1e-9 && ball.velocity[1].abs() < 1e-9);
        assert!((ball.velocity[2] - 330.0).abs() < 0.5, "{:?}", ball.velocity);
        assert!(ball.position[2] > 10_000.0);
    }

    #[test]
    fn integration_is_the_closed_form_exponential_approach() {
        // v(t) = (m a / k)(1 - e^(-k t / m)) from rest.
        let park = Ballpark::new(0, 1);
        let m = 1_200_000.0 * 3.2;
        let tf = (-FRICTION / m).exp();
        let (_, v) = park.integrate([0.0; 3], [0.0; 3], [0.0, 0.0, 100.0], m, tf);
        let expected = m * 100.0 / FRICTION * (1.0 - tf);
        assert!((v[2] - expected).abs() < 1e-9);
    }

    #[test]
    fn stopping_keeps_the_target_damping_on_y_only() {
        let mut park = Ballpark::new(0, 4);
        let mut ball = ship([0.0; 3]);
        ball.velocity = [100.0, 100.0, 0.0];
        park.add(ball).unwrap();
        park.evolve();
        let v = park.ball(1).unwrap().velocity;
        // Both decay through friction; y is damped further first.
        assert!(v[1] < v[0] && v[0] < 100.0);
    }

    #[test]
    fn a_warp_aligns_then_lands_short_of_its_goal_by_the_minimum_range() {
        let mut park = Ballpark::new(0, 4);
        park.add(ship([0.0; 3])).unwrap();
        // A goal under 100 km is just flown to.
        park.warp_to(1, [0.0, 0.0, 50_000.0], 0.0, 30).unwrap();
        assert_eq!(park.ball(1).unwrap().mode, Mode::Goto);
        let goal = [0.0, 0.0, 10.0 * AU];
        park.warp_to(1, goal, 15_000.0, 30).unwrap();
        let mut entered = None;
        let mut left = None;
        for tick in 0..400 {
            park.evolve();
            let (stamp, flags, mode) = {
                let ball = park.ball(1).unwrap();
                (ball.effect_stamp, ball.flags, ball.mode)
            };
            if entered.is_none() && stamp > 0 {
                entered = Some(tick);
                assert_eq!(flags & FLAG_MASSIVE, 0, "not solid in warp");
                assert_eq!(park.stop(1), Err(DestinyError::Invalid), "no stopping in warp");
            }
            if entered.is_some() && mode == Mode::Stop {
                left = Some(tick);
                break;
            }
        }
        let (entered, left) = (entered.expect("aligned and warped"), left.expect("dropped out"));
        assert!(entered > 3, "aligning to 75% speed takes a few seconds");
        // 3 AU/s cruise over 10 AU: tens of seconds, not hundreds.
        assert!(left - entered < 60, "warp took {} s", left - entered);
        let ball = park.ball(1).unwrap();
        let short = goal[2] - ball.position[2];
        assert!((short - 15_000.0).abs() < 2_000.0, "landed {short} m short");
        assert!(ball.flags & FLAG_MASSIVE != 0);
        assert!(length(ball.velocity) < 330.0);
    }

    #[test]
    fn a_warp_from_a_standstill_needs_its_speed_fraction_raised() {
        // WarpTo keeps the speed fraction (only GotoPoint raises a zero one), so a
        // stopped ship told only to warp never aligns: the server raises it first.
        let goal = [0.0, 0.0, 10.0 * AU];
        let run = |raise: bool| {
            let mut park = Ballpark::new(0, 4);
            park.add(ship([0.0; 3])).unwrap();
            assert!(park.would_warp(1, goal) && !park.would_warp(1, [0.0, 0.0, 50_000.0]));
            if raise {
                park.set_speed_fraction(1, 1.0).unwrap();
            }
            park.warp_to(1, goal, 0.0, 30).unwrap();
            assert!(!park.in_warp(1), "aligning is not warp proper");
            (0..60).any(|_| {
                park.evolve();
                park.in_warp(1)
            })
        };
        assert!(!run(false), "speed fraction 0: never reaches 75% speed");
        assert!(run(true), "full speed: aligns and warps");
    }

    #[test]
    fn a_ship_warping_away_leaves_its_bubble() {
        let mut park = Ballpark::new(0, 8);
        park.add(ship([0.0; 3])).unwrap();
        park.add(Ball::rigid(2, 50.0, [1_000.0, 0.0, 0.0], FLAG_MASSIVE)).unwrap();
        let here = park.bubble_of(1).unwrap();
        assert_eq!(park.bubble_of(2), Some(here));
        assert_eq!(park.bubble_members(here).collect::<Vec<_>>(), vec![1, 2]);
        park.take_bubble_transitions();
        park.set_speed_fraction(1, 1.0).unwrap();
        park.warp_to(1, [0.0, 0.0, 10.0 * AU], 0.0, 30).unwrap();
        for _ in 0..30 {
            park.evolve();
        }
        assert_ne!(park.bubble_of(1), Some(here));
        assert_eq!(park.bubble_members(here).collect::<Vec<_>>(), vec![2]);
        assert!(park.take_bubble_transitions().iter().all(|t| t.ball == 1));
        park.remove(1);
        assert!(park.take_bubble_transitions().last().is_some_and(|t| t.to.is_none()));
    }

    #[test]
    fn following_closes_to_range_and_orbiting_circles() {
        let mut park = Ballpark::new(0, 4);
        park.add(ship([0.0; 3])).unwrap();
        park.add(Ball::rigid(2, 5000.0, [0.0, 0.0, 30_000.0], FLAG_MASSIVE)).unwrap();
        park.follow(1, 2, 500.0).unwrap();
        park.set_speed_fraction(1, 1.0).unwrap();
        for _ in 0..200 {
            park.evolve();
        }
        // The thrust eases within one tick's reach (radius + speed), so the ship
        // settles a little inside the requested range and comes to rest.
        let ball = park.ball(1).unwrap();
        let gap = length(sub(ball.position, [0.0, 0.0, 30_000.0])) - 5040.0;
        assert!((400.0..=500.0).contains(&gap), "gap {gap}");
        assert!(length(ball.velocity) < 5.0, "still moving {:?}", ball.velocity);
        park.orbit(1, 2, 2000.0).unwrap();
        for _ in 0..300 {
            park.evolve();
        }
        let dist = length(sub(park.ball(1).unwrap().position, [0.0, 0.0, 30_000.0]));
        assert!((dist - 7040.0).abs() < 400.0, "orbit distance {dist}");
        assert_eq!(park.follow(1, 1, 10.0), Err(DestinyError::Invalid));
        assert_eq!(park.goto_direction(2, [1.0, 0.0, 0.0]), Err(DestinyError::Fixed));
        park.remove(2);
        assert_eq!(park.ball(1).unwrap().mode, Mode::Goto);
    }

    /// A Scourge Cruise Missile's ball (type 203: radius 300 m, mass 1,250 kg,
    /// agility 1,000, maxVelocity 3,750 m/s).
    fn missile(id: i64) -> Ball {
        Ball::free(id, 300.0, 1_250.0, 3_750.0, 1_000.0, [0.0; 3], [0.0; 3], 0)
    }

    #[test]
    fn first_contact_exactly_at_the_end_of_a_tick_counts_this_tick() {
        let origin = 1_536_000_000_000.0;
        let offset = 1_509.417_724_609_375;
        let mut park = Ballpark::new(100, 3);
        park.add(ship([origin, 0.0, 0.0])).unwrap();
        park.add(Ball { id: 2, ..ship([origin + offset, 0.0, 0.0]) }).unwrap();
        park.launch_missile(missile(3), 2, 1, true).unwrap();
        park.evolve();
        assert_eq!(distance(&park, 2, 3), 340.0);
        assert!(matches!(&park.take_missile_ends()[..], [MissileEnd::Hit { fraction: 1.0, .. }]));
        let before = [offset, 0.0, 0.0];
        assert_eq!(missile_contact(before, [340.0_f64.next_up(), 0.0, 0.0], 340.0), None);
        // Ending on the far surface still reports the earlier entry point.
        assert_eq!(missile_contact([300.0, 0.0, 0.0], [-100.0, 0.0, 0.0], 100.0), Some(0.5));
    }

    fn distance(park: &Ballpark, a: i64, b: i64) -> f64 {
        length(sub(park.ball(a).unwrap().position, park.ball(b).unwrap().position))
    }

    #[test]
    fn a_ship_flying_into_a_solid_fixed_ball_is_held_off_it_and_a_hollow_one_is_flown_through() {
        for (flags, solid) in [(FLAG_MASSIVE | FLAG_GLOBAL, true), (FLAG_GLOBAL, false)] {
            let mut park = Ballpark::new(0, 8);
            // A 1 km titan-sized body ahead; the ship flies on through where it is.
            park.add(Ball::rigid(9, 1_000.0, [0.0; 3], flags)).unwrap();
            park.add(ship([-3_000.0, 0.0, 0.0])).unwrap();
            park.goto_direction(1, [1.0, 0.0, 0.0]).unwrap();
            park.set_speed_fraction(1, 1.0).unwrap();
            let mut closest = f64::INFINITY;
            for _ in 0..60 {
                park.evolve();
                closest = closest.min(distance(&park, 1, 9));
            }
            if solid {
                // It presses on the hull without sinking into it (40 m + 1 km apart).
                assert!(closest > 1_000.0, "sank to {closest} m");
                assert!(park.ball(1).unwrap().position[0] < 0.0);
            } else {
                assert!(park.ball(1).unwrap().position[0] > 1_040.0, "a hollow ball held it");
            }
        }
    }

    /// Two frigates flying at each other along x from `from` m either side of `mid`.
    fn head_on(mid: f64, from: f64) -> Ballpark {
        let mut park = Ballpark::new(0, 8);
        let mut left = ship([mid - from, 480.0, 480.0]);
        left.velocity = [150.0, 0.0, 0.0];
        let mut right = ship([mid + from, 480.0, 480.0]);
        right.id = 2;
        right.velocity = [-150.0, 0.0, 0.0];
        park.add(left).unwrap();
        park.add(right).unwrap();
        park
    }

    #[test]
    fn equal_ships_meeting_head_on_trade_their_velocities() {
        // Both inside the 960 m partition box [0, 960) on every axis, near each other.
        let mut park = head_on(480.0, 200.0);
        let mut closest = f64::INFINITY;
        for _ in 0..4 {
            park.evolve();
            closest = closest.min(distance(&park, 1, 2));
        }
        let (l, r) = (park.ball(1).unwrap(), park.ball(2).unwrap());
        assert!(l.velocity[0] < 0.0 && r.velocity[0] > 0.0, "they did not bounce: {:?} {:?}", l.velocity, r.velocity);
        assert!((l.velocity[0] + r.velocity[0]).abs() < 1e-6, "momentum is not shared evenly");
        assert!(closest > 60.0, "they passed into each other: {closest} m");
    }

    #[test]
    fn ships_meeting_across_a_box_face_pass_through_until_they_share_a_box() {
        // x = 0 is a box face at every level. Neither ship sits in the other's box
        // until its own 40 m radius reaches over the face, so, as in the client, they
        // pass through each other in one tick and are pushed apart on the far side.
        let mut park = head_on(0.0, 200.0);
        for _ in 0..4 {
            park.evolve();
        }
        let (l, r) = (park.ball(1).unwrap(), park.ball(2).unwrap());
        assert!(l.position[0] > r.position[0], "they did not pass: {:?} {:?}", l.position, r.position);
        assert!(l.velocity[0] > 0.0 && r.velocity[0] < 0.0, "they turned back: {:?} {:?}", l.velocity, r.velocity);
        assert!(distance(&park, 1, 2) > 80.0, "they were not pushed apart");
    }

    #[test]
    #[ignore = "release timing for one crowded bubble converging inside one partition box"]
    fn crowded_bubble_evolve_timing() {
        use std::time::Instant;

        const TICKS: usize = 40;
        for pilots in [64_i64, 512] {
            let mut park = Ballpark::new(0, pilots as usize + 40);
            // Planets, moons and gates: global and solid, far off.
            for id in 0..40 {
                park.add(Ball::rigid(1_000_000 + id, 6_000_000.0, [1.0e9 * (id + 1) as f64, 0.0, 0.0], FLAG_MASSIVE | FLAG_GLOBAL)).unwrap();
            }
            let side = (pilots as f64).cbrt().ceil() as i64;
            for id in 0..pilots {
                let at = [(id % side) as f64 * 400.0, (id / side % side) as f64 * 400.0, (id / side / side) as f64 * 400.0];
                let mut hull = ship(at);
                hull.id = id + 1;
                park.add(hull).unwrap();
                park.goto_point(id + 1, [480.0; 3]).unwrap();
                park.set_speed_fraction(id + 1, 1.0).unwrap();
            }
            let mut ticks = Vec::with_capacity(TICKS);
            for _ in 0..TICKS {
                let started = Instant::now();
                park.evolve();
                ticks.push(started.elapsed());
            }
            ticks.sort_unstable();
            eprintln!(
                "{pilots} ships converging in one bubble, 40 global bodies, {TICKS} ticks: median {:.3} ms, max {:.3} ms",
                ticks[TICKS / 2].as_secs_f64() * 1000.0,
                ticks[TICKS - 1].as_secs_f64() * 1000.0,
            );
        }
    }

    #[test]
    fn ships_placed_inside_each_other_are_pushed_apart() {
        let mut park = Ballpark::new(0, 8);
        park.add(ship([0.0; 3])).unwrap();
        let mut heavy = ship([10.0, 0.0, 0.0]);
        heavy.id = 2;
        heavy.mass *= 100.0;
        park.add(heavy).unwrap();
        for _ in 0..10 {
            park.evolve();
        }
        assert!(distance(&park, 1, 2) >= 80.0, "still overlapping: {} m", distance(&park, 1, 2));
        // The light ship is the one that moved out.
        assert!(park.ball(1).unwrap().position[0] < -50.0);
        assert!(park.ball(2).unwrap().position[0].abs() < 20.0);
    }

    #[test]
    fn a_light_ship_in_a_pile_is_pushed_the_same_whichever_ids_the_others_have() {
        // A frigate deep inside another and grazing a capital 100 times its mass. Its
        // push from the other frigate is the stronger; weighing the capital after it
        // would rescale that push. The capital's box holds theirs, so it comes first
        // whatever its id.
        let pushed = |capital: i64, frigate: i64| {
            let mut park = Ballpark::new(0, 8);
            let light = ship([480.0, 480.0, 480.0]);
            let mut heavy = Ball { radius: 400.0, mass: light.mass * 100.0, ..ship([910.0, 480.0, 480.0]) };
            heavy.id = capital;
            let mut other = ship([480.0, 490.0, 480.0]);
            other.id = frigate;
            for ball in [light, heavy, other] {
                park.add(ball).unwrap();
            }
            park.evolve();
            park.ball(1).unwrap().velocity
        };
        let (first, second) = (pushed(2, 3), pushed(3, 2));
        assert!(length(first) > 1.0, "nothing pushed it: {first:?}");
        assert_eq!(first, second);
    }

    #[test]
    fn removing_a_target_only_changes_balls_still_following_it() {
        let mut park = Ballpark::new(10, 7);
        for id in [1, 2, 3, 4, 6, 7] {
            let mut hull = ship([id as f64 * 1000.0, 0.0, 0.0]);
            hull.id = id;
            park.add(hull).unwrap();
        }
        park.follow(3, 1, 100.0).unwrap();
        park.orbit(3, 2, 100.0).unwrap();
        park.follow(4, 1, 100.0).unwrap();
        park.goto_point(4, [10_000.0, 0.0, 0.0]).unwrap();
        park.follow(7, 1, 100.0).unwrap();
        park.warp_to(7, [2.0 * AU, 0.0, 0.0], 0.0, 30).unwrap();
        park.launch_missile(missile(5), 1, 2, true).unwrap();
        park.follow(6, 5, 100.0).unwrap();

        park.remove(1).unwrap();
        assert_eq!(park.ball(3).unwrap().mode, Mode::Orbit { target: 2, range: 100.0 });
        assert_eq!(park.ball(4).unwrap().mode, Mode::Goto);
        assert_eq!(park.ball(5).unwrap().mode, Mode::Goto);
        assert_eq!(park.ball(5).unwrap().flags & FLAG_MASSIVE, 0);
        assert!(matches!(park.ball(7).unwrap().mode, Mode::Warp { .. }));
        park.remove(5).unwrap();
        assert_eq!(park.ball(6).unwrap().mode, Mode::Stop);
        park.remove(2).unwrap();
        assert_eq!(park.ball(3).unwrap().mode, Mode::Goto);
        assert!(park.followers.is_empty());
    }

    #[test]
    fn burning_raven_keeps_the_native_launch_position_after_its_orbit_target_explodes() {
        // The live Navy Raven issued Orbit on tick 315, lit its afterburner on
        // 316, then lost the target on 332. Compare with the explicit client
        // GotoDirection transition until the next manual order at tick 343.
        fn replay(explicit: bool) -> Ballpark {
            let mut park = Ballpark::new(315, 8);
            let raven = Ball::free(1, 250., 99_300_000., 117.5, 0.128,
                [1.004771e10, 3.409534e9, -2.752185e11], [0.; 3], FLAG_MASSIVE | FLAG_INTERACTIVE);
            let mut here = raven.position;
            here[0] += 5_000.;
            park.add(raven).unwrap();
            park.add(Ball::rigid(2, 160., here, 0)).unwrap();
            here[2] += 30_000.;
            park.add(Ball::rigid(3, 160., here, 0)).unwrap();
            park.set_speed_fraction(1, 1.).unwrap();
            park.orbit(1, 2, 1_000.).unwrap();
            park.evolve();
            park.set_max_velocity(1, 356.55307).unwrap();
            park.set_mass(1, 149_300_000.).unwrap();
            while park.tick() < 332 { park.evolve(); }
            let velocity = park.ball(1).unwrap().velocity;
            assert!(length(velocity) > 100.);
            if explicit { park.goto_direction(1, velocity).unwrap(); }
            park.remove(2).unwrap();
            assert!(park.followers.is_empty());
            assert_ne!(park.ball(1).unwrap().flags & FLAG_MASSIVE, 0);
            park
        }
        let (mut authoritative, mut client) = (replay(false), replay(true));
        for tick in 332..=343 {
            assert_eq!(authoritative.tick(), tick);
            let launch = client.ball(1).unwrap();
            assert_eq!(authoritative.ball(1).unwrap().velocity, launch.velocity);
            assert_eq!(authoritative.ball(1).unwrap().position, launch.position);
            if tick == 343 {
                authoritative.launch_missile(missile(4), 3, 1, false).unwrap();
                assert_eq!(authoritative.ball(4).unwrap().position, launch.position);
            }
            authoritative.evolve();
            client.evolve();
        }
    }

    #[test]
    fn losing_a_cloaked_orbit_target_only_carries_interactive_orbiters_forward() {
        let mut park = Ballpark::new(0, 8);
        for id in 1..=4 {
            let mut b = ship([0., 0., id as f64 * 500.]);
            b.id = id;
            b.velocity = [87., 0., 0.];
            if id == 3 { b.flags &= !FLAG_INTERACTIVE; }
            park.add(b).unwrap();
        }
        park.orbit(2, 1, 100.).unwrap();
        park.orbit(3, 1, 100.).unwrap();
        park.follow(4, 1, 100.).unwrap();
        park.cloak(1).unwrap();
        assert_eq!(park.ball(2).unwrap().mode, Mode::Goto);
        assert_eq!(park.ball(3).unwrap().mode, Mode::Stop);
        assert_eq!(park.ball(4).unwrap().mode, Mode::Stop);
        assert!(park.followers.is_empty());
    }

    #[test]
    #[ignore = "release timing for bulk missile launch and removal"]
    fn missile_volley_timing() {
        use std::time::Instant;

        const LAUNCHERS: i64 = 6;
        const SAMPLES: usize = 9;
        for pilots in [64, 512] {
            let mut launches = Vec::with_capacity(SAMPLES);
            let mut removals = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                let mut park = Ballpark::new(10, (pilots * (1 + LAUNCHERS)) as usize);
                for id in 1..=pilots {
                    let mut hull = ship([id as f64 * 100.0, 0.0, 0.0]);
                    hull.id = id;
                    park.add(hull).unwrap();
                }
                let mut id = pilots + 1;
                let started = Instant::now();
                for owner in 1..=pilots {
                    let target = owner % pilots + 1;
                    for _ in 0..LAUNCHERS {
                        park.launch_missile(missile(id), target, owner, true).unwrap();
                        id += 1;
                    }
                }
                launches.push(started.elapsed());
                let started = Instant::now();
                for missile in pilots + 1..id {
                    std::hint::black_box(park.remove(missile).unwrap());
                }
                removals.push(started.elapsed());
                assert_eq!(park.len(), pilots as usize);
            }
            launches.sort_unstable();
            removals.sort_unstable();
            eprintln!(
                "{} missiles across {pilots} hulls, {SAMPLES} volleys. Median launch {:.3} ms and removal {:.3} ms. Max removal {:.3} ms.",
                pilots * LAUNCHERS,
                launches[SAMPLES / 2].as_secs_f64() * 1000.0,
                removals[SAMPLES / 2].as_secs_f64() * 1000.0,
                removals[SAMPLES - 1].as_secs_f64() * 1000.0,
            );
        }
    }

    #[test]
    fn a_missile_flies_straight_then_homes_and_hits_its_target() {
        let mut park = Ballpark::new(10, 8);
        park.add(ship([0.0; 3])).unwrap();
        let mut target = ship([30_000.0, 0.0, 0.0]);
        target.id = 2;
        park.add(target).unwrap();
        park.launch_missile(missile(3), 2, 1, true).unwrap();
        let launched = park.ball(3).unwrap();
        assert_eq!((launched.position, launched.velocity, launched.effect_stamp), ([0.0; 3], [1.0, 0.0, 0.0], 10));
        assert_eq!(launched.mode, Mode::Missile { target: 2, range: -340.0, owner: 1 });
        let mut hit = None;
        for tick in 1..=20 {
            park.evolve();
            if let Some(end) = park.take_missile_ends().pop() {
                hit = Some((tick, end));
                break;
            }
        }
        // About 29.7 km of flight at up to 3.75 km/s.
        let (tick, end) = hit.expect("the missile reaches its target");
        assert!((8..=11).contains(&tick), "hit after {tick} ticks");
        assert!(matches!(end, MissileEnd::Hit { missile: 3, target: 2, fraction } if (0.0..=1.0).contains(&fraction)));
        // An unaimed missile from a stopped launcher leaves toward the target at
        // 330 m/s (the launcher's maxVelocity, over 150).
        park.launch_missile(missile(4), 2, 1, false).unwrap();
        let v = park.ball(4).unwrap().velocity;
        assert!((v[0] - 330.0).abs() < 1e-9 && v[1] == 0.0 && v[2] == 0.0, "{v:?}");
        // Its target gone, it flies on and never hits; its owner gone, it is orphaned.
        park.remove(2);
        assert!(matches!(park.ball(4).unwrap().mode, Mode::Goto));
        assert_eq!(park.launch_missile(missile(5), 2, 1, true), Err(DestinyError::Missing));
        let mut target = ship([0.0, 30_000.0, 0.0]);
        target.id = 6;
        park.add(target).unwrap();
        park.launch_missile(missile(7), 6, 1, true).unwrap();
        park.remove(1);
        park.evolve();
        assert_eq!(park.take_missile_ends(), [MissileEnd::Orphaned { missile: 7 }]);
    }

    #[test]
    fn entity_warp_uses_the_backdated_stamp_and_matches_its_predicted_frames() {
        let mut park = Ballpark::new(100, 1);
        let destination = [1_000_000.0, 200_000.0, 0.0];
        let source = [2_000_000.0, 200_000.0, 0.0];
        park.add(ship(source)).unwrap();
        let speed = park.ball(1).unwrap().max_velocity;
        park.entity_warp_in(1, destination, 30).unwrap();
        let body = park.ball(1).unwrap();
        assert_eq!(body.effect_stamp, 95);
        assert_eq!(body.flags & FLAG_MASSIVE, 0);
        assert_eq!(body.velocity, scale(normalize(destination), AU));
        let predicted = Ballpark::entity_warp_steps(1_000_000.0, speed, 30);
        for _ in 1..predicted {
            park.evolve();
            assert!(park.in_warp(1));
        }
        park.evolve();
        assert!(!park.in_warp(1));
        assert_eq!(park.ball(1).unwrap().mode, Mode::Stop);
    }

    #[test]
    fn missile_contact_is_the_first_touch_of_the_two_spheres() {
        // Closing head-on from 1,000 m to -1,000 m with 100 m of reach: 0.45.
        assert_eq!(missile_contact([1_000.0, 0.0, 0.0], [-1_000.0, 0.0, 0.0], 100.0), Some(0.45));
        // Already touching; passing wide; moving apart; not yet close enough.
        assert_eq!(missile_contact([50.0, 0.0, 0.0], [500.0, 0.0, 0.0], 100.0), Some(0.0));
        assert_eq!(missile_contact([1_000.0, 200.0, 0.0], [-1_000.0, 200.0, 0.0], 100.0), None);
        assert_eq!(missile_contact([1_000.0, 0.0, 0.0], [2_000.0, 0.0, 0.0], 100.0), None);
        assert_eq!(missile_contact([1_000.0, 0.0, 0.0], [500.0, 0.0, 0.0], 100.0), None);
    }
}
