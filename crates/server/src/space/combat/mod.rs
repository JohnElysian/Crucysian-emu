//! Combat state of one solar system: every combatant's seat, owned
//! by the system task alone. Profiles are evaluated numbers built on a dogma worker
//! (0.3); the task only does arithmetic on them, so nothing here runs SQL, file I/O
//! or dogma.
//!
//! Charged attributes follow the client's own curve: capacitor `charge` (18) and
//! `shieldCharge` (264) are the only charged ship attributes (`chargeRechargeTimeID`,
//! cache 800004; godma `InitializeData`, 00109:1499-1531) and recharge as
//! `crucysian_simulation::recharge` evaluates them (00109:1709-1715, 2019-2029).
//! Armor and hull damage (266, 3) do not recharge.
pub(crate) mod activation;
pub(crate) mod errors;
pub(crate) mod godma_wire;
pub(crate) mod heat;
pub(crate) mod profile;
pub(crate) mod targeting;

use super::wire::ShipDamage;
use crate::dogma_service::{
    ARMOR_DAMAGE_ATTRIBUTE, CHARGE_ATTRIBUTE, DAMAGE_ATTRIBUTE, DogmaWorld, SHIELD_CHARGE_ATTRIBUTE,
    activation::{EffectProgram, Event},
};
use crate::fitting::banks::WeaponBanks;
use activation::{Cycle, Slot};
use heat::Heat;
use anyhow::{Result, anyhow, bail};
use crucysian_simulation::{
    combat::{Applied, CombatRng, Damage, Layers, apply_layers},
    recharge::{ChargedSample, RechargeParameters, SimTime100ns},
};
use crucysian_storage::dogma::DogmaAttributeDelta;
pub(crate) use profile::{CombatProfile, HullProfile, Incoming, ProfileUpdate};
use std::{
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap},
    sync::Arc,
};
use targeting::Lock;

/// Who sits in a seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A pilot's ship or capsule.
    Pilot { account: u64, character: u64 },
    /// A GM dummy target: a hull with no pilot and no modules.
    Dummy,
    /// Entity corporations and factions own NPCs, never player sessions.
    Entity { corporation: u64 },
}

impl Owner {
    pub(crate) fn account(self) -> Option<u64> {
        match self {
            Self::Pilot { account, .. } => Some(account),
            Self::Dummy | Self::Entity { .. } => None,
        }
    }
}

/// A seat's state as it moves between systems or into storage: the profile and the
/// current values, settled at one simulation time.
#[derive(Clone)]
pub(crate) struct SeatEntry {
    pub profile: Arc<CombatProfile>,
    /// The evaluated world `profile` was read from (pilots only).
    pub world: Option<Arc<DogmaWorld>>,
    pub capacitor: f64,
    pub shield: f64,
    pub armor_damage: f64,
    pub hull_damage: f64,
    /// Each fitted module's charge and timers (`Slot::stored`).
    pub slots: BTreeMap<u64, Slot>,
    /// The hull's weapon banks.
    pub banks: WeaponBanks,
    pub heat: Heat,
}
impl SeatEntry {
    /// A seat at full capacitor and shield with no damage, its slots as the
    /// profile has them.
    pub(crate) fn whole(profile: Arc<CombatProfile>) -> Self {
        let hull = &profile.hull;
        Self {
            capacitor: hull.capacitor_capacity,
            shield: hull.shield_capacity,
            armor_damage: 0.0,
            hull_damage: 0.0,
            slots: Slot::stored(&profile),
            banks: WeaponBanks::default(),
            heat: Heat::default(),
            world: None,
            profile,
        }
    }
}

