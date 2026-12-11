//! Module activation: what a module's slot and
//! a running cycle hold, why an activation is refused or a cycle stops, and the
//! repeat rule. The system task owns the order of events (`system/modules.rs`).
//!
//! The client's flow: a module button calls `GetDogmaLM().Activate(itemID,
//! effectName, target, repeat)` and `Deactivate(itemID, effectName)`
//! (00109:2031-2086); the server answers each start and stop with
//! `OnGodmaShipEffect` (00109:1263), whose `error` the HUD shows as
//! `eve.Message(*error)` (00300:1522-1534). A bank acts through its master (only
//! masters have buttons, 00300:946-950; a slave's effect is shown on its master's
//! button, 00300:1523-1528).
use super::profile::{CombatProfile, ModuleProfile};
use super::targeting::TargetName;
use crate::dogma_service::activation::EffectProgram;
use crucysian_simulation::{combat::WichmannHill, recharge::SimTime100ns};
use std::{collections::BTreeMap, sync::Arc};

/// A repeat count of 1000 or more never runs out: godma counts a repeat down only
/// below it (00109:1356-1357).
pub(crate) const REPEAT_FOREVER: u32 = 1000;
/// Simulation-clock units (100 ns) per millisecond (`const.MSEC`, 01750).
pub(crate) const TICKS_PER_MS: f64 = 10_000.0;

/// A charge in a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoadedCharge {
    /// The charge's item (a crystal's own row, which wears and may be destroyed).
    pub item: u64,
    pub type_id: u32,
    pub quantity: u64,
}
/// One fitted module's live state in its seat.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Slot {
    /// The charge in the slot now (the task's own use counts it down).
    pub charge: Option<LoadedCharge>,
    /// The charge storage last held for the slot. A profile read later replaces
    /// `charge` only when storage's changed (a load or unload), never because the
    /// task has used some since.
    pub stored: Option<LoadedCharge>,
    /// The simulation time a charge being loaded is ready.
    pub ready_at: Option<i64>,
    /// No new cycle before this time (`moduleReactivationDelay` after a stop).
    pub reactivate_at: Option<SimTime100ns>,
    /// A crystal's damage now (the task's own shots wear it).
    pub crystal_damage: f64,
    /// The crystal that wore out in this cycle: the cycle stops with
    /// `CrystalDestroyed`.
    pub crystal_lost: Option<u32>,
    /// The module's own damage, from heat.
    pub damage: f64,
}
impl Slot {
    pub(crate) fn wear_crystal(
        &mut self,
        crystal: super::profile::Crystal,
        roll: impl FnOnce() -> f64,
    ) -> Option<crucysian_storage::dogma::DogmaAttributeDelta> {
        let charge = self.charge?;
        if !crystal.wears || roll() >= crystal.chance {
            return None;
        }
        let old_value = self.crystal_damage;
        self.crystal_damage = (old_value + crystal.damage_per_shot).min(crystal.hp);
        if self.crystal_damage >= crystal.hp {
            self.charge = None;
            self.crystal_lost = Some(charge.type_id);
        }
        Some(crucysian_storage::dogma::DogmaAttributeDelta {
            item_id: charge.item,
            attribute_id: crate::dogma_service::DAMAGE_ATTRIBUTE,
            old_value,
            new_value: self.crystal_damage,
        })
    }

    /// Every fitted module's slot as a profile has it.
    pub(crate) fn stored(profile: &CombatProfile) -> BTreeMap<u64, Slot> {
        profile
            .modules
            .values()
            .map(|module| {
                let mut slot = Slot::default();
                slot.adopt(module, true);
                (module.item, slot)
            })
            .collect()
    }
    /// Take what storage says of the module (a profile read after a fitting
    /// change): its charge when storage's changed, and its load time.
    pub(crate) fn adopt(&mut self, module: &ModuleProfile, refitted: bool) {
        let stored = module.charge.as_ref().map(|c| LoadedCharge { item: c.item, type_id: c.type_id, quantity: c.quantity });
        let same_item = stored.zip(self.stored).is_some_and(|(next, old)| next.item == old.item);
        let damage = module.charge.as_ref().and_then(|c| c.crystal).map_or(0.0, |c| c.damage);
        if refitted || !same_item {
            if stored.is_some() || refitted || self.charge.is_some() { self.crystal_lost = None; }
            self.charge = stored;
            self.crystal_damage = damage;
        } else if let Some(next) = stored {
            // An older checkpoint can finish after additional shots. Only a
            // fitting handoff may increase a live stack of the same identity.
            self.charge = self.charge.map(|charge| LoadedCharge { quantity: charge.quantity.min(next.quantity), ..charge });
            self.crystal_damage = self.crystal_damage.max(damage);
        }
        if refitted {
            self.damage = module.heat.damage;
        }
        self.stored = stored;
        self.ready_at = module.ready_at;
    }
    pub(crate) fn reloading(&self, now: SimTime100ns) -> bool {
        self.ready_at.is_some_and(|ready| ready > now.0)
    }
}
/// A running cycle of one module or one bank.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cycle {
    /// The module's own effect (what godma is told of).
    pub effect: u32,
    /// What each cycle runs: the effect's program, or a launcher's loaded missile's
    /// (`useMissiles`: the charge decides, 00877:1204-1214).
    pub program: Arc<EffectProgram>,
    /// The master first, then its slaves in slot order.
    pub members: Vec<u64>,
    pub target: Option<i64>,
    /// The target's type, for the message when it is gone.
    pub target_type: u32,
    /// This cycle's start and length.
    pub started: SimTime100ns,
    pub duration: i64,
    /// Cycles still to run after this one (`REPEAT_FOREVER`: no end).
    pub repeat: u32,
    /// Deactivated: ends with this cycle.
    pub stopping: bool,
    pub seq: u64,
    /// A chanced effect's generator (ECM): seeded at activation with the
    /// `randomSeed` godma is sent, then drawn as godma's repeater draws it.
    pub seed: Option<(i64, i64, i64)>,
    pub rng: Option<WichmannHill>,
    /// The target's pilot has been shown the effect (`SystemTask::show_ewar`).
    pub shown: bool,
}
impl Cycle {
    /// The cycle's end.
    pub(crate) fn ends(&self) -> SimTime100ns {
        SimTime100ns(self.started.0.saturating_add(self.duration))
    }
    /// Whether another cycle follows this one; counts one down.
    pub(crate) fn repeats(&mut self) -> bool {
        if self.stopping || self.repeat == 0 {
            return false;
        }
        if self.repeat < REPEAT_FOREVER {
            self.repeat -= 1;
        }
        true
    }
}

