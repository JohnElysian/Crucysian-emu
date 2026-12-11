//! Cloaked ships. A cloaked ship's ball stays in the park, where Destiny lets nothing
//! touch or follow it (`Ballpark::cloak`), and its own pilot alone is told of it. The
//! client says when a cloak is refused and what it refuses (the `CantCloak*` and
//! `*Cloaked` messages); the rest is a reconstruction.
use super::super::combat::{activation::{ActivationRefusal, ticks}, targeting::Lock};
use super::{Action, SystemTask, surface_distance, wire};
use crate::dogma_service::activation::Event;
use crucysian_simulation::destiny::{FLAG_INTERACTIVE, FLAG_MASSIVE};
use std::collections::{BTreeMap, BTreeSet};

/// Nothing may come this close to a cloaked ship, in metres.
const CLOAK_RANGE: f64 = 2_000.0;

#[derive(Default)]
pub(super) struct Cloaks {
    hidden: BTreeSet<i64>,
    /// Ships that cloaked since the last Evolve, with the pilots who watched them fade:
    /// their clients play it on a ball they still have.
    fading: Vec<(i64, Vec<u64>)>,
    /// When ships whose cloak dropped may lock again.
    recalibrating: BTreeMap<i64, i64>,
}

impl SystemTask {
    pub(super) fn hidden(&self, ball: i64) -> bool { self.cloaks.hidden.contains(&ball) }
    /// Whether its cloaking device works in warp.
    pub(super) fn warps_cloaked(&self, ship: i64) -> bool {
        self.combat.seats.get(&ship).is_some_and(|seat| {
            seat.cycles.values().any(|cycle| cycle.program.does(Event::Cloak) && cycle.program.policy.warp_safe)
        })
    }
    pub(super) fn recalibrating(&self, ship: i64) -> bool {
        self.cloaks.recalibrating.get(&ship).is_some_and(|until| *until > self.now.0)
    }
    /// A hidden ball that has left the park is gone, and no one else saw it go.
    pub(super) fn forget_hidden(&mut self) {
        let park = &self.park;
        self.cloaks.hidden.retain(|ball| park.ball(*ball).is_some());
    }

    /// What keeps a ship from cloaking.
    pub(super) fn cloak_check(&self, ship: i64) -> Result<(), ActivationRefusal> {
        let seat = self.combat.seats.get(&ship).ok_or(ActivationRefusal::Invalid)?;
        if !seat.locks.is_empty() {
            return Err(ActivationRefusal::Refused("CantCloakTargeting"));
        }
        let locked = |locker: &i64| self.combat.seats.get(locker).is_some_and(|seat| matches!(seat.locks.get(&ship), Some(Lock::Locked)));
        if seat.lockers.iter().any(locked) {
            return Err(ActivationRefusal::Refused("CantCloakTargeted"));
        }
        if let Some(module) = seat.cycles.keys().next().and_then(|module| seat.profile.modules.get(module)) {
            return Err(ActivationRefusal::CloakModuleActive { module_type: module.type_id });
        }
        if self.hunted(ship) || u64::try_from(ship).is_ok_and(|ship| self.criminal_seconds(ship).is_some()) {
            return Err(ActivationRefusal::Refused("CantCloakPolicePursuit"));
        }
        match self.near_cloak(ship) {
            Some(other) => Err(ActivationRefusal::CloakProximity { distance: CLOAK_RANGE, other: self.ball_type(other) }),
            None => Ok(()),
        }
    }
    /// The nearest solid thing within a cloak's range of the ship.
    fn near_cloak(&self, ship: i64) -> Option<i64> {
        let body = self.park.ball(ship)?;
        let near = self.park.bubble_of(ship).into_iter().flat_map(|bubble| self.park.bubble_members(bubble));
        near.chain(self.statics.balls.iter().map(|ball| ball.id))
            .filter(|ball| *ball != ship && !self.missiles.contains_key(ball))
            .filter_map(|ball| {
                let other = self.park.ball(ball).filter(|other| other.cloaked == 0 && other.flags & (FLAG_MASSIVE | FLAG_INTERACTIVE) != 0)?;
                let distance = surface_distance(body, other.position, f64::from(other.radius));
                (distance < CLOAK_RANGE).then_some((distance, ball))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, ball)| ball)
    }

