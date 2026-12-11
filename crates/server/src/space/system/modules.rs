//! Module activation in the system task:
//! starting, cycling and stopping modules and banks, their capacitor and charges,
//! and the profile jobs their modifiers need. Everything here is arithmetic on the
//! seat's evaluated profile; modifier changes are evaluated by a worker
//! and come back as `Command::ProfileUpdated`.
use super::{Action, SystemTask, id, surface_distance};
use crucysian_domain::security::displayed_tenths;
use crucysian_simulation::combat::WichmannHill;
use crate::dogma_service::{CHARGE_ATTRIBUTE, EnvironmentItem, SublocationChange, quantity_changes_event};
use crate::fitting::banks::WeaponBanks;
use crate::space::combat::{
    ProfileUpdate,
    activation::{ActivationRefusal, Cycle, LoadedCharge, repeat_count, ticks},
    errors::activation_message,
    godma_wire::{ShipEffect, ship_effect_event},
    godma_wire::{DamageMessage, DamageSide, damage_message_event},
    profile::ModuleEffect,
    Owner,
};
use crucysian_simulation::combat::{ShotEnd, TurretNumbers, hit_grade, turret_chance, turret_multiplier};
use crucysian_simulation::destiny::Ball;
use crate::dogma_service::activation::{EFFECT_USE_MISSILES, EffectProgram, Event};
use crate::space::wire::ModuleFx;
use crucysian_simulation::recharge::SimTime100ns;
use std::sync::Arc;

/// A profile a worker is asked for: the pilot's ship evaluated with
/// `active` running, for the seat's profile `version`; `previous` is the world of
/// the profile it replaces.
pub(crate) struct ProfileJob {
    pub system_id: u64,
    pub ship: u64,
    pub account: u64,
    pub character: u64,
    pub version: u64,
    pub active: Vec<(u64, u32)>,
    /// Other ships' effects on this one (incoming effects).
    pub incoming: Vec<crate::space::combat::Incoming>,
    pub previous: Option<Arc<crate::dogma_service::DogmaWorld>>,
}
/// Where a system's off-tick work goes: a bounded worker pool. Profile results
/// return to the system as `Command::ProfileUpdated`.
pub(crate) trait ProfileSink: Send + Sync {
    /// Queue a job; false when it cannot be queued now (retried each Evolve).
    fn submit(&self, job: ProfileJob) -> bool;
    fn checkpoint(&self, samples: Vec<crucysian_storage::combat_checkpoint::Checkpoint>, done: tokio::sync::oneshot::Sender<bool>);
    fn submit_loss(&self, loss: crate::space::loss::LossJob, report: Arc<crucysian_storage::kills::LossReport>, done: tokio::sync::oneshot::Sender<()>);
    /// Retire a container in storage, off the tick. `wreck_system` authorizes an
    /// early retirement only for a wreck in that system.
    /// `ContainerGone` comes back on success, `RetireFailed` otherwise. False when
    /// the job could not be queued at all; the system then retries it itself.
    fn retire_container(&self, container: u64, at: i64, wreck_system: Option<u64>) -> bool;
    fn mine(&self, job: super::MiningJob) -> bool;
    /// Store a successful salvage; `Salvaged` comes back. False when it cannot be
    /// queued now.
    fn salvage(&self, job: super::SalvageJob) -> bool;
    /// Tell a pilot what a ship's hold has in it.
    fn scan_cargo(&self, character: u64, ship: u64);
    /// Keep the place a container was towed to.
    fn move_container(&self, container: u64, system: u64, position: crucysian_simulation::destiny::Vector);
    /// An unused item ID, for a wreck with loot in it.
    fn item_id(&self) -> Option<u64>;
    /// Record a kill's bounty on the writer; false when it cannot be queued now.
    fn record_bounty(&self, kill: crucysian_storage::npc_bounties::BountyKill) -> bool;
    /// Take a burnt-out module offline.
    fn burn_out(&self, module: super::heat::BurntOut);
    /// Use a repair's paste; `ModuleRepaired` comes back. False when it cannot be queued
    /// now.
    fn repair_module(&self, repair: crucysian_storage::module_repair::ModuleRepair) -> bool;
    /// Take a crime's loss on the writer; `SecurityChanged` or `StandingChanged` comes back.
    /// False when it cannot be queued now.
    fn record_security_loss(&self, loss: crucysian_storage::character_histories::SecurityLoss) -> bool;
    /// Search a ship for contraband, and punish a smuggler; `Smuggling` comes back for one
    /// who will not hand it over.
    fn search_ship(&self, search: crucysian_storage::customs::CustomsSearch);
    /// Look whether what a search found is still aboard; `Discarded` comes back if not.
    fn search_again(&self, search: crucysian_storage::customs::CustomsSearch, found: Vec<crucysian_storage::customs::Smuggled>);
}

/// What a cycle can run: its events change values of its own ship or
/// of its target, and its modifiers land on either (incoming effects).
/// An event on any other item has no seat to change.
fn runnable_now(program: &EffectProgram) -> bool {
    program.events().all(|e| match e {
        Event::Increment { env, .. } | Event::Decrement { env, .. } => matches!(env, EnvironmentItem::Ship | EnvironmentItem::Target),
        _ => true,
    })
}
/// Whether the program's cycle uses the slot's charge.
fn uses_charge(program: &EffectProgram, effect: &ModuleEffect) -> bool {
    program.events().any(|event| match event {
        Event::PowerBoost | Event::LaunchMissile | Event::LaunchFof => true,
        Event::Attack { .. } => effect.intrinsic_damage.is_none(),
        _ => false,
    })
}

