//! Mining-cycle completion in the system that owns the rock and the ship.
use super::{ActivationRefusal, SystemTask, id};
use super::super::{
    combat::activation::Cycle,
    mining::{Rock, generation},
};
use crate::{
    dogma_service::activation::{MINING_AMOUNT_ATTRIBUTE, SPECIALTY_MINING_AMOUNT_ATTRIBUTE},
    outbound::SelectedEvent,
};
use crucysian_domain::flags;
use crucysian_storage::space_mining::{MineRequest, MineResult};
use std::{collections::BTreeMap, sync::Arc};

pub(super) struct Mining {
    rocks: BTreeMap<i64, Rock>,
    generation: i64,
    pending: BTreeMap<(i64, u64), (MiningJob, bool)>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MiningJob {
    pub request: MineRequest,
    pub master: u64,
    pub seq: u64,
}

pub(crate) struct MiningOutcome {
    pub result: MineResult,
    pub inventory: Option<Arc<SelectedEvent>>,
}

impl Mining {
    pub(super) fn new(rocks: BTreeMap<i64, Rock>, generation: i64) -> Self {
        Self { rocks, generation, pending: BTreeMap::new() }
    }

    pub(super) fn rock(&self, ball: i64) -> Option<&Rock> {
        self.rocks.get(&ball).filter(|rock| rock.remaining > 0)
    }
}

impl SystemTask {
    pub(super) fn refresh_ore(&mut self) {
        let next = generation(self.now.0);
        if next == self.mining.generation {
            return;
        }
        self.mining.generation = next;
        for rock in self.mining.rocks.values_mut() {
            if rock.remaining == 0 && let Err(error) = self.park.add(rock.ball.clone()) {
                eprintln!("space: asteroid {} could not regenerate: {error:#}", rock.ball.id);
                continue;
            }
            rock.remaining = rock.initial;
        }
    }

    /// A completed cycle's ore, credited on the writer; a deactivated laser still
    /// finishes its cycle, so every extraction is a whole cycle's.
    pub(super) fn extract_ore(&mut self, ship: i64, master: u64, cycle: &Cycle) {
        if self.mining.pending.contains_key(&(ship, master)) {
            return;
        }
        let Some(rock) = cycle.target.and_then(|ball| self.mining.rock(ball)) else {
            self.stop_cycle(ship, master, None, true);
            return;
        };
        let Some(info) = self.ships.get(&(ship as u64)) else { return };
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let hull = &seat.profile.hull;
        let (hold_flag, hold_capacity) = if hull.ore_hold_capacity > 0.0 {
            (flags::SPECIALIZED_ORE_HOLD, hull.ore_hold_capacity)
        } else {
            (flags::CARGO, hull.cargo_capacity)
        };
        let mut volume = 0.0;
        for member in &cycle.members {
            let Some(module) = seat.profile.modules.get(member) else { continue };
            let Some(effect) = module.effect.as_ref() else { continue };
            let base = effect.value(MINING_AMOUNT_ATTRIBUTE);
            let crystal = module.charge.as_ref().filter(|charge| {
                seat.slots.get(member).and_then(|slot| slot.charge)
                    .is_some_and(|loaded| loaded.type_id == charge.type_id)
            });
            let specialty = crystal.and_then(|charge| charge.mining_specialty);
            volume += match specialty {
                Some((group, multiplier)) if group == rock.slim.group_id && multiplier > 0.0 => {
                    base.max(effect.value(SPECIALTY_MINING_AMOUNT_ATTRIBUTE)) * multiplier
                }
                _ => base,
            };
        }
        let request = MineRequest {
            character: info.slim.character_id,
            ship: ship as u64,
            system: self.statics.system_id(),
            context: info.context_revision,
            asteroid: rock.slim.item_id,
            generation: self.mining.generation,
            ore_type: rock.slim.type_id,
            initial_units: rock.initial,
            yield_volume: volume,
            hold_flag,
            hold_capacity,
        };
        let job = MiningJob { request, master, seq: cycle.seq };
        let submitted = self.profiles.mine(job);
        self.mining.pending.insert((ship, master), (job, submitted));
    }

