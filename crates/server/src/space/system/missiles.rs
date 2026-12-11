//! Missiles in flight: a cycle puts one
//! missile ball into the park (`Ballpark::launch_missile`, the 2014
//! `PyLaunchMissile` and `MissileFollow`), Destiny flies it, and the evolution
//! reports its end. A bank fires one missile carrying every member's damage, as
//! stock grouped launchers do: the client's Destiny pushes apart massive balls that
//! overlap (Ballpark.cpp `Potential`, missile pairs not excluded by `Gradient`), so
//! one ball per launcher from the same point jolts sideways on its first tick.
//! A missile that reaches its target within its flight time (`explosionDelay`)
//! explodes on it and deals its damage through the target's layers; one whose
//! owner left explodes harmlessly; one that flies out its time is removed without
//! an explosion. The bubble sees the ball arrive (AddBalls) and go (RemoveBalls,
//! with `TerminalExplosion` in the same update when it explodes).
use super::SystemTask;
use crate::dogma_service::activation::Event;
use crate::space::combat::{Owner,
    activation::{Cycle, LoadedCharge},
    godma_wire::{DamageMessage, DamageSide, damage_message_event},
};
use crate::space::wire::MissileSlim;
use crucysian_simulation::combat::{Damage, MissileNumbers, missile_factor};
use crucysian_simulation::destiny::{Ball, FLAG_INTERACTIVE, FLAG_MASSIVE, MissileEnd, TICK_SECONDS};

/// A missile's or a smartbomb's hit is graded 3 in the combat log (a
/// reconstruction: the client has no rule).
const EXPLOSION_GRADE: u8 = 3;
/// Milliseconds per Destiny tick.
const TICK_MS: f64 = TICK_SECONDS * 1000.0;
/// Evolutions a missile that hit keeps its ball before the bubble is told it went.
/// The client shows the explosion only from its own Destiny collision: a removal
/// that comes first is a fake collision, which plays nothing
/// (`MissileOLD.CollisionExplode`, 00183:140-160, bytecode checked). This server
/// has no collision response, so the client's flight can trail it by a tick
/// (reconstruction: stock removed the missile at its collision).
pub(super) const LANDING_GRACE_TICKS: i32 = 2;

/// One missile in flight.
pub(super) struct Flight {
    pub slim: MissileSlim,
    /// The launching pilot (the combat log names it).
    pub character: Option<u64>,
    pub attacker: i64,
    /// The park's tick at launch (its effect stamp) and its flight time.
    pub launched: i32,
    pub flight_ms: f64,
    /// Its damage with the pilot's multiplier, and its explosion's numbers.
    pub damage: Damage,
    pub explosion: MissileNumbers,
    /// What it takes to destroy it.
    pub hp: f64,
    /// Set once it hit: the tick its ball leaves the park (`LANDING_GRACE_TICKS`).
    pub landed: Option<i32>,
}
impl Flight {
    /// Milliseconds flown when the park reaches `tick`.
    fn flown_ms(&self, tick: i32) -> f64 {
        f64::from(tick.wrapping_sub(self.launched)) * TICK_MS
    }
}

/// A bank member that puts its charge into the cycle's missile.
struct Round {
    member: u64,
    flag: u32,
    charge: LoadedCharge,
}