/// Why an activation is refused or a cycle stops. Each maps to one message of the
/// client's table (`errors.rs`); module and target names are type IDs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ActivationRefusal {
    /// A call no client UI makes (not a module of this ship, another effect name).
    Invalid,
    NotOnline { module_type: u32 },
    /// A bank with an offline member.
    BankOffline,
    Reloading { module_type: u32 },
    AlreadyActive { module_type: u32 },
    NotActivatible { module_type: u32 },
    /// Still recovering for `delay` (100 ns units).
    Delayed { module_type: u32, delay: i64 },
    InWarp,
    Jumping,
    NoCharges { module_type: u32 },
    CargoFull { unit_volume: f64, free_volume: f64 },
    NotEnoughEnergy { module_type: u32, need: f64, got: f64 },
    /// Deactivated mid-cycle where that is not allowed: it ends after `left` (the
    /// cycle being `duration`; both 100 ns units, as the client divides by MSEC,
    /// 00877:1253-1259).
    StillActive { module_type: u32, left: i64, duration: i64 },
    /// A targeted effect with no target in view at activation.
    TargetNotPresent,
    /// The target left during the cycles.
    TargetGone { module_type: u32, target_type: u32 },
    TargetNotLocked { module_type: u32, target: TargetName },
    /// The target's surface is beyond `reach` metres (range plus falloff).
    TargetTooFar { module_type: u32, target: TargetName, reach: f64 },
    /// A body with no seat (a station, gate or celestial).
    CannotActivateOn { module_type: u32, target_type: u32 },
    /// The cycle's crystal wore out.
    CrystalDestroyed { module_type: u32, crystal_type: u32 },
    /// One of the client's messages that take no parameters.
    Refused(&'static str),
    /// The ship cannot cloak with this module running.
    CloakModuleActive { module_type: u32 },
    /// Something of this type is within `distance` metres of a cloak.
    CloakProximity { distance: f64, other: u32 },
    /// A station or stargate is within a smartbomb's range.
    Interference { module_type: u32, distance: f64 },
    /// A smartbomb hit a cloaked ship.
    CloakHit { module_type: u32 },
    /// Overloading this takes the Thermodynamics skill at this level.
    Thermodynamics { level: u8 },
    /// One of the client's messages that name only the module.
    Module { key: &'static str, module_type: u32 },
    /// Not enough repair paste for this and the repairs under way.
    NoPaste { type_id: u32 },
    /// A container the tractor beam may not take.
    CannotTow { key: &'static str, module_type: u32 },
}

/// The repeat count a cycle starts with: what the client asked, or none for an
/// effect that may not repeat (`disallowAutoRepeat`; the client sends 0 for it
/// too, 00877:802-806).
pub(crate) fn repeat_count(asked: i64, disallow_auto_repeat: bool) -> u32 {
    if disallow_auto_repeat {
        return 0;
    }
    u32::try_from(asked.clamp(0, i64::from(REPEAT_FOREVER))).unwrap_or(0)
}
/// A duration in milliseconds as simulation-clock units (at least one).
pub(crate) fn ticks(ms: f64) -> i64 {
    if ms.is_finite() && ms > 0.0 { ((ms * TICKS_PER_MS).ceil() as i64).max(1) } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_counts_down_below_a_thousand_and_never_from_it() {
        let program = EffectProgram {
            effect: 4,
            name: b"shieldBoosting".as_slice().into(),
            policy: Default::default(),
            modifiers: Arc::new([]),
            at_start: Vec::new(),
            at_end: Vec::new(),
        };
        let mut cycle = Cycle {
            effect: 4,
            program: Arc::new(program),
            members: vec![1],
            target: None,
            target_type: 0,
            started: SimTime100ns(0),
            duration: 10,
            repeat: repeat_count(2, false),
            stopping: false,
            seq: 1,
            seed: None,
            rng: None,
            shown: false,
        };
        // Repeat 2: three cycles in all (the first, then two more).
        assert!(cycle.repeats() && cycle.repeats() && !cycle.repeats());
        cycle.repeat = repeat_count(1000, false);
        assert!((0..5000).all(|_| cycle.repeats()));
        cycle.stopping = true;
        assert!(!cycle.repeats());
        assert_eq!(repeat_count(1000, true), 0);
        assert_eq!(repeat_count(-3, false), 0);
        assert_eq!(cycle.ends(), SimTime100ns(10));
    }
}
