//! Overloading in the system task: which modules are overloaded, what that does to the
//! modules of their rack, and mending those with repair paste.
use super::{SystemTask, id};
use crate::dogma_service::DAMAGE_ATTRIBUTE;
use crate::space::combat::{
    Seat, Timer,
    activation::{ActivationRefusal, TICKS_PER_MS, ticks},
    godma_wire::{ShipEffect, ship_effect_event},
    heat::{Overload, RACKS, Repair, gauge_attributes},
};
use crucysian_domain::flags;
use crucysian_simulation::recharge::SimTime100ns;
use crucysian_storage::{dogma::DogmaAttributeDelta, module_repair::ModuleRepair};
use std::collections::BTreeSet;

/// Nanite Repair Paste.
pub(crate) const REPAIR_PASTE: u32 = 28_668;
const TICKS_PER_MINUTE: f64 = TICKS_PER_MS * 60_000.0;
/// How long a burnt-out module has to go offline before it is asked to again.
const BURNT_OUT_RETRY: i64 = 5 * 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HeatAction {
    Overload,
    StopOverload,
    CancelOverload,
    CancelStopOverload,
    OverloadRack,
    StopOverloadRack,
    /// With this many units of repair paste in the hold.
    Repair { paste: u64 },
    StopRepair,
}
/// A burnt-out module, to be taken offline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BurntOut {
    pub account: u64,
    pub character: u64,
    pub ship: u64,
    pub module: u64,
}

/// The rack a module is in, by its place in `RACKS`, and its slot there.
fn place(flag: u32) -> Option<(usize, u32)> {
    let rack = flags::rack_of(flag)?;
    Some((RACKS.iter().position(|r| *r == rack)?, rack.index(flag)?))
}
fn overload_of(seat: &Seat, module: u64) -> Option<Overload> {
    seat.profile.modules.get(&module).filter(|m| m.online)?.heat.overload
}

impl SystemTask {
    /// What a pilot's heat buttons do; the modules it concerned.
    pub(super) fn heat(&mut self, ship_id: u64, module: u64, action: HeatAction) -> Result<Vec<u64>, ActivationRefusal> {
        let ship = id(ship_id);
        let seat = self.combat.seats.get(&ship).filter(|seat| !seat.dying).ok_or(ActivationRefusal::Invalid)?;
        let profile = seat.profile.modules.get(&module).ok_or(ActivationRefusal::Invalid)?;
        let master = seat.banks.master_of(module).unwrap_or(module);
        let bank = seat.banks.members(master);
        match action {
            HeatAction::Repair { paste } => return self.repair_module(ship, module, paste).map(|()| vec![module]),
            HeatAction::StopRepair => {
                self.stop_repair(ship, module);
                return Ok(Vec::new());
            }
            HeatAction::CancelOverload | HeatAction::CancelStopOverload => {
                let starting = action == HeatAction::CancelOverload;
                let seat = self.combat.seats.get_mut(&ship).ok_or(ActivationRefusal::Invalid)?;
                seat.heat.pending.retain(|m, start| *start != starting || !bank.contains(m));
                return Ok(bank);
            }
            _ => {}
        }
        let starting = matches!(action, HeatAction::Overload | HeatAction::OverloadRack);
        let modules: Vec<u64> = if matches!(action, HeatAction::OverloadRack | HeatAction::StopOverloadRack) {
            let rack = flags::rack_of(profile.flag);
            seat.profile.modules.values()
                .filter(|m| flags::rack_of(m.flag) == rack && overload_of(seat, m.item).is_some())
                .map(|m| m.item)
                .collect()
        } else {
            if overload_of(seat, module).is_none() {
                return Err(ActivationRefusal::NotActivatible { module_type: profile.type_id });
            }
            bank
        };
        if starting {
            if !seat.heat.repairs.is_empty() {
                let key = "CanNotOverloadModuleOnShipThatHasModuleRepair";
                return Err(ActivationRefusal::Module { key, module_type: profile.type_id });
            }
            let level = modules.iter().filter_map(|m| overload_of(seat, *m)).map(|o| o.thermodynamics).max().unwrap_or(0);
            if seat.profile.heat.thermodynamics < level {
                return Err(ActivationRefusal::Thermodynamics { level });
            }
        }
        let now: BTreeSet<u64> = modules.iter().copied().filter(|m| seat.cycle_of(*m).is_none()).collect();
        let seat = self.combat.seats.get_mut(&ship).ok_or(ActivationRefusal::Invalid)?;
        for module in &modules {
            seat.heat.pending.remove(module);
            if !now.contains(module) && seat.heat.overloaded.contains(module) != starting {
                seat.heat.pending.insert(*module, starting);
            }
        }
        self.set_overloaded(ship, &now, starting);
        Ok(modules)
    }