/// One combatant.
pub(crate) struct Seat {
    pub owner: Owner,
    pub profile: Arc<CombatProfile>,
    capacitor: ChargedSample,
    shield: ChargedSample,
    armor_damage: f64,
    hull_damage: f64,
    /// `/god`: takes no damage.
    pub god: bool,
    pub dying: bool,
    /// Targets by ball: locking or locked.
    pub locks: BTreeMap<i64, Lock>,
    /// Ships locking or locked onto this one.
    pub lockers: BTreeSet<i64>,
    /// The world `profile` was read from, and the version of the profile wanted
    /// now: a worker's result is taken only for the version it was asked for
    ///.
    pub world: Option<Arc<DogmaWorld>>,
    pub version: u64,
    /// A profile is wanted but could not be queued yet (retried each Evolve).
    pub profile_wanted: bool,
    /// Each fitted module's charge and timers.
    pub slots: BTreeMap<u64, Slot>,
    /// Running modules by the master of their bank (a module alone heads its own).
    pub cycles: BTreeMap<u64, Cycle>,
    pub banks: WeaponBanks,
    pub heat: Heat,
    /// Other ships' modules whose effects land on this ship now, by module: what
    /// its profile must include.
    pub incoming: BTreeMap<u64, Incoming>,
    /// The ECM modules whose cycle has this ship jammed now (ECM).
    pub jammers: BTreeSet<u64>,
    /// The live warp-disrupting modules and the ball each effect comes from.
    pub scramblers: BTreeMap<u64, i64>,
}
fn sample(value: f64, capacity: f64, recharge_ms: f64, now: SimTime100ns) -> Result<ChargedSample> {
    let parameters = RechargeParameters::new(capacity, recharge_ms)
        .map_err(|error| anyhow!("charged attribute parameters: {error}"))?;
    ChargedSample::new(value.clamp(0.0, capacity), now, parameters)
        .map_err(|error| anyhow!("charged attribute sample: {error}"))
}
impl Seat {
    pub(crate) fn new(owner: Owner, entry: SeatEntry, now: SimTime100ns) -> Result<Self> {
        let hull = &entry.profile.hull;
        Ok(Self {
            owner,
            capacitor: sample(entry.capacitor, hull.capacitor_capacity, hull.capacitor_recharge_ms, now)?,
            shield: sample(entry.shield, hull.shield_capacity, hull.shield_recharge_ms, now)?,
            armor_damage: entry.armor_damage.clamp(0.0, hull.armor_hp),
            hull_damage: entry.hull_damage.clamp(0.0, hull.hull_hp),
            profile: entry.profile,
            god: false,
            dying: false,
            locks: BTreeMap::new(),
            lockers: BTreeSet::new(),
            world: entry.world,
            version: 0,
            profile_wanted: false,
            slots: entry.slots,
            cycles: BTreeMap::new(),
            banks: entry.banks,
            heat: entry.heat,
            incoming: BTreeMap::new(),
            jammers: BTreeSet::new(),
            scramblers: BTreeMap::new(),
        })
    }
    /// The other ships' modules whose effects the profile must include, in order.
    pub(crate) fn incoming_modules(&self) -> Vec<u64> {
        self.incoming.keys().copied().collect()
    }
    /// Whether the profile in use lags what runs on and against the ship.
    pub(crate) fn profile_stale(&self) -> bool {
        self.profile.active != self.running() || self.profile.incoming != self.incoming_modules()
    }
    /// The `(module, effect)` pairs running now, overloads included, in order: what the profile must
    /// include.
    pub(crate) fn running(&self) -> Vec<(u64, u32)> {
        let mut running: Vec<(u64, u32)> =
            self.cycles.values().flat_map(|c| c.members.iter().map(move |m| (*m, c.program.effect))).collect();
        running.extend(self.heat.overloaded.iter().filter_map(|m| Some((*m, self.profile.modules.get(m)?.heat.overload?.effect))));
        running.sort_unstable();
        running
    }
    /// The cycle a module runs in, by its master.
    pub(crate) fn cycle_of(&self, module: u64) -> Option<u64> {
        self.cycles.iter().find(|(_, c)| c.members.contains(&module)).map(|(master, _)| *master)
    }
    /// Change one of the seat's own values by `delta` at `now`, clamped to its
    /// range: capacitor `charge` and `shieldCharge` to `[0, capacity]` (the sample
    /// restarts at `now`, as godma takes a new one from every change,
    /// 00109:2422-2443), `armorDamage` and hull `damage` to `[0, hit points]`.
    /// Returns the change godma is told, None when nothing changed.
    pub(crate) fn adjust(&mut self, item: u64, attribute: u32, delta: f64, now: SimTime100ns) -> Result<Option<DogmaAttributeDelta>> {
        if self.dying {
            return Ok(None);
        }
        let hull = &self.profile.hull;
        let (old_value, new_value) = match attribute {
            CHARGE_ATTRIBUTE => {
                let old = self.capacitor(now);
                let new = (old + delta).clamp(0.0, hull.capacitor_capacity);
                self.capacitor = sample(new, hull.capacitor_capacity, hull.capacitor_recharge_ms, now)?;
                (old, new)
            }
            SHIELD_CHARGE_ATTRIBUTE => {
                let old = self.shield(now);
                let new = (old + delta).clamp(0.0, hull.shield_capacity);
                self.shield = sample(new, hull.shield_capacity, hull.shield_recharge_ms, now)?;
                (old, new)
            }
            ARMOR_DAMAGE_ATTRIBUTE => {
                let old = self.armor_damage;
                self.armor_damage = (old + delta).clamp(0.0, hull.armor_hp);
                (old, self.armor_damage)
            }
            DAMAGE_ATTRIBUTE => {
                let old = self.hull_damage;
                self.hull_damage = (old + delta).clamp(0.0, hull.hull_hp);
                (old, self.hull_damage)
            }
            _ => bail!("attribute {attribute} is not a seat value"),
        };
        Ok((old_value.to_bits() != new_value.to_bits())
            .then_some(DogmaAttributeDelta { item_id: item, attribute_id: attribute, old_value, new_value }))
    }
    /// Take a new profile: the charged values keep their level at `now` within the
    /// new capacities, the damage within the new hit points. Returns the capacitor
    /// and shield changes a lower capacity caused.
    pub(crate) fn take_profile(&mut self, item: u64, update: ProfileUpdate, now: SimTime100ns, refitted: bool) -> Result<Vec<DogmaAttributeDelta>> {
        let (capacitor, shield) = (self.capacitor(now), self.shield(now));
        let hull = &update.profile.hull;
        let next_capacitor = sample(capacitor, hull.capacitor_capacity, hull.capacitor_recharge_ms, now)?;
        let next_shield = sample(shield, hull.shield_capacity, hull.shield_recharge_ms, now)?;
        self.capacitor = next_capacitor;
        self.shield = next_shield;
        self.armor_damage = self.armor_damage.min(hull.armor_hp);
        self.hull_damage = self.hull_damage.min(hull.hull_hp);
        let mut deltas = Vec::new();
        for (attribute_id, old_value, new_value) in
            [(CHARGE_ATTRIBUTE, capacitor, self.capacitor(now)), (SHIELD_CHARGE_ATTRIBUTE, shield, self.shield(now))]
        {
            if old_value.to_bits() != new_value.to_bits() {
                deltas.push(DogmaAttributeDelta { item_id: item, attribute_id, old_value, new_value });
            }
        }
        for module in update.profile.modules.values() {
            let slot = self.slots.entry(module.item).or_default();
            slot.adopt(module, refitted);
        }
        self.slots.retain(|item, _| update.profile.modules.contains_key(item));
        self.profile = update.profile;
        self.world = Some(update.world);
        Ok(deltas)
    }
    /// The targets locked now, in ID order (GetTargets, AddTarget's `targetList`).
    pub(crate) fn locked(&self) -> Vec<i64> {
        self.locks.iter().filter(|(_, l)| matches!(l, Lock::Locked)).map(|(t, _)| *t).collect()
    }
    pub(crate) fn capacitor(&self, now: SimTime100ns) -> f64 {
        self.capacitor.value_at(now).unwrap_or(0.0)
    }
    pub(crate) fn shield(&self, now: SimTime100ns) -> f64 {
        self.shield.value_at(now).unwrap_or(0.0)
    }
    /// The seat settled at `now`, to carry it to another system or to storage.
    pub(crate) fn entry(&self, now: SimTime100ns) -> SeatEntry {
        SeatEntry {
            profile: Arc::clone(&self.profile),
            world: self.world.clone(),
            capacitor: self.capacitor(now),
            shield: self.shield(now),
            armor_damage: self.armor_damage,
            hull_damage: self.hull_damage,
            slots: self.slots.clone(),
            banks: self.banks.clone(),
            heat: self.heat.carried(),
        }
    }

