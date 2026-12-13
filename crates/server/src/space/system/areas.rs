//! What a module does to everything around it: smartbombs, ECM bursts and warp
//! disruption fields. The client draws them and has their messages; who they reach and
//! how is a reconstruction from the modules' attributes.
use super::super::combat::{
    Owner,
    activation::{ActivationRefusal, Cycle},
    godma_wire::DamageSide,
    profile::{ELECTRONIC_ATTRIBUTES, ModuleEffect},
    targeting::TargetEvent,
};
use super::{SystemTask, id, kills::Shot, surface_distance};
use crate::dogma_service::activation::{ECM_BURST_RANGE, Event, FALLOFF, PULSE_DAMAGE_ATTRIBUTES, WARP_FIELD_RANGE};
use crucysian_simulation::combat::{EwCycle, EwRange, WichmannHill, ew_cycle_lands};
use crucysian_simulation::destiny::{Mode, Vector, normalize};

/// A warp that would end this near a warp disruption field on its line ends at the
/// field's edge, in metres.
const FIELD_PULL: f64 = 500_000.0;
/// Past this many falloffs an ECM burst has no chance worth a roll.
const BURST_FALLOFFS: f64 = 3.0;

fn sub(a: Vector, b: Vector) -> Vector { std::array::from_fn(|axis| a[axis] - b[axis]) }
fn dot(a: Vector, b: Vector) -> f64 { a.iter().zip(b).map(|(a, b)| a * b).sum() }

impl SystemTask {
    /// The seats within `range` of a ball's surface, the acting ship's aside.
    fn around(&self, ship: i64, centre: i64, range: f64) -> Vec<(i64, f64)> {
        let Some((body, bubble)) = self.park.ball(centre).zip(self.park.bubble_of(centre)) else { return Vec::new() };
        self.park.bubble_members(bubble).filter(|ball| *ball != ship).filter_map(|ball| {
            let seat = self.combat.seats.get(&ball)?;
            if seat.dying || self.departure_in_progress(ball) || self.park.in_warp(ball) { return None; }
            let other = self.park.ball(ball)?;
            let distance = surface_distance(body, other.position, f64::from(other.radius)).max(0.0);
            (distance <= range).then_some((ball, distance))
        }).collect()
    }
    /// Whether a station or stargate is within a smartbomb's range.
    pub(super) fn interferes(&self, ship: i64, range: f64) -> bool {
        let Some(body) = self.park.ball(ship) else { return false };
        let stations = self.statics.stations.values().map(|station| (station.row.position, station.row.radius));
        let gates = self.statics.gates.values().map(|gate| (gate.position, gate.radius));
        stations.chain(gates).any(|(centre, radius)| surface_distance(body, centre, radius) <= range)
    }
    /// A smartbomb goes off: its damage to every ship and missile in its range. Hitting
    /// a cloaked ship shows it, and stops the smartbomb.
    pub(super) fn pulse(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect) -> Option<ActivationRefusal> {
        let count = cycle.members.len() as f64;
        let damage = PULSE_DAMAGE_ATTRIBUTES.map(|attribute| effect.value(attribute) * count);
        let seat = self.combat.seats.get(&ship)?;
        let weapon = cycle.members.first().and_then(|module| seat.profile.modules.get(module))?.type_id;
        let character = self.pilot_character(ship);
        let owner = character.or(match seat.owner { Owner::Entity { corporation } => Some(corporation), _ => None });
        let missiles: Vec<i64> = self.missiles.keys().copied().filter(|missile| self.sees(ship, *missile)).filter(|missile| {
            self.park.ball(ship).zip(self.park.ball(*missile))
                .is_some_and(|(body, other)| surface_distance(body, other.position, f64::from(other.radius)) <= effect.range)
        }).collect();
        for missile in missiles {
            self.strike_missile(missile, damage.iter().sum());
        }
        let mut found = false;
        for (target, _) in self.around(ship, ship, effect.range) {
            if let Ok(ship) = u64::try_from(ship) { self.offensive_activation(ship, target); }
            if self.hidden(target) {
                self.drop_cloak(target, None);
                found = true;
            }
            let victim = self.pilot_character(target);
            let dealt = match self.apply_combat_damage(target, damage, Shot { by: ship, weapon }) {
                Ok(dealt) => dealt,
                Err(error) => {
                    eprintln!("space: smartbomb hit on {target} not applied: {error:#}");
                    continue;
                }
            };
            if dealt > 0.0 { self.note_entity_attacker(target, ship); }
            self.log_hit(character, DamageSide::Shooter { weapon, target }, dealt);
            if let Some(owner) = owner { self.log_hit(victim, DamageSide::Owned { weapon, owner }, dealt); }
        }
        found.then_some(ActivationRefusal::CloakHit { module_type: weapon })
    }
    /// An ECM burst, around the ship or its target: every ship it lands on loses its
    /// locks.
    pub(super) fn burst(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect) {
        let range_chance = cycle.program.policy.range_chance;
        let (max_range, falloff) = (effect.value(ECM_BURST_RANGE), effect.value(FALLOFF));
        let reach = if range_chance { max_range + BURST_FALLOFFS * falloff } else { max_range };
        for (target, distance) in self.around(ship, cycle.target.unwrap_or(ship), reach) {
            if let Ok(ship) = u64::try_from(ship) { self.offensive_activation(ship, target); }
            let Some(goal) = self.combat.seats.get(&target) else { continue };
            let electronic: Vec<(f64, f64)> = ELECTRONIC_ATTRIBUTES.iter().zip(goal.profile.hull.sensor_strength)
                .map(|((attack, _), defence)| (effect.value(*attack), defence)).collect();
            let judged = EwCycle {
                range_chance,
                electronic_chance: true,
                propulsion_chance: false,
                range: Some(EwRange { distance, max_range, falloff }),
                electronic: &electronic,
                propulsion: &[],
            };
            if !ew_cycle_lands(&mut WichmannHill::new(self.combat.rng.wichmann_seed()), &judged) { continue; }
            self.note_entity_attacker(target, ship);
            self.clear_locks(target);
            self.tell(target, TargetEvent::Clear, None);
        }
    }