impl SystemTask {
    /// Activate (a bank through its master): every
    /// check over every member in the design's order, then the first cycle.
    pub(super) fn activate(
        &mut self,
        ship_id: u64,
        module: u64,
        effect: &[u8],
        target: Option<i64>,
        repeat: i64,
    ) -> Result<(), ActivationRefusal> {
        let ship = id(ship_id);
        let jumping = self.ships.get(&ship_id).is_some_and(|s| s.jumping);
        let in_warp = self.park.in_warp(ship);
        let now = self.now;
        let seat = self.combat.seats.get(&ship).ok_or(ActivationRefusal::Invalid)?;
        if seat.dying { return Err(ActivationRefusal::Invalid); }
        if self.ships.get(&ship_id).is_some_and(|info| info.fitting.is_some()) { return Err(ActivationRefusal::Invalid); }
        let master = seat.banks.master_of(module).unwrap_or(module);
        let mut members = seat.banks.members(master);
        members.sort_by_key(|m| seat.profile.modules.get(m).map_or(u32::MAX, |p| p.flag));
        let mut profiles = Vec::with_capacity(members.len());
        for member in &members {
            profiles.push(seat.profile.modules.get(member).ok_or(ActivationRefusal::Invalid)?);
        }
        let head = profiles[members.iter().position(|m| *m == master).unwrap_or(0)];
        let module_type = head.type_id;
        let effect_profile = head.effect.as_ref().ok_or(ActivationRefusal::NotActivatible { module_type })?;
        if &*effect_profile.name != effect {
            return Err(ActivationRefusal::NotActivatible { module_type });
        }
        // 1. Fitted, online, not loading, not running, runnable, recovered.
        if let Some(offline) = profiles.iter().find(|p| !p.online) {
            return Err(if members.len() > 1 { ActivationRefusal::BankOffline } else { ActivationRefusal::NotOnline { module_type: offline.type_id } });
        }
        let slot = |m: &u64| seat.slots.get(m);
        if members.iter().any(|m| slot(m).is_some_and(|s| s.reloading(now))) {
            return Err(ActivationRefusal::Reloading { module_type });
        }
        if members.iter().any(|m| seat.cycle_of(*m).is_some()) {
            return Err(ActivationRefusal::AlreadyActive { module_type });
        }
        if members.iter().any(|m| seat.burnt_out(*m)) {
            return Err(ActivationRefusal::NotOnline { module_type });
        }
        if members.iter().any(|m| seat.heat.repairs.contains_key(m)) {
            return Err(ActivationRefusal::Module { key: "CanNotActivateModuleWhileBeingRepaired", module_type });
        }
        let own = effect_profile.program.as_ref().ok_or(ActivationRefusal::NotActivatible { module_type })?;
        // A launcher runs what its loaded missile does (00877:1204-1214); with
        // nothing loaded it has nothing to run.
        let program = if own.effect == EFFECT_USE_MISSILES {
            let missile = head.charge.as_ref().and_then(|c| c.missile.as_ref()).ok_or(ActivationRefusal::NoCharges { module_type })?;
            if !missile.launchable() {
                return Err(ActivationRefusal::NotActivatible { module_type });
            }
            &missile.program
        } else {
            own
        };
        if !runnable_now(program) {
            return Err(ActivationRefusal::NotActivatible { module_type });
        }
        let program = Arc::clone(program);
        if effect_profile.duration_ms <= 0.0 && !program.endless() {
            return Err(ActivationRefusal::NotActivatible { module_type });
        }
        if let Some(until) = members.iter().filter_map(|m| slot(m).and_then(|s| s.reactivate_at)).max().filter(|t| *t > now) {
            return Err(ActivationRefusal::Delayed { module_type, delay: until.0 - now.0 });
        }
        // 2-5. Warp and jump, the target, charges and capacitor: as every later
        // cycle checks.
        let target = target.filter(|_| program.targeted());
        let target_type = target.map_or(0, |t| self.ball_type(t));
        self.cycle_check(ship, &members, &program, effect_profile, in_warp, jumping, (target, target_type), true)?;
        let repeat = repeat_count(repeat, program.policy.disallow_auto_repeat || effect_profile.single_cycle);
        // A chanced effect's cycles are judged as godma's repeater judges them,
        // from the seed it is sent (ECM).
        let seed = (program.chanced() && target.is_some()).then(|| self.combat.rng.wichmann_seed());
        let cycle = Cycle {
            effect: effect_profile.effect,
            duration: if program.endless() { i64::MAX } else { ticks(effect_profile.duration_ms) },
            program,
            members,
            target,
            target_type,
            started: now,
            repeat,
            stopping: false,
            seq: 0,
            seed,
            rng: seed.map(WichmannHill::new),
            shown: false,
        };
        if cycle.program.policy.offensive && let Some(target) = cycle.target {
            self.offensive_activation(ship_id, target);
        }
        let seq = self.combat.next_seq();
        self.start_cycle(ship, master, Cycle { seq, ..cycle }, true);
        Ok(())
    }
    /// What a cycle needs to start: the ship neither jumping
    /// nor (unless the effect is warp-safe) in warp, a targeted effect's target
    /// (`target_check`), no crystal worn out, a charge in every member that uses
    /// one, and capacitor for every member's need together (a
    /// reconstruction). `first`: the activation, not a later cycle.
    #[allow(clippy::too_many_arguments)]
    fn cycle_check(
        &self,
        ship: i64,
        members: &[u64],
        program: &EffectProgram,
        effect: &ModuleEffect,
        in_warp: bool,
        jumping: bool,
        (target, target_type): (Option<i64>, u32),
        first: bool,
    ) -> Result<(), ActivationRefusal> {
        let seat = self.combat.seats.get(&ship).ok_or(ActivationRefusal::Invalid)?;
        let module_type = members.first().and_then(|m| seat.profile.modules.get(m)).map_or(0, |p| p.type_id);
        if jumping {
            return Err(ActivationRefusal::Jumping);
        }
        if in_warp && !program.policy.warp_safe {
            return Err(ActivationRefusal::InWarp);
        }
        if program.does(Event::Cloak) {
            if first { self.cloak_check(ship)?; }
        } else if self.hidden(ship) {
            return Err(ActivationRefusal::Refused("DeniedActivateCloaked"));
        }
        if effect.empire_banned && displayed_tenths(self.statics.rows.security) > 0 {
            return Err(ActivationRefusal::Refused("CantInEmpireSpace"));
        }
        if program.does(Event::Pulse) && self.interferes(ship, effect.range) {
            return Err(ActivationRefusal::Interference { module_type, distance: effect.range });
        }
        if program.targeted() {
            self.target_check(ship, module_type, program, effect, target, target_type, first)?;
            if program.does(Event::Tractor) && let Some((target, module)) = target.zip(members.first()) {
                self.tow_check(ship, *module, module_type, target)?;
            }
        }
        if let Some(crystal_type) = members.iter().find_map(|m| seat.slots.get(m).and_then(|s| s.crystal_lost)) {
            return Err(ActivationRefusal::CrystalDestroyed { module_type, crystal_type });
        }
        if members.iter().any(|member| {
            let effect = seat.profile.modules.get(member).and_then(|module| module.effect.as_ref());
            effect.is_some_and(|effect| uses_charge(program, effect))
                && seat.slots.get(member).and_then(|slot| slot.charge).is_none_or(|charge| charge.quantity == 0)
        }) {
            return Err(ActivationRefusal::NoCharges { module_type });
        }
        let need = effect.capacitor_need * members.len() as f64;
        let got = seat.capacitor(self.now);
        if got < need {
            return Err(ActivationRefusal::NotEnoughEnergy { module_type, need, got });
        }
        Ok(())
    }
    /// A targeted effect's target: in view (at activation
    /// `DeniedActivateTargetNotPresent`, later `TargetNoLongerPresent`), a seat (a
    /// station, gate or celestial cannot be shot), locked, and,
    /// for an effect with a range attribute, its surface within the module's range
    /// plus falloff, measured as a lock is. NPCs also check the theoretical reach
    /// of their missiles. Player missiles use their flight time normally.
    #[allow(clippy::too_many_arguments)]
    fn target_check(
        &self,
        ship: i64,
        module_type: u32,
        program: &EffectProgram,
        effect: &ModuleEffect,
        target: Option<i64>,
        target_type: u32,
        first: bool,
    ) -> Result<(), ActivationRefusal> {
        let gone = || if first { ActivationRefusal::TargetNotPresent } else { ActivationRefusal::TargetGone { module_type, target_type } };
        let target = target.ok_or(ActivationRefusal::TargetNotPresent)?;
        let (Some(shooter), Some(goal)) = (self.park.ball(ship), self.park.ball(target)) else { return Err(gone()) };
        if self.departure_in_progress(target) || !self.sees(ship, target) {
            return Err(gone());
        }
        let seat = self.combat.seats.get(&ship).ok_or(ActivationRefusal::Invalid)?;
        let valid_target = if let Some(kind) = effect.mining {
            self.mining.rock(target).is_some_and(|rock| kind.accepts(rock.slim.group_id))
        } else if program.does(Event::Tractor) {
            self.towable(target)
        } else if program.does(Event::Salvage) {
            self.salvageable(target)
        } else {
            self.combat.seats.get(&target).is_some_and(|seat| !seat.dying)
        };
        if !valid_target {
            return Err(ActivationRefusal::CannotActivateOn { module_type, target_type: self.ball_type(target) });
        }
        if !matches!(seat.locks.get(&target), Some(crate::space::combat::targeting::Lock::Locked)) {
            return Err(ActivationRefusal::TargetNotLocked { module_type, target: self.target_name(target) });
        }
        let reach = effect.range + effect.falloff;
        let checks_range = program.policy.range.is_some()
            || matches!(seat.owner, Owner::Entity { .. }) && effect.effect == crate::space::npc::ENTITY_LAUNCHER;
        if checks_range && surface_distance(shooter, goal.position, f64::from(goal.radius)) > reach {
            return Err(ActivationRefusal::TargetTooFar { module_type, target: self.target_name(target), reach });
        }
        Ok(())
    }
    /// Start a cycle at `cycle.started`: capacitor, start events, the cycle's
    /// timer, and godma and the bubble told. `first`: the effect's first cycle
    /// (its modifiers start, and the client hears of it).
    fn start_cycle(&mut self, ship: i64, master: u64, mut cycle: Cycle, first: bool) {
        let now = self.now;
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let Some(effect) = seat.profile.modules.get(&master).and_then(|m| m.effect.clone()) else { return };
        let program = Arc::clone(&cycle.program);
        let ship_id = u64::try_from(ship).unwrap_or(0);
        let need = effect.capacitor_need * cycle.members.len() as f64;
        match seat.adjust(ship_id, CHARGE_ATTRIBUTE, -need, now) {
            Ok(change) => self.attribute_changes(ship, change),
            Err(error) => eprintln!("space: ship {ship} capacitor not drawn: {error:#}"),
        }
        let lands = self.reach_target(ship, &mut cycle);
        self.show_ewar(ship, &mut cycle, lands);
        for member in cycle.members.clone() {
            self.run_events(ship, member, cycle.target, &program.at_start);
        }
        self.fire(ship, &cycle, &effect, &program.at_start);
        self.launch(ship, &cycle, &program.at_start);
        if !program.endless() {
            self.combat.schedule(cycle.ends(), cycle.seq, crate::space::combat::Timer::Cycle { ship, master, seq: cycle.seq });
        }
        let has_modifiers = program.modifies_self();
        if first {
            self.tell_effect(ship, &cycle, &effect, &program, true, None);
        }
        let running = cycle.clone();
        if let Some(seat) = self.combat.seats.get_mut(&ship) {
            seat.cycles.insert(master, cycle);
        }
        self.await_retiming(ship, master);
        if first {
            self.read_gauges(ship);
        }
        if first && has_modifiers {
            self.request_profile(ship);
        }
        if let Some(refusal) = self.reach_out(ship, &running, &effect, &program.at_start) {
            self.stop_cycle(ship, master, Some(refusal), true);
        }
    }
    /// The events of a cycle that reach past its target's values, once for all its
    /// members; what stops the module, if one of them does.
    fn reach_out(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect, events: &[Event]) -> Option<ActivationRefusal> {
        let mut stop = None;
        for event in events {
            match *event {
                Event::Pulse => stop = self.pulse(ship, cycle, effect),
                Event::AreaJam => self.burst(ship, cycle, effect),
                Event::ScanShip | Event::ScanCargo | Event::ScanRocks => self.scan(ship, cycle.target, effect, *event),
                Event::Tractor => self.tow(ship, cycle, effect),
                Event::WarpField => self.refresh_field(ship),
                Event::Cloak => self.cloak(ship),
                _ => {}
            }
        }
        stop
    }
    /// A cycle's timer: its end events, then the next cycle or the stop.
    pub(super) fn end_cycle(&mut self, ship: i64, master: u64, seq: u64) {
        if let Ok(ship) = u64::try_from(ship)
            && let Some(pause) = self.ships.get_mut(&ship).and_then(|info| info.fitting.as_mut()) {
            pause.due.push((master, seq));
            return;
        }
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let Some(cycle) = seat.cycles.get(&master).filter(|c| c.seq == seq).cloned() else { return };
        let Some(effect) = seat.profile.modules.get(&master).and_then(|m| m.effect.clone()) else {
            self.stop_cycle(ship, master, None, true);
            return;
        };
        let program = Arc::clone(&cycle.program);
        // A mining cycle continues once its ore is committed (`mining_finished`).
        if program.at_end.contains(&Event::Mine) {
            self.extract_ore(ship, master, &cycle);
            return;
        }
        for member in &cycle.members {
            self.run_events(ship, *member, cycle.target, &program.at_end);
        }
        self.fire(ship, &cycle, &effect, &program.at_end);
        self.launch(ship, &cycle, &program.at_end);
        if program.does(Event::Salvage) && self.salvage(ship, &cycle, &effect) {
            self.stop_cycle(ship, master, None, true);
            return;
        }
        if let Some(refusal) = self.reach_out(ship, &cycle, &effect, &program.at_end) {
            self.stop_cycle(ship, master, Some(refusal), true);
            return;
        }
        self.burn(ship, &cycle.members);
        // It may have burnt out.
        if self.combat.seats.get(&ship).and_then(|seat| seat.cycles.get(&master)).is_none_or(|running| running.seq != seq) {
            return;
        }
        self.settle_overloads(ship, &cycle.members);
        self.continue_cycle(ship, master, cycle, &effect);
    }