    pub(crate) fn checkpoint(&self, now: SimTime100ns) -> crucysian_storage::combat_checkpoint::CombatState {
        use crucysian_storage::combat_checkpoint::{ChargeUse, CombatState, ModuleWear, SlotUse};
        let slots = self.slots.iter().filter_map(|(module, slot)| {
            let stored = slot.stored?;
            let module = self.profile.modules.get(module)?;
            let remaining = slot.charge.map_or(0, |charge| charge.quantity);
            let value = if module.charge.as_ref()?.crystal.is_some() {
                if slot.crystal_damage <= 0.0 { return None; }
                ChargeUse::Crystal { damage: slot.crystal_damage, worn_out: remaining == 0 }
            } else {
                if remaining >= stored.quantity { return None; }
                ChargeUse::Ammunition { remaining }
            };
            Some(SlotUse { item: stored.item, flag: module.flag, value })
        }).collect();
        let modules = self.slots.iter()
            .filter(|(module, slot)| self.profile.modules.get(module).is_some_and(|profile| profile.heat.damage != slot.damage))
            .map(|(module, slot)| ModuleWear { module: *module, damage: slot.damage })
            .collect();
        CombatState {
            capacitor: self.capacitor(now), shield: self.shield(now), armor_damage: self.armor_damage,
            hull_damage: self.hull_damage, slots, modules,
        }
    }
    /// The damage tuple michelle reads (00318:808-830): shield fraction now with its
    /// recharge time, armor and structure fractions. A layer with no hit points
    /// shows whole.
    pub(crate) fn damage_state(&self, now: SimTime100ns) -> ShipDamage {
        let hull = &self.profile.hull;
        let fraction = |left: f64, of: f64| if of > 0.0 { (left / of).clamp(0.0, 1.0) } else { 1.0 };
        ShipDamage {
            shield: fraction(self.shield(now), hull.shield_capacity),
            shield_recharge_ms: hull.shield_recharge_ms,
            armor: fraction(hull.armor_hp - self.armor_damage, hull.armor_hp),
            hull: fraction(hull.hull_hp - self.hull_damage, hull.hull_hp),
        }
    }
    /// A hit of `raw` damage: shield, then armor, then hull, each through
    /// its resonances (`apply_layers`). A `/god` seat takes nothing. Returns what
    /// each layer lost and the changes godma is told (`shieldCharge` 264,
    /// `armorDamage` 266, `damage` 3).
    pub(crate) fn hit(&mut self, item: u64, raw: Damage, now: SimTime100ns) -> Result<(Applied, Vec<DogmaAttributeDelta>)> {
        if self.god || self.dying {
            return Ok((Applied::default(), Vec::new()));
        }
        let hull = &self.profile.hull;
        let layers = Layers {
            shield: self.shield(now),
            armor: hull.armor_hp - self.armor_damage,
            hull: hull.hull_hp - self.hull_damage,
            shield_resonance: hull.shield_resonance,
            armor_resonance: hull.armor_resonance,
            hull_resonance: hull.hull_resonance,
        };
        let applied = apply_layers(&layers, raw);
        self.take_damage(item, applied, now)
    }
    /// A hit that takes `share` of the ship's whole shield, armor and hull, whatever
    /// its resistances.
    pub(crate) fn hit_share(&mut self, item: u64, share: f64, now: SimTime100ns) -> Result<(Applied, Vec<DogmaAttributeDelta>)> {
        if self.god || self.dying {
            return Ok((Applied::default(), Vec::new()));
        }
        let hull = &self.profile.hull;
        let mut left = (hull.shield_capacity + hull.armor_hp + hull.hull_hp) * share;
        let mut take = |has: f64| {
            let taken = has.clamp(0.0, left);
            left -= taken;
            taken
        };
        let applied = Applied {
            shield: take(self.shield(now)),
            armor: take(hull.armor_hp - self.armor_damage),
            hull: take(hull.hull_hp - self.hull_damage),
        };
        self.take_damage(item, applied, now)
    }
    fn take_damage(&mut self, item: u64, applied: Applied, now: SimTime100ns) -> Result<(Applied, Vec<DogmaAttributeDelta>)> {
        let mut deltas = Vec::new();
        for (attribute, delta) in
            [(SHIELD_CHARGE_ATTRIBUTE, -applied.shield), (ARMOR_DAMAGE_ATTRIBUTE, applied.armor), (DAMAGE_ATTRIBUTE, applied.hull)]
        {
            if delta != 0.0 {
                deltas.extend(self.adjust(item, attribute, delta, now)?);
            }
        }
        Ok((applied, deltas))
    }
    /// Whether a repair by `program` would mend any of the ship's damage.
    pub(crate) fn can_repair(&self, program: &EffectProgram, now: SimTime100ns) -> bool {
        program.events().any(|event| match *event {
            Event::Increment { attribute: SHIELD_CHARGE_ATTRIBUTE, .. } => self.shield(now) < self.profile.hull.shield_capacity,
            Event::Decrement { attribute: ARMOR_DAMAGE_ATTRIBUTE, .. } => self.armor_damage > 0.0,
            _ => false,
        })
    }
    /// Whether heat has used a module up.
    pub(crate) fn burnt_out(&self, module: u64) -> bool {
        let hp = self.profile.modules.get(&module).map_or(0.0, |m| m.heat.hp);
        hp > 0.0 && self.slots.get(&module).is_some_and(|slot| slot.damage >= hp)
    }
    pub(crate) fn destroyed(&self) -> bool {
        self.profile.hull.hull_hp > 0.0 && self.hull_damage >= self.profile.hull.hull_hp
    }
    /// `/heal`: full capacitor, shield, armor and hull. Returns the attribute changes
    /// the pilot's godma is told (each charged sample restarts at `now`, as godma
    /// takes a new sample from every `charge`/`shieldCharge` change, 00109:2422-2443).
    pub(crate) fn heal(&mut self, item: u64, now: SimTime100ns) -> Result<Vec<DogmaAttributeDelta>> {
        let hull = &self.profile.hull;
        let deltas = [
            (CHARGE_ATTRIBUTE, self.capacitor(now), hull.capacitor_capacity),
            (SHIELD_CHARGE_ATTRIBUTE, self.shield(now), hull.shield_capacity),
            (ARMOR_DAMAGE_ATTRIBUTE, self.armor_damage, 0.0),
            (DAMAGE_ATTRIBUTE, self.hull_damage, 0.0),
        ]
        .into_iter()
        .map(|(attribute_id, old_value, new_value)| DogmaAttributeDelta { item_id: item, attribute_id, old_value, new_value })
        .collect();
        self.capacitor = sample(hull.capacitor_capacity, hull.capacitor_capacity, hull.capacitor_recharge_ms, now)?;
        self.shield = sample(hull.shield_capacity, hull.shield_capacity, hull.shield_recharge_ms, now)?;
        self.armor_damage = 0.0;
        self.hull_damage = 0.0;
        Ok(deltas)
    }
}