    pub(super) fn retry_mining(&mut self) {
        let work = &self.profiles;
        let seats = &self.combat.seats;
        self.mining.pending.retain(|(ship, master), (job, submitted)| {
            if !*submitted {
                if !seats.get(ship).is_some_and(|seat| {
                    seat.cycles.get(master).is_some_and(|cycle| cycle.seq == job.seq)
                }) {
                    return false;
                }
                *submitted = work.mine(*job);
            }
            true
        });
    }

    pub(super) fn mining_finished(&mut self, job: MiningJob, outcome: Option<MiningOutcome>) {
        let ship = id(job.request.ship);
        let master = job.master;
        if !self.mining.pending.get(&(ship, master)).is_some_and(|(pending, _)| pending.seq == job.seq) {
            return;
        }
        self.mining.pending.remove(&(ship, master));
        let Some(outcome) = outcome else {
            if self.combat.seats.get(&ship).and_then(|seat| seat.cycles.get(&master))
                .is_some_and(|cycle| cycle.seq == job.seq)
            {
                self.stop_cycle(ship, master, None, true);
            }
            return;
        };
        if let Some(cargo) = &outcome.result.cargo {
            self.performance.mined(cargo.item.quantity.saturating_sub(outcome.result.previous_quantity));
        }
        if let Some(event) = outcome.inventory.as_ref()
            && self.ships.get(&job.request.ship).is_some_and(|info| info.context_revision == job.request.context)
        {
            self.hub.notify(&[job.request.character], event);
        }
        if outcome.result.cargo.is_some()
            && let Some(rock) = self.mining.rocks.get(&id(job.request.asteroid))
        {
            self.wear_mining_crystals(ship, master, job.seq, rock.slim.group_id);
        }
        if job.request.generation == self.mining.generation
            && let Some(rock) = self.mining.rocks.get_mut(&id(job.request.asteroid))
        {
            rock.remaining = rock.remaining.min(outcome.result.remaining);
            if rock.remaining == 0 {
                self.park.remove(id(job.request.asteroid));
                self.route_bubbles(Vec::new());
                self.drop_unreachable_locks();
            }
        }
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let Some(cycle) = seat.cycles.get(&master).filter(|cycle| cycle.seq == job.seq).cloned() else { return };
        let Some(effect) = seat.profile.modules.get(&master).and_then(|module| module.effect.clone()) else { return };
        if outcome.result.hold_full || outcome.result.remaining == 0 {
            let error = if outcome.result.hold_full {
                ActivationRefusal::CargoFull {
                    unit_volume: outcome.result.unit_volume,
                    free_volume: outcome.result.free_volume,
                }
            } else {
                ActivationRefusal::TargetGone {
                    module_type: seat.profile.modules[&master].type_id,
                    target_type: job.request.ore_type,
                }
            };
            self.stop_cycle(ship, master, Some(error), true);
        } else {
            self.continue_cycle(ship, master, cycle, &effect);
        }
    }

    fn wear_mining_crystals(&mut self, ship: i64, master: u64, seq: u64, ore_group: u32) {
        let combat = &mut self.combat;
        let Some(seat) = combat.seats.get_mut(&ship) else { return };
        let Some(cycle) = seat.cycles.get(&master).filter(|cycle| cycle.seq == seq) else { return };
        let mut changes = Vec::new();
        let mut destroyed = false;
        for member in &cycle.members {
            let Some(profile) = seat.profile.modules.get(member).and_then(|module| module.charge.as_ref()) else { continue };
            let Some((group, _)) = profile.mining_specialty else { continue };
            let Some(crystal) = profile.crystal else { continue };
            let Some(slot) = seat.slots.get_mut(member) else { continue };
            if group == ore_group && slot.charge.is_some_and(|charge| charge.item == profile.item)
                && let Some(change) = slot.wear_crystal(crystal, || combat.rng.next_f64())
            {
                changes.push(change);
                destroyed |= slot.crystal_lost.is_some();
            }
        }
        for change in changes {
            self.attribute_changes(ship, Some(change));
        }
        if destroyed {
            self.checkpoints.mark(ship as u64, true);
        }
    }
}