    pub(super) fn continue_cycle(&mut self, ship: i64, master: u64, mut next: Cycle, effect: &ModuleEffect) {
        if !next.repeats() {
            self.stop_cycle(ship, master, None, true);
            return;
        }
        let ship_id = u64::try_from(ship).unwrap_or(0);
        let jumping = self.ships.get(&ship_id).is_some_and(|s| s.jumping);
        let online = self
            .combat
            .seats
            .get(&ship)
            .is_some_and(|s| next.members.iter().all(|m| s.profile.modules.get(m).is_some_and(|p| p.online)));
        let checked = if online {
            let target = (next.target, next.target_type);
            self.cycle_check(ship, &next.members, &next.program, effect, self.park.in_warp(ship), jumping, target, false)
        } else {
            Err(ActivationRefusal::Invalid)
        };
        match checked {
            Ok(()) => {
                next.started = next.ends();
                next.seq = self.combat.next_seq();
                let duration = ticks(effect.duration_ms);
                let retimed = !next.program.endless() && duration > 0 && duration != next.duration;
                if retimed {
                    next.duration = duration;
                    let program = Arc::clone(&next.program);
                    self.tell_effect(ship, &next, effect, &program, true, None);
                }
                self.start_cycle(ship, master, next, false);
            }
            // A warp or a jump ends the cycle without a message
            // (a jump changes the session, which clears the HUD itself).
            Err(ActivationRefusal::InWarp | ActivationRefusal::Jumping | ActivationRefusal::Invalid) => {
                self.stop_cycle(ship, master, None, true)
            }
            Err(refusal) => self.stop_cycle(ship, master, Some(refusal), true),
        }
    }
    /// Stop the cycle headed by `master`: its modifiers end, each member waits out
    /// its reactivation delay, and (`tell`) godma and the bubble hear of it, with
    /// `error` as the HUD's message.
    pub(super) fn stop_cycle(&mut self, ship: i64, master: u64, error: Option<ActivationRefusal>, tell: bool) {
        let now = self.now;
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        let Some(mut cycle) = seat.cycles.remove(&master) else { return };
        let effect = seat.profile.modules.get(&master).and_then(|m| m.effect.clone());
        if let Some(effect) = &effect {
            let delay = ticks(effect.reactivation_delay_ms);
            if effect.reactivation_delay_ms > 0.0 {
                for member in &cycle.members {
                    seat.slots.entry(*member).or_default().reactivate_at = Some(SimTime100ns(now.0.saturating_add(delay)));
                }
            }
        }
        // A worn-out crystal stops the cycle once; the empty slot refuses after.
        for member in &cycle.members {
            if let Some(slot) = seat.slots.get_mut(member) {
                slot.crystal_lost = None;
            }
        }
        self.read_gauges(ship);
        self.settle_overloads(ship, &cycle.members);
        self.release_target(&cycle);
        self.show_ewar(ship, &mut cycle, false);
        let program = Arc::clone(&cycle.program);
        if program.does(Event::Tractor) { self.release_tow(ship, &cycle); }
        if program.does(Event::WarpField) { self.refresh_field(ship); }
        if program.does(Event::Cloak) && tell { self.uncloak(ship); }
        let Some(effect) = effect else { return };
        if tell {
            let error = error.and_then(|r| activation_message(r).ok().flatten());
            self.tell_effect(ship, &cycle, &effect, &program, false, error);
        }
        self.wake_entity(ship);
        // A seat leaving (no word to its pilot) takes no new profile here.
        if tell && program.modifies_self() {
            self.request_profile(ship);
        }
    }
    /// Every running cycle of a ship stops; `tell` false when its pilot's session
    /// changes anyway (a jump, dock or logoff).
    pub(super) fn stop_all_cycles(&mut self, ship: i64, tell: bool) {
        let masters: Vec<u64> = self.combat.seats.get(&ship).map_or_else(Vec::new, |s| s.cycles.keys().copied().collect());
        for master in masters {
            self.stop_cycle(ship, master, None, tell);
        }
    }
    /// A ship entering warp: every cycle of an effect that is not warp-safe stops
    /// there and then, without a message.
    pub(super) fn stop_for_warp(&mut self, ship: i64) {
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let unsafe_cycles: Vec<u64> = seat
            .cycles
            .iter()
            .filter(|(_, cycle)| !cycle.program.policy.warp_safe)
            .map(|(master, _)| *master)
            .collect();
        for master in unsafe_cycles {
            self.stop_cycle(ship, master, None, true);
        }
    }
    /// Deactivate: the module's cycle ends with the cycle running now.
    /// A module that may not stop early still stops then, and the call says when
    /// (`EffectStillActive`).
    pub(super) fn deactivate(&mut self, ship_id: u64, module: u64, effect: &[u8]) -> Result<(), ActivationRefusal> {
        let ship = id(ship_id);
        let now = self.now;
        let seat = self.combat.seats.get_mut(&ship).ok_or(ActivationRefusal::Invalid)?;
        let Some(master) = seat.cycle_of(module) else { return Ok(()) };
        let effect_profile = seat.profile.modules.get(&master).and_then(|m| m.effect.as_ref()).ok_or(ActivationRefusal::Invalid)?;
        if &*effect_profile.name != effect {
            return Err(ActivationRefusal::Invalid);
        }
        let module_type = seat.profile.modules.get(&master).map_or(0, |m| m.type_id);
        let disallow = effect_profile.disallow_early_deactivation;
        let cycle = seat.cycles.get_mut(&master).ok_or(ActivationRefusal::Invalid)?;
        cycle.stopping = true;
        if cycle.program.endless() {
            self.stop_cycle(ship, master, None, true);
            return Ok(());
        }
        if disallow {
            return Err(ActivationRefusal::StillActive { module_type, left: (cycle.ends().0 - now.0).max(0), duration: cycle.duration });
        }
        Ok(())
    }
    /// One member's events of one end of a cycle: values of the ship itself or of
    /// its `target` change (remote repairs, transfers and
    /// neutralizers); the attributes they read are the member's own.
    fn run_events(&mut self, ship: i64, member: u64, target: Option<i64>, events: &[Event]) {
        let now = self.now;
        for event in events {
            if let Event::Drain { by } | Event::Leech { by } = *event {
                if let Some(target) = target && (matches!(event, Event::Drain { .. }) || self.fuller(target, ship)) {
                    self.drain(ship, member, target, by);
                }
                continue;
            }
            if let Event::Increment { env: EnvironmentItem::Target, attribute, by } | Event::Decrement { env: EnvironmentItem::Target, attribute, by } = *event {
                let sign = if matches!(event, Event::Increment { .. }) { 1.0 } else { -1.0 };
                let Some(value) = self.combat.seats.get(&ship).and_then(|s| s.profile.modules.get(&member)).and_then(|m| m.effect.as_ref()).map(|e| e.value(by)) else { return };
                let Some(target) = target else { continue };
                let Some(goal) = self.combat.seats.get_mut(&target) else { continue };
                match goal.adjust(u64::try_from(target).unwrap_or(0), attribute, sign * value, now) {
                    Ok(change) => self.attribute_changes(target, change),
                    Err(error) => eprintln!("space: ship {ship} module {member} event on {target} not applied: {error:#}"),
                }
                continue;
            }
            let ship_id = u64::try_from(ship).unwrap_or(0);
            let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
            let Some(module) = seat.profile.modules.get(&member) else { return };
            let value = |attribute| module.effect.as_ref().map_or(0.0, |e| e.value(attribute));
            let mut used = None;
            let (attribute, delta) = match *event {
                Event::Increment { env: EnvironmentItem::Ship, attribute, by } => (attribute, value(by)),
                Event::Decrement { env: EnvironmentItem::Ship, attribute, by } => (attribute, -value(by)),
                // Operand 53: the slot's charge gives its capacitorBonus
                // (67) and is used up, the capacitor clamped at capacity (root
                // answer C1).
                Event::PowerBoost => {
                    let bonus = module.charge.as_ref().map_or(0.0, |c| c.capacitor_bonus);
                    let flag = module.flag;
                    let slot = seat.slots.entry(member).or_default();
                    let Some(charge) = slot.charge else { continue };
                    let left = charge.quantity.saturating_sub(1);
                    slot.charge = (left > 0).then_some(LoadedCharge { quantity: left, ..charge });
                    used = Some((flag, charge, left));
                    (CHARGE_ATTRIBUTE, bonus)
                }
                // The weapon events are the shots' and missiles' own; other
                // environments belong to effects `runnable_now` refuses.
                _ => continue,
            };
            let changed = seat.adjust(ship_id, attribute, delta, now);
            if let Some((flag, charge, left)) = used {
                self.charge_used(ship, flag, charge, left);
            }
            match changed {
                Ok(change) => self.attribute_changes(ship, change),
                Err(error) => eprintln!("space: ship {ship} module {member} event not applied: {error:#}"),
            }
        }
    }
    /// Whether a ship's capacitor is the fuller of the two, for its size.
    fn fuller(&self, ship: i64, than: i64) -> bool {
        let level = |ball| self.combat.seats.get(&ball).map(|seat| seat.capacitor(self.now) / seat.profile.hull.capacitor_capacity);
        level(ship).zip(level(than)).is_some_and(|(a, b)| a > b)
    }
    /// An energy drain: the target's capacitor loses the module's amount, or all it
    /// has left, and the ship's own gains it.
    fn drain(&mut self, ship: i64, member: u64, target: i64, by: u32) {
        let now = self.now;
        let Some(amount) = self.combat.seats.get(&ship).and_then(|s| s.profile.modules.get(&member)).and_then(|m| m.effect.as_ref()).map(|e| e.value(by)) else { return };
        let Some(taken) = self.combat.seats.get(&target).map(|goal| goal.capacitor(now).min(amount)) else { return };
        for (ball, delta) in [(target, -taken), (ship, taken)] {
            let Some(seat) = self.combat.seats.get_mut(&ball) else { continue };
            match seat.adjust(u64::try_from(ball).unwrap_or(0), CHARGE_ATTRIBUTE, delta, now) {
                Ok(change) => self.attribute_changes(ball, change),
                Err(error) => eprintln!("space: ship {ship} energy drain on {target} not applied: {error:#}"),
            }
        }
    }
    /// The turret shot of a cycle (a bank as one shot): when `events` hold `Attack`, one chance from the
    /// master's numbers by Destiny's `GetAccuracy` and one roll, the damage the
    /// members' built-in or loaded damage times each member's `damageMultiplier` (the Attack
    /// operand's attribute) times the shot's quality, through the target's layers.
    /// Each member uses `chargeRate` charges, or wears its crystal. The
    /// shooter and a piloted target each get their combat-log line.
    fn fire(&mut self, ship: i64, cycle: &Cycle, effect: &ModuleEffect, events: &[Event]) {
        let Some(multiplier) = events.iter().find_map(|e| match e {
            Event::Attack { multiplier } => Some(*multiplier),
            _ => None,
        }) else {
            return;
        };
        let Some(target) = cycle.target else { return };
        let end = |b: &Ball| ShotEnd { position: b.position, velocity: b.velocity, radius: f64::from(b.radius) };
        let (Some(src), Some(dst)) = (self.park.ball(ship).map(end), self.park.ball(target).map(end)) else { return };
        let Some(signature) = self.combat.seats.get(&target).map(|s| s.profile.hull.signature_radius) else { return };
        let numbers = TurretNumbers {
            optimal: effect.range,
            falloff: effect.falloff,
            tracking: effect.tracking,
            optimal_signature_radius: effect.optimal_signature_radius,
            target_signature_radius: signature,
        };
        let chance = turret_chance(src, dst, numbers);
        let combat = &mut self.combat;
        let quality = turret_multiplier(chance, combat.rng.next_f64());
        let Some(seat) = combat.seats.get_mut(&ship) else { return };
        let unlimited = matches!(seat.owner, Owner::Entity { .. });
        let mut raw = [0.0; 4];
        let mut used = Vec::new();
        let mut worn = Vec::new();
        let mut crystal_broke = false;
        let mut weapon = 0;
        for member in &cycle.members {
            let Some(module) = seat.profile.modules.get(member) else { continue };
            if weapon == 0 {
                weapon = module.type_id;
            }
            let Some(member_effect) = module.effect.as_ref() else { continue };
            let factor = member_effect.value(multiplier);
            if let Some(damage) = member_effect.intrinsic_damage {
                for (sum, amount) in raw.iter_mut().zip(damage) {
                    *sum += amount * factor;
                }
                continue;
            }
            let slot = seat.slots.entry(*member).or_default();
            let Some(charge) = slot.charge else { continue };
            let Some(stats) = module.charge.as_ref().filter(|c| c.type_id == charge.type_id) else { continue };
            for (sum, damage) in raw.iter_mut().zip(stats.damage) {
                *sum += damage * factor;
            }
            if unlimited { continue; }
            match stats.crystal {
                Some(crystal) => {
                    if let Some(delta) = slot.wear_crystal(crystal, || combat.rng.next_f64()) {
                        worn.push(delta);
                        crystal_broke |= slot.crystal_lost.is_some();
                    }
                }
                None => {
                    let rate = if effect.charge_rate.is_finite() && effect.charge_rate >= 1.0 { effect.charge_rate as u64 } else { 1 };
                    let left = charge.quantity.saturating_sub(rate);
                    slot.charge = (left > 0).then_some(LoadedCharge { quantity: left, ..charge });
                    used.push((module.flag, charge, left));
                }
            }
        }
        for (flag, charge, left) in used {
            self.charge_used(ship, flag, charge, left);
        }
        for change in worn {
            self.attribute_changes(ship, Some(change));
        }
        if crystal_broke && let Ok(ship) = u64::try_from(ship) {
            self.checkpoints.mark(ship, true);
        }
        let grade = hit_grade(quality);
        let mut dealt = 0.0;
        if grade.is_some() {
            let shot = super::kills::Shot { by: ship, weapon };
            let hit = match self.concord_volley(ship, target, effect.duration_ms) {
                Some(share) => self.apply_share_damage(target, share, shot),
                None => self.apply_combat_damage(target, raw.map(|d| d * quality), shot),
            };
            match hit {
                Ok(damage) => {
                    dealt = damage;
                    if damage > 0.0 { self.note_entity_attacker(target, ship); }
                }
                Err(error) => eprintln!("space: ship {target} hit not applied: {error:#}"),
            }
        }
        let banked = cycle.members.len() > 1;
        let lines = [
            (self.pilot_character(ship), DamageSide::Shooter { weapon, target }),
            (self.pilot_character(target), DamageSide::Victim { source: ship }),
        ];
        for (character, side) in lines {
            let Some(character) = character else { continue };
            match damage_message_event(&DamageMessage { grade, banked, side, damage: dealt }, self.limits) {
                Ok(event) => self.hub.notify(&[character], &event),
                Err(error) => eprintln!("space: damage message for {character} not built: {error:#}"),
            }
        }
    }
    /// A slot's charge went from `charge` to `left`: godma's sublocation quantity.
    pub(super) fn charge_used(&mut self, ship: i64, flag: u32, charge: LoadedCharge, left: u64) {
        let Some(character) = self.pilot_character(ship) else { return };
        let ship_id = u64::try_from(ship).unwrap_or(0);
        self.checkpoints.mark(ship_id, false);
        let change = SublocationChange {
            flag,
            type_id: charge.type_id,
            old_quantity: charge.quantity as f64,
            new_quantity: left as f64,
            world_item: None,
        };
        match quantity_changes_event(character, ship_id, &[&change], self.now.0, self.limits) {
            Ok(Some(event)) => self.hub.notify(&[character], &event),
            Ok(None) => {}
            Err(error) => eprintln!("space: charge change for {character} not built: {error:#}"),
        }
    }
    /// The pilot flying a seat (its owner, observing or not).
    pub(super) fn pilot_character(&self, ship: i64) -> Option<u64> {
        match self.combat.seats.get(&ship)?.owner {
            Owner::Pilot { character, .. } => Some(character),
            Owner::Dummy | Owner::Entity { .. } => None,
        }
    }
    /// Queue a change of a pilot's own values for this wake-up's notification.
    pub(super) fn attribute_changes(&mut self, ship: i64, change: Option<crucysian_storage::dogma::DogmaAttributeDelta>) {
        let Some(change) = change else { return };
        let own = i64::try_from(change.item_id) == Ok(ship);
        if own && matches!(change.attribute_id, crate::dogma_service::SHIELD_CHARGE_ATTRIBUTE | crate::dogma_service::ARMOR_DAMAGE_ATTRIBUTE | crate::dogma_service::DAMAGE_ATTRIBUTE) {
            self.damaged.insert(ship);
        }
        if let Some(character) = self.pilot_character(ship) {
            if let Ok(ship) = u64::try_from(ship) { self.checkpoints.mark(ship, false); }
            self.attributes_out.entry(character).or_default().push(change);
        }
    }
    /// Godma (`OnGodmaShipEffect` per member) and the bubble
    /// (`OnSpecialFX` per member, when the effect has a guid) hear of a start or a
    /// stop.
    pub(super) fn tell_effect(
        &self,
        ship: i64,
        cycle: &Cycle,
        effect: &ModuleEffect,
        program: &EffectProgram,
        start: bool,
        error: Option<(&'static str, crucysian_protocol::exceptions::MessageParams)>,
    ) {
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let ship_id = u64::try_from(ship).unwrap_or(0);
        let repeat = i64::from(cycle.repeat);
        let entity = matches!(seat.owner, Owner::Entity { .. });
        if let Some(character) = self.pilot_character(ship) {
            for member in &cycle.members {
                let notice = ShipEffect {
                    module: *member,
                    effect: cycle.effect,
                    character,
                    ship: ship_id,
                    target: cycle.target,
                    at: self.now.0,
                    start_time: cycle.started.0,
                    start,
                    active: start,
                    cycle: (!program.endless()).then_some((effect.duration_ms, repeat)),
                    seed: cycle.seed,
                    error,
                };
                match ship_effect_event(&notice, self.limits) {
                    Ok(event) => self.hub.notify(&[character], &event),
                    Err(error) => eprintln!("space: OnGodmaShipEffect for {character} not built: {error:#}"),
                }
            }
        }
        // A cloak's effect is the ship's own fading (`cloak`).
        if program.does(Event::Cloak) { return; }
        let Some(guid) = program.policy.guid.as_ref() else { return };
        let actions: Vec<Action> = cycle
            .members
            .iter()
            .filter_map(|member| seat.profile.modules.get(member))
            .map(|module| {
                Action::ModuleFx(ModuleFx {
                    ship,
                    module: if entity { ship_id } else { module.item },
                    module_type: module.type_id,
                    target: cycle.target,
                    other_type: (!entity).then(|| seat.slots.get(&module.item).and_then(|s| s.charge).map(|c| c.type_id)).flatten(),
                    guid: guid.clone(),
                    offensive: program.policy.offensive,
                    start,
                    active: start,
                    duration_ms: effect.duration_ms,
                    repeat,
                    start_time: cycle.started.0,
                })
            })
            .collect();
        let pilots = self.pilots_seeing(ship);
        self.broadcast(&pilots, &actions);
    }
    /// Ask a worker for the seat's profile with what runs now. The
    /// version moves on at once, so a result for an older ask is dropped.
    pub(super) fn request_profile(&mut self, ship: i64) {
        let system_id = self.statics.system_id();
        let version = self.combat.next_seq();
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        if seat.dying { return; }
        let Owner::Pilot { account, character } = seat.owner else { return };
        seat.version = version;
        let job = ProfileJob {
            system_id,
            ship: u64::try_from(ship).unwrap_or(0),
            account,
            character,
            version: seat.version,
            active: seat.running(),
            incoming: seat.incoming.values().cloned().collect(),
            previous: seat.world.clone(),
        };
        seat.profile_wanted = !self.profiles.submit(job);
    }
    /// Profiles that could not be queued: asked again (once per Evolve).
    pub(super) fn retry_profiles(&mut self) {
        let wanted: Vec<i64> = self.combat.seats.iter().filter(|(_, s)| s.profile_wanted).map(|(b, _)| *b).collect();
        for ship in wanted {
            self.request_profile(ship);
        }
    }
    /// A worker's profile: taken only for the version asked last. Motion goes to
    /// Destiny and the bubble, changed values to the pilot's godma; a module no
    /// longer fitted or online stops; what storage says of each slot is adopted.
    pub(super) fn take_profile(&mut self, ship_id: u64, version: u64, update: ProfileUpdate) {
        let ship = id(ship_id);
        let now = self.now;
        let fitting = self.ships.get(&ship_id).and_then(|info| info.fitting.as_ref());
        let speed_scale = self.ships.get(&ship_id).map_or(1.0, |info| info.speed_scale);
        let refitted = fitting.is_some_and(|pause| pause.refitting);
        let capacitor = fitting.and_then(|pause| pause.capacitor);
        let Some(seat) = self.combat.seats.get_mut(&ship) else { return };
        if seat.dying || seat.version != version {
            return;
        }
        let before = seat.profile.motion;
        let after = update.profile.motion;
        let mut update = update;
        let changes = std::mem::take(&mut update.changes);
        let taken = seat.take_profile(ship_id, update, now, refitted).and_then(|mut deltas| {
            if let Some(capacitor) = capacitor {
                let delta = capacitor - seat.capacitor(now);
                deltas.retain(|change| change.attribute_id != crate::dogma_service::CHARGE_ATTRIBUTE);
                deltas.extend(seat.adjust(ship_id, crate::dogma_service::CHARGE_ATTRIBUTE, delta, now)?);
            }
            Ok(deltas)
        });
        let mut actions = Vec::new();
        if let (Some(before), Some(after)) = (before, after) {
            let speed = (after.max_velocity * speed_scale) as f32;
            if before.max_velocity.to_bits() != after.max_velocity.to_bits() && self.park.set_max_velocity(ship, speed).is_ok() {
                actions.push(Action::SetMaxSpeed { id: ship, speed });
            }
            if before.mass.to_bits() != after.mass.to_bits() && self.park.set_mass(ship, after.mass).is_ok() {
                actions.push(Action::SetBallMass { id: ship, mass: after.mass });
            }
        }
        let pilots = self.pilots_seeing(ship);
        self.broadcast(&pilots, &actions);
        for mut change in changes {
            if change.item_id == ship_id && change.attribute_id == crate::dogma_service::MAX_VELOCITY_ATTRIBUTE {
                change.old_value *= speed_scale;
                change.new_value *= speed_scale;
            }
            self.attribute_changes(ship, Some(change));
        }
        match taken {
            Ok(deltas) => deltas.into_iter().for_each(|d| self.attribute_changes(ship, Some(d))),
            Err(error) => {
                eprintln!("space: ship {ship} profile not taken: {error:#}");
                self.request_profile(ship);
                return;
            }
        }
        let Some(seat) = self.combat.seats.get(&ship) else { return };
        let gone: Vec<u64> = seat
            .cycles
            .iter()
            .filter(|(_, c)| c.members.iter().any(|m| seat.profile.modules.get(m).is_none_or(|p| !p.online)))
            .map(|(master, _)| *master)
            .collect();
        for master in gone {
            self.stop_cycle(ship, master, None, true);
        }
        self.cool_offline(ship);
        self.retime_cycles(ship);
        if refitted { self.resume_fitting_cycles(ship_id); }
        if let Some(seat) = self.combat.seats.get(&ship)
            && seat.profile_stale()
        {
            self.request_profile(ship);
        }
    }
    /// A grouping change in space: refused while a module it
    /// touches is running or loading (`check`); a revert after a failed commit is
    /// never refused. Returns whether the banks changed.
    pub(super) fn set_banks(&mut self, ship_id: u64, banks: WeaponBanks, affected: &[u64], check: bool) -> bool {
        let now = self.now;
        let Some(seat) = self.combat.seats.get_mut(&id(ship_id)) else { return false };
        if check && affected.iter().any(|m| seat.cycle_of(*m).is_some() || seat.slots.get(m).is_some_and(|s| s.reloading(now))) {
            return false;
        }
        seat.banks = banks;
        true
    }
}