    /// Overloads start or stop now.
    fn set_overloaded(&mut self, ship: i64, modules: &BTreeSet<u64>, overloaded: bool) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let mut changed = Vec::new();
        for module in modules {
            let turned = if overloaded { seat.heat.overloaded.insert(*module) } else { seat.heat.overloaded.remove(module) };
            if turned && let Some(overload) = seat.profile.modules.get(module).and_then(|m| m.heat.overload) {
                changed.push((*module, overload.effect));
            }
        }
        if changed.is_empty() { return; }
        if let Some(character) = self.pilot_character(ship) {
            for (module, effect) in changed {
                let notice = ShipEffect {
                    module,
                    effect,
                    character,
                    ship: u64::try_from(ship).unwrap_or(0),
                    target: None,
                    at: self.now.0,
                    start_time: self.now.0,
                    start: overloaded,
                    active: overloaded,
                    cycle: None,
                    seed: None,
                    error: None,
                };
                match ship_effect_event(&notice, self.limits) {
                    Ok(event) => self.hub.notify(&[character], &event),
                    Err(error) => eprintln!("space: overload notice for {character} not built: {error:#}"),
                }
            }
        }
        self.read_gauges(ship);
        self.request_profile(ship);
    }

    /// Each rack takes heat in as its overloaded modules run; the pilot's gauge is told
    /// when that changes.
    pub(super) fn read_gauges(&mut self, ship: i64) {
        let now = self.now;
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let mut absorption = [0.0; RACKS.len()];
        for module in seat.cycles.values().flat_map(|c| &c.members).filter(|m| seat.heat.overloaded.contains(m)) {
            let Some(profile) = seat.profile.modules.get(module) else { continue };
            if let Some(((rack, _), overload)) = place(profile.flag).zip(profile.heat.overload) {
                absorption[rack] += overload.absorption;
            }
        }
        let facts = &seat.profile.heat;
        let mut changes = Vec::new();
        for (rack, absorption) in absorption.into_iter().enumerate() {
            let gauge = &mut seat.heat.gauges[rack];
            if gauge.absorption == absorption { continue; }
            let old = *gauge;
            gauge.heat = old.heat(now, &facts.racks[rack], facts.generation);
            gauge.at = now;
            gauge.absorption = absorption;
            let (heat_attribute, absorption_attribute) = gauge_attributes(rack);
            changes.push((heat_attribute, old.heat, gauge.heat));
            changes.push((absorption_attribute, old.absorption, absorption));
        }
        let item_id = u64::try_from(ship).unwrap_or(0);
        for (attribute_id, old_value, new_value) in changes {
            self.attribute_changes(ship, Some(DogmaAttributeDelta { item_id, attribute_id, old_value, new_value }));
        }
    }

    /// A cycle of these modules ended: overloads that waited for it start or stop.
    pub(super) fn settle_overloads(&mut self, ship: i64, members: &[u64]) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        if seat.heat.pending.is_empty() { return; }
        let due: Vec<(u64, bool)> = members.iter().filter_map(|m| Some((*m, seat.heat.pending.remove(m)?))).collect();
        for starting in [true, false] {
            let modules: BTreeSet<u64> = due.iter().filter(|(_, s)| *s == starting).map(|(m, _)| *m).collect();
            self.set_overloaded(ship, &modules, starting);
        }
    }

    /// Overloads of modules that went offline end.
    pub(super) fn cool_offline(&mut self, ship: i64) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let online = |m: &u64| seat.profile.modules.get(m).is_some_and(|p| p.online);
        let off: BTreeSet<u64> = seat.heat.overloaded.iter().copied().filter(|m| !online(m)).collect();
        seat.heat.pending.retain(|m, _| seat.profile.modules.get(m).is_some_and(|p| p.online));
        self.set_overloaded(ship, &off, false);
    }

    /// A cycle of overloaded modules ended: their rack's modules may be damaged.
    pub(super) fn burn(&mut self, ship: i64, members: &[u64]) {
        let now = self.now;
        let combat = &mut self.combat;
        let Some(seat) = combat.seats.get_mut(&ship) else { return };
        if seat.heat.overloaded.is_empty() { return; }
        let facts = &seat.profile.heat;
        let fitted: Vec<(u64, usize, u32, f64)> = seat.profile.modules.values()
            .filter(|m| m.online)
            .filter_map(|m| place(m.flag).map(|(rack, slot)| (m.item, rack, slot, m.heat.hp)))
            .collect();
        let mut changes = Vec::new();
        let mut burnt = BTreeSet::new();
        for member in members.iter().filter(|m| seat.heat.overloaded.contains(m)) {
            let Some(module) = seat.profile.modules.get(member) else { continue };
            let (Some((rack, slot)), Some(overload)) = (place(module.flag), module.heat.overload) else { continue };
            let heat = seat.heat.gauges[rack].heat(now, &facts.racks[rack], facts.generation);
            for &(item, _, at, hp) in fitted.iter().filter(|(_, r, ..)| *r == rack) {
                if combat.rng.next_f64() >= facts.damage_chance(rack, heat, at.abs_diff(slot), fitted.len()) { continue; }
                let state = seat.slots.entry(item).or_default();
                let old_value = state.damage;
                if old_value >= hp { continue; }
                state.damage = (old_value + overload.damage).min(hp);
                changes.push(DogmaAttributeDelta { item_id: item, attribute_id: DAMAGE_ATTRIBUTE, old_value, new_value: state.damage });
                if state.damage >= hp {
                    burnt.insert(item);
                }
            }
        }
        for change in changes {
            self.attribute_changes(ship, Some(change));
        }
        for module in burnt {
            self.burn_out(ship, module);
        }
    }
    fn burn_out(&mut self, ship: i64, module: u64) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        seat.heat.pending.remove(&module);
        let master = seat.cycle_of(module);
        self.set_overloaded(ship, &BTreeSet::from([module]), false);
        if let Some(master) = master {
            self.stop_cycle(ship, master, None, true);
        }
        self.burnt_out(ship, module);
    }
    /// Take a burnt-out module offline, and see that it went.
    pub(super) fn burnt_out(&mut self, ship: i64, module: u64) {
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let Some(account) = seat.owner.account() else { return };
        if !seat.burnt_out(module) || !seat.profile.modules.get(&module).is_some_and(|m| m.online) { return; }
        let (Some(character), Ok(ship_id)) = (self.pilot_character(ship), u64::try_from(ship)) else { return };
        self.profiles.burn_out(BurntOut { account, character, ship: ship_id, module });
        let seq = self.combat.next_seq();
        self.combat.schedule(SimTime100ns(self.now.0.saturating_add(BURNT_OUT_RETRY)), seq, Timer::BurntOut { ship, module });
    }

    fn repair_module(&mut self, ship: i64, module: u64, paste: u64) -> Result<(), ActivationRefusal> {
        let now = self.now;
        let seat = self.combat.seats.get(&ship).ok_or(ActivationRefusal::Invalid)?;
        let profile = seat.profile.modules.get(&module).ok_or(ActivationRefusal::Invalid)?;
        let damage = seat.slots.get(&module).map_or(0.0, |slot| slot.damage);
        let refused = |key| Err(ActivationRefusal::Module { key, module_type: profile.type_id });
        if seat.heat.repairs.contains_key(&module) {
            return Ok(());
        }
        if damage <= 0.0 {
            return refused("RepairModuleNotDamaged");
        }
        if seat.burnt_out(module) {
            return refused("ModuleTooDamagedToRepairGoToStation");
        }
        if !seat.heat.overloaded.is_empty() || seat.heat.pending.values().any(|starting| *starting) {
            return Err(ActivationRefusal::Refused("CanNotRepairWhileModulesOverloaded"));
        }
        if seat.cycle_of(module).is_some() {
            return refused("CanNotRepairWhileModuleIsActive");
        }
        let facts = &seat.profile.heat;
        if facts.repair_rate <= 0.0 {
            return Err(ActivationRefusal::Invalid);
        }
        let units = paste_for(damage, facts.repair_cost);
        if seat.heat.repairs.values().map(|repair| repair.units).sum::<u64>() + units > paste {
            return Err(ActivationRefusal::NoPaste { type_id: REPAIR_PASTE });
        }
        let done = SimTime100ns(now.0.saturating_add((damage / facts.repair_rate * TICKS_PER_MINUTE) as i64));
        let seq = self.combat.next_seq();
        self.combat.schedule(done, seq, Timer::Repair { ship, module, seq });
        if let Some(seat) = self.combat.seats.get_mut(&ship) {
            seat.heat.repairs.insert(module, Repair { seq, started: now, units, finishing: false });
        }
        Ok(())
    }
    pub(super) fn repair_due(&mut self, ship: i64, module: u64, seq: u64) {
        if self.combat.seats.get(&ship).and_then(|seat| seat.heat.repairs.get(&module)).is_some_and(|repair| repair.seq == seq) {
            self.stop_repair(ship, module);
        }
    }
    /// A repair ends: what its time has mended takes its paste.
    fn stop_repair(&mut self, ship: i64, module: u64) {
        let now = self.now;
        let system = self.statics.system_id();
        let Ok(ship_id) = u64::try_from(ship) else { return };
        let Some(context) = self.ships.get(&ship_id).map(|info| info.context_revision) else { return };
        let Some(character) = self.pilot_character(ship) else { return };
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let facts = &seat.profile.heat;
        let Some(repair) = seat.heat.repairs.get_mut(&module).filter(|repair| !repair.finishing) else { return };
        let damage = seat.slots.get(&module).map_or(0.0, |slot| slot.damage);
        let minutes = (now.0 - repair.started.0).max(0) as f64 / TICKS_PER_MINUTE;
        let mended = (facts.repair_rate * minutes).min(damage);
        if mended <= 0.0 {
            seat.heat.repairs.remove(&module);
            return;
        }
        repair.finishing = true;
        let job = ModuleRepair {
            character,
            ship: ship_id,
            system,
            context,
            module,
            damage: damage - mended,
            paste: REPAIR_PASTE,
            units: paste_for(mended, facts.repair_cost),
            at_sim: now.0,
        };
        if !self.profiles.repair_module(job) {
            self.module_repaired(ship_id, module, None);
        }
    }
    /// A repair's paste was used (`damage`: what is left of the module's), or not.
    pub(super) fn module_repaired(&mut self, ship_id: u64, module: u64, damage: Option<f64>) {
        let ship = id(ship_id);
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        seat.heat.repairs.remove(&module);
        let (Some(new_value), Some(slot)) = (damage, seat.slots.get_mut(&module)) else { return };
        let old_value = std::mem::replace(&mut slot.damage, new_value);
        self.attribute_changes(ship, Some(DogmaAttributeDelta { item_id: module, attribute_id: DAMAGE_ATTRIBUTE, old_value, new_value }));
    }

    /// The length of a running cycle follows its module's, once the profile it waited
    /// for is in.
    pub(super) fn retime_cycles(&mut self, ship: i64) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        for master in std::mem::take(&mut seat.heat.retimed) {
            let Some(seat) = self.combat.seats.get(&ship) else { return };
            let Some(mut cycle) = seat.cycles.get(&master).cloned() else { continue };
            let Some(effect) = seat.profile.modules.get(&master).and_then(|m| m.effect.clone()) else { continue };
            let duration = ticks(effect.duration_ms);
            if cycle.program.endless() || duration <= 0 || duration == cycle.duration { continue; }
            cycle.duration = duration;
            cycle.seq = self.combat.next_seq();
            self.combat.schedule(cycle.ends(), cycle.seq, Timer::Cycle { ship, master, seq: cycle.seq });
            let program = std::sync::Arc::clone(&cycle.program);
            self.tell_effect(ship, &cycle, &effect, &program, true, None);
            if let Some(seat) = self.combat.seats.get_mut(&ship) {
                seat.cycles.insert(master, cycle);
            }
        }
    }
    /// A cycle starts: if its overloads are not in the profile yet, it takes its length
    /// from the one that has them.
    pub(super) fn await_retiming(&mut self, ship: i64, master: u64) {
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let Some(overload) = seat.profile.modules.get(&master).and_then(|m| m.heat.overload) else { return };
        if seat.heat.overloaded.contains(&master) != seat.profile.active.contains(&(master, overload.effect)) {
            seat.heat.retimed.insert(master);
        }
    }
}

/// The paste that mends this much damage.
fn paste_for(damage: f64, cost: f64) -> u64 {
    (damage * cost).ceil().max(1.0) as u64
}