    pub(super) fn cloak(&mut self, ship: i64) {
        // What it did before is seen before it goes.
        self.route_bubbles(Vec::new());
        let witnesses = self.pilots_seeing(ship);
        if self.hidden(ship) || self.park.cloak(ship).is_err() { return; }
        self.broadcast(&witnesses, &[fade(ship, wire::FX_CLOAK)]);
        self.cloaks.hidden.insert(ship);
        let own = self.pilots_seeing(ship);
        self.broadcast(&own, &[Action::CloakBall { id: ship, range: CLOAK_RANGE }]);
        self.cloaks.fading.push((ship, witnesses.into_iter().filter(|pilot| !own.contains(pilot)).collect()));
        let lockers: Vec<i64> = self.combat.seats.get(&ship).map_or_else(Vec::new, |seat| seat.lockers.iter().copied().collect());
        for locker in lockers {
            self.lose(locker, ship, true);
        }
    }
    pub(super) fn uncloak(&mut self, ship: i64) {
        if !self.hidden(ship) { return; }
        self.route_bubbles(Vec::new());
        let own = self.pilots_seeing(ship);
        let delay = self.combat.seats.get(&ship).map_or(0.0, |seat| {
            seat.profile.modules.values().filter_map(|module| module.effect.as_ref()).map(|effect| effect.targeting_delay_ms).fold(0.0, f64::max)
        });
        self.cloaks.hidden.remove(&ship);
        self.cloaks.recalibrating.insert(ship, self.now.0.saturating_add(ticks(delay)));
        if let Err(error) = self.park.uncloak(ship) { eprintln!("space: ship {ship} not uncloaked: {error}"); }
        // A pilot still watching it fade has its ball.
        let fading = self.cloaks.fading.iter().position(|(ball, _)| *ball == ship)
            .map(|at| self.cloaks.fading.swap_remove(at).1).unwrap_or_default();
        let others: Vec<u64> = self.pilots_seeing(ship).into_iter().filter(|pilot| !own.contains(pilot)).collect();
        let blind: Vec<u64> = others.iter().copied().filter(|pilot| !fading.contains(pilot)).collect();
        let appears = self.view_changes(Vec::new(), &[ship]);
        self.broadcast(&blind, &appears);
        self.broadcast(&others, &[fade(ship, wire::FX_UNCLOAK)]);
        self.broadcast(&own, &[Action::UncloakBall { id: ship }, fade(ship, wire::FX_UNCLOAK)]);
        self.wake_grid(ship);
    }
    /// Once per Evolve: cloaked ships leave the views they faded from, and one that
    /// something has come close to shows itself.
    pub(super) fn cloaks_evolved(&mut self) {
        for (ship, pilots) in std::mem::take(&mut self.cloaks.fading) {
            let synced = |pilot: &u64| self.observers.get(pilot).is_some_and(|observer| observer.synced);
            let pilots: Vec<u64> = pilots.into_iter().filter(synced).collect();
            self.broadcast(&pilots, &[Action::RemoveBalls { ids: vec![ship] }]);
        }
        let now = self.now.0;
        self.cloaks.recalibrating.retain(|_, until| *until > now);
        let met: Vec<(i64, i64)> = self.cloaks.hidden.iter().filter(|ship| !self.park.in_warp(**ship))
            .filter_map(|ship| Some((*ship, self.near_cloak(*ship)?))).collect();
        for (ship, other) in met {
            let why = ActivationRefusal::CloakProximity { distance: CLOAK_RANGE, other: self.ball_type(other) };
            self.drop_cloak(ship, Some(why));
        }
    }
    /// Stop the cloaking device of a ship that has been found.
    pub(super) fn drop_cloak(&mut self, ship: i64, why: Option<ActivationRefusal>) {
        let device = self.combat.seats.get(&ship).and_then(|seat| {
            seat.cycles.iter().find(|(_, cycle)| cycle.program.does(Event::Cloak)).map(|(module, _)| *module)
        });
        if let Some(device) = device { self.stop_cycle(ship, device, why, true); }
        self.uncloak(ship);
    }
}

fn fade(ship: i64, guid: &'static [u8]) -> Action {
    Action::SpecialFx { ship, target: None, guid, start: true, active: false }
}