/// What a due timer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timer {
    Entity { ball: i64, seq: u64 },
    Aggression { character: u64, at: i64 },
    Concord { character: u64, seq: u64 },
    /// A faction's ships are to warn, or to land on, the pilot they hunt.
    Hunt { character: u64, seq: u64 },
    /// Customs are to ask a ship to wait, or to search it.
    Customs { ship: u64, seq: u64 },
    Wave { character: u64, seq: u64 },
    /// `ship`'s lock on `target` completes; `seq` names that lock attempt.
    Lock { ship: i64, target: i64, seq: u64 },
    /// The cycle of the bank headed by `master` on `ship` ends; `seq` names it.
    Cycle { ship: i64, master: u64, seq: u64 },
    /// The repair of a module is done.
    Repair { ship: i64, module: u64, seq: u64 },
    /// A burnt-out module is to go offline, unless it has.
    BurntOut { ship: i64, module: u64 },
    /// The container standing as `ball` reaches its expiry, or its retirement is
    /// tried again; `seq` names that timer.
    ContainerExpiry { ball: i64, seq: u64 },
}
/// A timer on the system's simulation clock. Timers run in `(at, seq)` order:
/// equal times in the order they were set.
struct Due {
    at: SimTime100ns,
    seq: u64,
    what: Timer,
}
impl PartialEq for Due {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Due {}
impl PartialOrd for Due {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Due {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

/// Every seat of one system, by ball ID, its timers and the system's dice.
pub(crate) struct Combat {
    pub seats: HashMap<i64, Seat>,
    pub rng: CombatRng,
    timers: BinaryHeap<Reverse<Due>>,
    next_seq: u64,
}
impl Combat {
    pub(crate) fn new(seed: u64) -> Self {
        Self { seats: HashMap::new(), rng: CombatRng::new(seed), timers: BinaryHeap::new(), next_seq: 0 }
    }
    /// A fresh sequence number (timers, lock attempts).
    pub(crate) fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }
    /// Run `what` at `at`.
    pub(crate) fn schedule(&mut self, at: SimTime100ns, seq: u64, what: Timer) {
        self.timers.push(Reverse(Due { at, seq, what }));
    }
    /// When the next timer is due.
    pub(crate) fn next_due(&self) -> Option<SimTime100ns> {
        self.timers.peek().map(|Reverse(due)| due.at)
    }
    /// The earliest timer due by `now`, if any.
    pub(crate) fn pop_due(&mut self, now: SimTime100ns) -> Option<Timer> {
        if self.next_due()? > now {
            return None;
        }
        self.timers.pop().map(|Reverse(due)| due.what)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hull() -> HullProfile {
        HullProfile {
            shield_capacity: 400.0,
            shield_recharge_ms: 625_000.0,
            armor_hp: 300.0,
            hull_hp: 350.0,
            capacitor_capacity: 250.0,
            capacitor_recharge_ms: 125_000.0,
            shield_resonance: [1.0, 0.5, 0.6, 0.8],
            armor_resonance: [0.4, 0.9, 0.75, 0.65],
            hull_resonance: [1.0; 4],
            signature_radius: 35.0,
            scan_resolution: 660.0,
            max_target_range: 22_500.0,
            max_locked_targets: 4.0,
            cargo_capacity: 100.0,
            ore_hold_capacity: 0.0,
            sensor_strength: [0.0, 0.0, 0.0, 12.0],
        }
    }
    pub(crate) fn profile() -> Arc<CombatProfile> {
        Arc::new(CombatProfile { character_max_locked_targets: 7.0, ..CombatProfile::unpiloted(hull()) })
    }

    #[test]
    fn damage_tuple_and_heal() {
        let now = SimTime100ns(1_000_000);
        let entry = SeatEntry { capacitor: 50.0, shield: 100.0, armor_damage: 150.0, hull_damage: 35.0, ..SeatEntry::whole(profile()) };
        let mut seat = Seat::new(Owner::Pilot { account: 1, character: 1 }, entry, now).unwrap();
        let state = seat.damage_state(now);
        assert_eq!((state.shield, state.armor, state.hull), (0.25, 0.5, 0.9));
        assert_eq!(state.shield_recharge_ms, 625_000.0);
        let deltas = seat.heal(7, now).unwrap();
        let changed: Vec<_> = deltas.iter().map(|d| (d.attribute_id, d.old_value, d.new_value)).collect();
        assert_eq!(changed, [(18, 50.0, 250.0), (264, 100.0, 400.0), (266, 150.0, 0.0), (3, 35.0, 0.0)]);
        let state = seat.damage_state(now);
        assert_eq!((state.shield, state.armor, state.hull), (1.0, 1.0, 1.0));
        // Carried to another system, the values travel unchanged.
        let carried = seat.entry(now);
        assert_eq!((carried.capacitor, carried.shield, carried.armor_damage), (250.0, 400.0, 0.0));
    }

    #[test]
    fn timers_run_in_time_then_sequence_order() {
        let mut combat = Combat::new(1);
        let lock = |seq| Timer::Lock { ship: 1, target: 2, seq };
        let (a, b, c) = (combat.next_seq(), combat.next_seq(), combat.next_seq());
        combat.schedule(SimTime100ns(30), c, lock(c));
        combat.schedule(SimTime100ns(20), b, lock(b));
        combat.schedule(SimTime100ns(20), a, lock(a));
        assert_eq!(combat.next_due(), Some(SimTime100ns(20)));
        assert_eq!(combat.pop_due(SimTime100ns(19)), None);
        assert_eq!(combat.pop_due(SimTime100ns(25)), Some(lock(a)));
        assert_eq!(combat.pop_due(SimTime100ns(25)), Some(lock(b)));
        assert_eq!(combat.pop_due(SimTime100ns(25)), None);
        assert_eq!(combat.pop_due(SimTime100ns(30)), Some(lock(c)));
    }
}
