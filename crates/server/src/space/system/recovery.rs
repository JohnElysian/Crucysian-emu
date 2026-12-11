//! Tractor beams and salvagers. The client draws both and has their messages; the rules
//! behind them were the server's own, and are a reconstruction.
use super::super::combat::{activation::{ActivationRefusal, Cycle}, profile::ModuleEffect};
use super::super::loss::debris_slim;
use super::{Action, Debris, SystemTask, debris};
use crate::dogma_service::activation::{ACCESS_DIFFICULTY_BONUS, MAX_TRACTOR_VELOCITY};
use crate::outbound::SelectedEvent;
use crucysian_protocol::exceptions::{MessageParam, MessageParams};
use crucysian_simulation::destiny::{Ball, Vector};
use crucysian_storage::{
    combat::LossDebris,
    space_cargo::{ContainerKind, JETCAN_LIFETIME, LootedWreck, SpaceContainer},
    space_salvage::{SalvageOutcome, SalvageRequest},
};
use std::sync::Arc;

/// How a towed container flies, and how far from the ship it is kept.
const TOWED_MASS: f64 = 10_000.0;
const TOWED_AGILITY: f32 = 100.0;
const TOW_RANGE: f32 = 1_500.0;

/// The module that has hold of a container.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Tow {
    ship: i64,
    module: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct SalvageJob {
    pub request: SalvageRequest,
    pub wreck: i64,
    pub wreck_type: u32,
}
/// A committed salvage, what the pilot's client is told of it, and the container the
/// wreck's contents were left in.
pub(crate) struct Salvaged {
    pub outcome: SalvageOutcome,
    pub inventory: Vec<Arc<SelectedEvent>>,
    pub can: Option<(Ball, Debris)>,
}

impl SystemTask {
    pub(super) fn towable(&self, ball: i64) -> bool {
        self.debris.get(&ball).is_some_and(|debris| debris.container.is_none_or(|state| state.kind.holds_items()))
            && !self.retirements.contains_key(&ball)
    }
    pub(super) fn salvageable(&self, ball: i64) -> bool {
        self.debris.get(&ball).is_some_and(|debris| debris.slim.wreck.is_some()) && !self.retirements.contains_key(&ball)
    }
    pub(super) fn tow_check(&self, ship: i64, module: u64, module_type: u32, target: i64) -> Result<(), ActivationRefusal> {
        let Some(info) = u64::try_from(ship).ok().and_then(|ship| self.ships.get(&ship)) else { return Err(ActivationRefusal::Invalid) };
        if self.towed.get(&target).is_some_and(|tow| *tow != Tow { ship, module }) {
            return Err(ActivationRefusal::CannotTow { key: "InvalidTargetCanAlreadyTractored", module_type });
        }
        if !self.loot_right(info.slim.character_id, info.slim.corporation_id, target as u64) {
            return Err(ActivationRefusal::CannotTow { key: "InvalidTargetCanOwner", module_type });
        }
        Ok(())
    }
    /// A tractor beam takes hold: the container follows the ship.
    pub(super) fn tow(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect) {
        let Some((target, module)) = cycle.target.zip(cycle.members.first().copied()) else { return };
        if self.towed.contains_key(&target) { return; }
        let speed = effect.value(MAX_TRACTOR_VELOCITY) as f32;
        let taken = self.park.set_free(target, TOWED_MASS, TOWED_AGILITY, speed)
            .and_then(|()| self.park.set_speed_fraction(target, 1.0))
            .and_then(|()| self.park.follow(target, ship, TOW_RANGE));
        if let Err(error) = taken {
            eprintln!("space: container {target} not towed: {error}");
            return;
        }
        self.towed.insert(target, Tow { ship, module });
        self.broadcast(&self.pilots_seeing(target), &[
            Action::SetBallMass { id: target, mass: TOWED_MASS },
            Action::SetBallAgility { id: target, agility: f64::from(TOWED_AGILITY) },
            Action::SetMaxSpeed { id: target, speed },
            Action::SetBallFree { id: target, free: true },
            Action::SetSpeedFraction { id: target, fraction: 1.0 },
            Action::FollowBall { id: target, target: ship, range: TOW_RANGE },
        ]);
    }
    /// A tractor beam lets go: the container stays where it has come to.
    pub(super) fn release_tow(&mut self, ship: i64, cycle: &Cycle) {
        let Some((target, module)) = cycle.target.zip(cycle.members.first().copied()) else { return };
        if self.towed.get(&target) != Some(&Tow { ship, module }) { return; }
        self.towed.remove(&target);
        if self.park.set_rigid(target).is_err() { return; }
        let Some(point) = self.park.ball(target).map(|ball| ball.position) else { return };
        self.broadcast(&self.pilots_seeing(target), &[
            Action::SetBallFree { id: target, free: false },
            Action::SetBallRigid { id: target },
            Action::SetBallPosition { id: target, point },
        ]);
        let Some(debris) = self.debris.get_mut(&target) else { return };
        if let Some(wreck) = debris.unopened.as_mut() {
            wreck.position = point;
        } else if debris.container.is_some() {
            self.profiles.move_container(target as u64, self.statics.system_id(), point);
        }
    }