    /// The warp disruption field a ship's running modules make.
    pub(super) fn refresh_field(&mut self, ship: i64) {
        let range = self.combat.seats.get(&ship).into_iter().flat_map(|seat| {
            let running = seat.cycles.iter().filter(|(_, cycle)| cycle.program.does(Event::WarpField));
            running.filter_map(|(module, _)| seat.profile.modules.get(module)?.effect.as_ref())
        }).map(|effect| effect.value(WARP_FIELD_RANGE)).fold(0.0, f64::max);
        if self.fields.get(&ship).is_some_and(|field| *field == range) { return; }
        self.fields.remove(&ship);
        self.raise_field(ship, range);
    }
    /// A warp disruption field stands around a ball.
    pub(super) fn raise_field(&mut self, source: i64, range: f64) {
        if range <= 0.0 { return; }
        self.fields.insert(source, range);
        self.fields_evolved();
    }
    /// The warp disruption field a ship is in, and its radius.
    pub(super) fn field_over(&self, ship: i64) -> Option<(i64, f64)> {
        let (body, bubble) = (self.park.ball(ship)?, self.park.bubble_of(ship)?);
        self.fields.iter().map(|(source, range)| (*source, *range)).find(|(source, range)| {
            self.park.bubble_of(*source) == Some(bubble)
                && self.park.ball(*source).is_some_and(|field| {
                    let offset = sub(field.position, body.position);
                    dot(offset, offset) <= range * range
                })
        })
    }
    /// Ships in a field, or that one has reached, cannot go on aligning for a warp.
    pub(super) fn fields_evolved(&mut self) {
        let park = &self.park;
        self.fields.retain(|source, _| park.ball(*source).is_some());
        if self.fields.is_empty() { return; }
        let caught: Vec<i64> = self.ships.keys().map(|ship| id(*ship)).filter(|ship| {
            self.park.ball(*ship).is_some_and(|ball| matches!(ball.mode, Mode::Warp { .. }))
                && !self.park.in_warp(*ship) && self.field_over(*ship).is_some()
        }).collect();
        for ship in caught {
            self.interrupt_warp_alignment(ship);
        }
    }
    /// Where a warp that would stop `min_range` short of `point` is stopped instead: the
    /// near edge of the first field on its line that is near where it would end.
    pub(super) fn warp_landing(&self, ship: i64, point: Vector, min_range: f64) -> Option<Vector> {
        if self.fields.is_empty() { return None; }
        let from = self.park.ball(ship)?.position;
        let offset = sub(point, from);
        let course = normalize(offset);
        let length = dot(offset, offset).sqrt();
        // Measure from the destination. Subtracting squared AU-scale distances
        // loses the entire width of a field, even on a direct hit.
        let edge = self
            .fields
            .iter()
            .filter_map(|(source, range)| {
                let to = sub(self.park.ball(*source)?.position, point);
                let along = dot(to, course);
                let perpendicular = std::array::from_fn(|axis| to[axis] - course[axis] * along);
                let half = (range * range - dot(perpendicular, perpendicular))
                    .max(0.0)
                    .sqrt();
                let edge = along - half;
                (half > 0.0 && edge > -length && (edge + min_range).abs() <= FIELD_PULL)
                    .then_some(edge)
            })
            .min_by(f64::total_cmp)?;
        Some(std::array::from_fn(|axis| {
            point[axis] + course[axis] * edge
        }))
    }
}