impl SystemTask {
    /// A cycle's launch: when `events` hold `LaunchMissile`, the cycle
    /// launches one missile at its target; when they hold `LaunchFof`, at whoever the
    /// missile finds attacking the ship; an interdiction probe stays where it is. Every member loaded with the same
    /// missile adds its damage and uses one charge; the master is its source. The
    /// bubble is shown the new ball at once.
    pub(super) fn launch(&mut self, ship: i64, cycle: &Cycle, events: &[Event]) {
        let seeks = events.contains(&Event::LaunchFof);
        if !seeks && !events.contains(&Event::LaunchMissile) {
            return;
        }
        let character = self.pilot_character(ship);
        let launched = self.park.tick();
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let entity = match seat.owner { Owner::Entity { corporation } => Some(corporation), _ => None };
        let multiplier = seat.profile.missile_damage_multiplier;
        let mut missile = None;
        let mut damage: Damage = [0.0; 4];
        let mut rounds = Vec::with_capacity(cycle.members.len());
        for member in &cycle.members {
            let Some(module) = seat.profile.modules.get(member) else { continue };
            let Some(charge) = seat.slots.get(member).and_then(|s| s.charge).filter(|c| c.quantity > 0) else { continue };
            let Some(stats) = module.charge.as_ref().filter(|c| c.type_id == charge.type_id) else { continue };
            let Some(flies) = stats.missile.as_ref() else { continue };
            if rounds.first().is_some_and(|r: &Round| r.charge.type_id != charge.type_id) {
                continue;
            }
            missile.get_or_insert_with(|| std::sync::Arc::clone(flies));
            for (sum, part) in damage.iter_mut().zip(stats.damage) {
                *sum += part * multiplier;
            }
            rounds.push(Round { member: *member, flag: module.flag, charge });
        }
        let (Some(missile), Some(master)) = (missile, rounds.first()) else { return };
        let (source, type_id) = (master.member, master.charge.type_id);
        let Some(here) = self.park.ball(ship).map(|ball| ball.position) else { return };
        let target = if seeks {
            self.attacker_near(ship, missile.max_velocity * missile.flight_ms / 1000.0)
        } else {
            cycle.target
        };
        if target.is_none() && !missile.is_probe() { return; }
        let Some(ball_id) = crucysian_domain::ids::next_transient_id() else {
            eprintln!("space: no transient ID left for a missile");
            return;
        };
        let launch = match target {
            Some(target) => {
                let ball = Ball::free(
                    ball_id,
                    missile.radius as f32,
                    missile.mass,
                    missile.max_velocity as f32,
                    missile.agility as f32,
                    [0.0; 3],
                    [0.0; 3],
                    // Crucible's Destiny gates collision callbacks on this flag
                    // (0x1001c77f). A missile's removal alone skips the impact FX.
                    FLAG_MASSIVE,
                );
                self.park.launch_missile(ball, target, ship, missile.aimed)
            }
            None => self.park.add(Ball::rigid(ball_id, missile.radius as f32, here, FLAG_INTERACTIVE)),
        };
        if let Err(error) = launch {
            eprintln!("space: missile from {ship} at {target:?} not launched: {error}");
            return;
        }
        if seeks && let (Ok(ship), Some(target)) = (u64::try_from(ship), target) { self.offensive_activation(ship, target); }
        if entity.is_none() {
            let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
            for round in &rounds {
                let left = round.charge.quantity - 1;
                seat.slots.entry(round.member).or_default().charge =
                    (left > 0).then_some(LoadedCharge { quantity: left, ..round.charge });
            }
        }
        let explosion = MissileNumbers {
            explosion_radius: missile.explosion_radius,
            explosion_velocity: missile.explosion_velocity,
            reduction_factor: missile.reduction_factor,
            reduction_sensitivity: missile.reduction_sensitivity,
            target_signature_radius: 0.0,
            target_speed: 0.0,
        };
        let slim = MissileSlim {
            item_id: ball_id as u64,
            type_id,
            owner_id: character.or(entity).unwrap_or(super::OWNER_SYSTEM),
            source_ship: u64::try_from(ship).unwrap_or(0),
            source_module: if entity.is_some() { ship as u64 } else { source },
        };
        let flight = Flight { slim, character, attacker: ship, launched, flight_ms: missile.flight_ms, damage, explosion, hp: missile.hp, landed: None };
        self.missiles.insert(ball_id, flight);
        if target.is_none() { self.raise_field(ball_id, missile.field_range); }
        if entity.is_none() {
            for round in rounds {
                self.charge_used(ship, round.flag, round.charge, round.charge.quantity - 1);
            }
        }
        self.route_bubbles(Vec::new());
    }
    /// After an evolution: each missile that hit within its flight time explodes on
    /// its target and leaves after its landing grace, an orphaned one explodes
    /// harmlessly, and any whose time is up is removed. Their bubbles hear of it
    /// with the evolution's other changes.
    pub(super) fn missiles_evolved(&mut self) {
        let tick = self.park.tick();
        for end in self.park.take_missile_ends() {
            match end {
                MissileEnd::Hit { missile, target, fraction } => {
                    let Some(flight) = self.missiles.get(&missile).filter(|f| f.landed.is_none()) else { continue };
                    // The hit falls in the tick just run, `fraction` of the way in.
                    let at = flight.flown_ms(tick) - (1.0 - fraction) * TICK_MS;
                    if at <= flight.flight_ms {
                        self.impact(missile, target);
                        if let Some(flight) = self.missiles.get_mut(&missile) {
                            flight.landed = Some(tick.wrapping_add(LANDING_GRACE_TICKS));
                        }
                    }
                }
                MissileEnd::Orphaned { missile } => {
                    if self.missiles.get(&missile).is_some_and(|f| f.landed.is_none()) {
                        self.end_flight(missile, true);
                    }
                }
            }
        }
        let ended: Vec<(i64, bool)> = self
            .missiles
            .iter()
            .filter_map(|(missile, f)| match f.landed {
                Some(leaves) => (tick.wrapping_sub(leaves) >= 0).then_some((*missile, true)),
                None => (f.flown_ms(tick) >= f.flight_ms).then_some((*missile, false)),
            })
            .collect();
        for (missile, explode) in ended {
            self.end_flight(missile, explode);
        }
    }
    /// A missile's ball leaves the park, exploding in its bubble's view if `explode`.
    fn end_flight(&mut self, missile: i64, explode: bool) {
        if self.missiles.remove(&missile).is_none() {
            return;
        }
        self.fields.remove(&missile);
        if explode {
            self.exploding.insert(missile);
        }
        self.park.remove(missile);
    }
    /// Damage to a missile in flight: past its hit points it is gone.
    pub(super) fn strike_missile(&mut self, missile: i64, damage: f64) {
        let Some(flight) = self.missiles.get_mut(&missile).filter(|flight| flight.landed.is_none()) else { return };
        flight.hp -= damage;
        if flight.hp <= 0.0 { self.end_flight(missile, true); }
    }
    /// A missile's explosion on its target: its damage times
    /// `missile_factor` of the target's signature and speed, through the target's
    /// layers; the launching pilot and the target's pilot each get their line.
    fn impact(&mut self, missile: i64, target: i64) {
        let Some(flight) = self.missiles.get(&missile) else { return };
        let speed = self.park.ball(target).map_or(0.0, |b| b.velocity.iter().map(|v| v * v).sum::<f64>().sqrt());
        let Some(seat) = self.combat.seats.get(&target) else { return };
        let numbers = MissileNumbers { target_signature_radius: seat.profile.hull.signature_radius, target_speed: speed, ..flight.explosion };
        let factor = missile_factor(numbers);
        let (weapon, character, attacker, owner) = (flight.slim.type_id, flight.character, flight.attacker, flight.slim.owner_id);
        let victim = self.pilot_character(target);
        let raw = flight.damage.map(|d| d * factor);
        let dealt = match self.apply_combat_damage(target, raw, super::kills::Shot { by: attacker, weapon }) {
            Ok(applied) => applied,
            Err(error) => {
                eprintln!("space: missile {missile} hit on {target} not applied: {error:#}");
                return;
            }
        };
        if dealt > 0.0 { self.note_entity_attacker(target, attacker); }
        self.log_hit(character, DamageSide::Shooter { weapon, target }, dealt);
        self.log_hit(victim, DamageSide::Owned { weapon, owner }, dealt);
    }
    /// An explosion's line in a pilot's combat log.
    pub(super) fn log_hit(&self, pilot: Option<u64>, side: DamageSide, damage: f64) {
        let Some(pilot) = pilot else { return };
        let message = DamageMessage { grade: Some(EXPLOSION_GRADE), banked: false, side, damage };
        match damage_message_event(&message, self.limits) {
            Ok(event) => self.hub.notify(&[pilot], &event),
            Err(error) => eprintln!("space: damage message for {pilot} not built: {error:#}"),
        }
    }
    /// A missile's slim, for the views of its bubble.
    pub(super) fn missile_slim(&self, ball: i64) -> Option<&MissileSlim> {
        self.missiles.get(&ball).map(|f| &f.slim)
    }
}