    /// A salvager's cycle ends; whether it is done with this wreck.
    pub(super) fn salvage(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect) -> bool {
        let Some((wreck, character)) = cycle.target.zip(self.pilot_character(ship)) else { return true };
        let Some(debris) = self.debris.get(&wreck) else { return true };
        let wreck_type = debris.slim.type_id;
        let stored = debris.container.is_some();
        let kind = [("type", MessageParam::Type(wreck_type))];
        if self.salvaged.contains(&wreck) {
            self.notice(character, "SalvagingTooLate", &kind);
            return true;
        }
        let catalog = Arc::clone(&self.npc_catalog);
        let found = catalog.salvage.get(&wreck_type);
        let chance = (found.map_or(0.0, |found| found.difficulty) + effect.value(ACCESS_DIFFICULTY_BONUS)) / 100.0;
        if chance <= 0.0 {
            self.notice(character, "SalvagingTooComplex", &kind);
            return true;
        }
        if self.combat.rng.next_f64() >= chance {
            self.notice(character, "SalvagingFailure", &[]);
            return false;
        }
        let materials = found.map(|found| found.loot.roll(&mut self.combat.rng)).unwrap_or_default();
        let (Some(info), Some(seat), Some(body)) = (self.ships.get(&(ship as u64)), self.combat.seats.get(&ship), self.park.ball(wreck)) else { return true };
        let request = SalvageRequest {
            character,
            ship: ship as u64,
            system: self.statics.system_id(),
            context: info.context_revision,
            at_sim: self.now.0,
            wreck: stored.then_some(wreck as u64),
            position: body.position,
            hold_capacity: seat.profile.hull.cargo_capacity,
            materials,
        };
        if self.profiles.salvage(SalvageJob { request, wreck, wreck_type }) { self.salvaged.insert(wreck); }
        true
    }
    pub(super) fn salvage_finished(&mut self, job: &SalvageJob, done: Option<Salvaged>) {
        let Some(Salvaged { outcome, inventory, can }) = done else {
            self.salvaged.remove(&job.wreck);
            return;
        };
        let character = job.request.character;
        if self.ships.get(&job.request.ship).is_some_and(|info| info.context_revision == job.request.context) {
            for event in &inventory { self.hub.notify(&[character], event); }
        }
        let overloaded = match outcome {
            SalvageOutcome::TooMuchLoot { volume, most } => {
                self.salvaged.remove(&job.wreck);
                self.notice(character, "SalvageTooMuchLoot", &[("volume", MessageParam::float(volume)), ("maxvolume", MessageParam::float(most))]);
                return;
            }
            SalvageOutcome::Salvaged { overloaded, .. } => overloaded,
        };
        let message = match (job.request.materials.is_empty(), overloaded) {
            (true, _) => "SalvagingSuccessHollow",
            (false, true) => "SalvagingSuccessOverloaded",
            (false, false) => "SalvagingSuccess",
        };
        self.notice(character, message, &[("type", MessageParam::Type(job.wreck_type))]);
        // A wreck first opened while its salvage was on its way to storage stands until
        // it expires: what it holds is being taken.
        let Some(standing) = self.debris.get(&job.wreck).filter(|debris| debris.container.is_none() || job.request.wreck.is_some()) else { return };
        let left = standing.unopened.as_deref().cloned();
        let position = self.park.ball(job.wreck).map_or(job.request.position, |ball| ball.position);
        self.remove_debris(job.wreck);
        if let Some(can) = can && let Err(error) = self.insert_debris(can) {
            eprintln!("space: salvaged wreck's container not shown: {error:#}");
        }
        if let Some(left) = left { self.leave_loot(left, position); }
        self.route_bubbles(Vec::new());
    }
    /// What a salvaged NPC wreck held stays behind in a cargo container.
    fn leave_loot(&mut self, wreck: LootedWreck, position: Vector) {
        let Some(item_id) = self.profiles.item_id() else { return };
        let kind = self.npc_catalog.jetcan;
        let container = SpaceContainer {
            item_id,
            type_id: kind.type_id,
            kind: ContainerKind::Jetcan,
            launcher: None,
            created_sim: self.now.0,
            expires_sim: self.now.0.saturating_add(JETCAN_LIFETIME),
            ..wreck.container
        };
        let slim = debris_slim(&LossDebris { container, empty: false });
        let unopened = Some(Box::new(LootedWreck { container, position, loot: wreck.loot }));
        self.stand_transient(debris(kind, Debris { slim, container: None, unopened }, position), container.expires_sim);
    }
    /// One of the client's messages, to one pilot.
    pub(super) fn notice(&self, character: u64, message: &str, fields: &[(&'static str, MessageParam)]) {
        let Ok(params) = MessageParams::new(fields) else { return };
        let arguments = Arc::new(super::wire::remote_message(message, &params));
        self.hub.notify(&[character], &Arc::new(SelectedEvent { name: "OnRemoteMessage", arguments }));
    }
}
