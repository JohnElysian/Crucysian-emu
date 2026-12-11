//! Charges: loading ammunition, crystals and scripts into modules and
//! taking them out, docked and in space. Loaded ammunition is a DB-less
//! sublocation to the client, keyed `(shipID, flagID, typeID)` with a `quantity`
//! (00260:124-134, 01035:9-41); crystals and scripts are real items in the slot
//! (`GetChargeNonDB`, 00612:205-214; groups by name, 00682:581-587). A weapon bank
//! loads as one.
use super::{FitRefusal, Plan, Planner, UnfitTarget, banks, notice_event, plan};
use crate::{
    dogma_service::{DogmaWorld, FittingChange, PreparedDockedDogma, SublocationChange},
    outbound::SelectedEvent,
};
use anyhow::{Context, Result};
use crucysian_domain::flags;
use crucysian_protocol::Limits;
use crucysian_storage::fitting::{FitStep, FittingCommit, UnfitPlace};
use std::{collections::BTreeMap, sync::Arc};

/// chargeGroup1-5 (604, 605, 606, 609, 610): the server reads all five present in
/// the data (the client's own menu reads 1-4, 00803:5445).
pub(crate) const CHARGE_GROUPS: [u32; 5] = [604, 605, 606, 609, 610];
/// chargeSize 128 (the client filters by it, 00877:335-348).
const CHARGE_SIZE: u32 = 128;
/// reloadTime 1795, milliseconds (default 10,000 in dgmAttributeTypes).
const RELOAD_TIME: u32 = 1795;
/// Simulation time counts 100 ns.
const SIM_PER_MILLISECOND: i64 = 10_000;
/// The notice of a load that could not fill every module.
const NOT_ENOUGH_CHARGES: &str = "CannotLoadNotEnoughCharges";

/// One slot's charge while a plan runs: (world item, type, quantity, crystal).
type SlotCharge = (u64, u32, u64, bool);

struct Loading<'a> {
    planner: &'a Planner<'a>,
    prepared: &'a PreparedDockedDogma,
    world: Option<DogmaWorld>,
    steps: Vec<FitStep>,
    charges: BTreeMap<u32, SlotCharge>,
    sublocations: BTreeMap<(u32, u32), SublocationChange>,
}

/// Static charge compatibility shared by a normal reload and a kit's first
/// load. Skill, source custody and reload timing belong to the respective plan.
pub(super) fn charge_capacity(
    catalogs: &crate::dogma_service::CatalogBundle,
    module_type: u32,
    charge_type: u32,
    charge_group: u32,
) -> Result<std::result::Result<f64, FitRefusal>> {
    let mut first_group = None;
    let mut compatible = false;
    for attribute in CHARGE_GROUPS {
        if let Some(group) = catalogs.dogma.type_override(module_type, attribute)?.filter(|v| *v > 0.0) {
            first_group.get_or_insert(group as u32);
            compatible |= group as u32 == charge_group;
        }
    }
    let Some(group1) = first_group else {
        return Ok(Err(FitRefusal::ChargeRequiresLauncher));
    };
    if !compatible {
        return Ok(Err(FitRefusal::IncompatibleCharge { charge_group, module_type, group1 }));
    }
    if let Some(want) = catalogs.dogma.type_override(module_type, CHARGE_SIZE)?.filter(|v| *v > 0.0) {
        let got = catalogs.dogma.type_override(charge_type, CHARGE_SIZE)?.unwrap_or(0.0);
        if got != want {
            let module_group = catalogs.types.classify(u64::from(module_type))?.group_id;
            return Ok(Err(FitRefusal::BadAmmoSize {
                charge_group, size_got: got as i64, module_group, size_want: want as i64,
            }));
        }
    }
    Ok(Ok(catalogs.types.capacity(u64::from(module_type))?))
}

pub(super) fn units_per_slot(capacity: f64, volume: f64, crystal: bool) -> u64 {
    if crystal { 1 } else if volume > 0.0 { (capacity / volume).floor() as u64 } else { 0 }
}
impl<'a> Loading<'a> {
    fn new(planner: &'a Planner<'a>, prepared: &'a PreparedDockedDogma) -> Result<Self> {
        let snapshot = &prepared.snapshot;
        let mut charges = BTreeMap::new();
        for item in &snapshot.ship_items {
            if crate::dogma_service::module_state(snapshot, item.item.id).is_none() {
                charges.insert(
                    item.flag_id,
                    (item.item.id, u32::try_from(item.item.type_id)?, item.item.quantity, item.encoded_singleton != 0),
                );
            }
        }
        Ok(Self { planner, prepared, world: None, steps: Vec::new(), charges, sublocations: BTreeMap::new() })
    }
    fn world(&self) -> &DogmaWorld {
        self.world.as_ref().unwrap_or(&self.prepared.world)
    }
    fn apply(&mut self, change: &FittingChange) -> Result<()> {
        let next = self.world().with_fitting(change)?;
        self.world = Some(next);
        Ok(())
    }
    /// The module in `flag`: (item, type, online).
    fn module(&self, flag: u32) -> Option<(u64, u32, bool)> {
        let snapshot = &self.prepared.snapshot;
        snapshot.ship_items.iter().find_map(|item| {
            let state = crate::dogma_service::module_state(snapshot, item.item.id)?;
            (item.flag_id == flag).then(|| (item.item.id, item.item.type_id as u32, state.online))
        })
    }
    fn reattach(&mut self, flag: u32, other: Option<u64>) -> Result<()> {
        let profile = &self.prepared.snapshot.profile;
        let (module, type_id, online) = self.module(flag).context("charged slot without module")?;
        let change = plan::reattach(
            self.planner.catalogs, self.world(), profile.character_id, profile.ship_item_id, module, type_id, online, other,
        )?;
        self.apply(&change)
    }
    /// Record a sublocation's quantity change (crystals are told by their item).
    fn note(&mut self, flag: u32, type_id: u32, old: u64, new: u64, item: Option<u64>) {
        let entry = self.sublocations.entry((flag, type_id)).or_insert(SublocationChange {
            flag,
            type_id,
            old_quantity: old as f64,
            new_quantity: new as f64,
            world_item: item,
        });
        entry.new_quantity = new as f64;
        entry.world_item = item;
    }
    /// Take the slot's charge out to `to`, merging into `merge_into` there.
    fn unload(&mut self, flag: u32, to: UnfitPlace, quantity: Option<u64>, merge_into: Option<u64>) -> Result<()> {
        let (item, type_id, held, crystal) = *self.charges.get(&flag).context("no charge in slot")?;
        let n = quantity.unwrap_or(held).min(held);
        let merge_into = merge_into.filter(|_| !self.prepared.snapshot.crystal_damage.contains_key(&item));
        self.steps.push(FitStep::UnloadCharge { charge_id: item, to, quantity: Some(n), merge_into });
        if n == held {
            self.reattach(flag, None)?;
            self.apply(&FittingChange { remove_items: vec![item], ..FittingChange::default() })?;
            self.charges.remove(&flag);
        } else {
            self.apply(&FittingChange {
                instance_values: vec![(item, vec![(crate::dogma_service::QUANTITY_ATTRIBUTE, (held - n) as f64)])],
                ..FittingChange::default()
            })?;
            self.charges.insert(flag, (item, type_id, held - n, crystal));
        }
        if !crystal {
            self.note(flag, type_id, held, held - n, (n < held).then_some(item));
        }
        Ok(())
    }
    /// The plan: the world after, its passive set and charges, and the events.
    fn finish(self, leading: Vec<Arc<SelectedEvent>>, partial: bool) -> Result<Plan> {
        let Self { planner, prepared, world, steps, sublocations, .. } = self;
        let catalogs = planner.catalogs;
        let (at, limits) = (planner.at, planner.limits);
        let snapshot = &prepared.snapshot;
        let (character, ship) = (snapshot.profile.character_id, snapshot.profile.ship_item_id);
        let after = match world {
            Some(world) => world,
            None => prepared.world.with_fitting(&FittingChange::default())?,
        };
        let specs = crate::dogma_service::prepare_rookie_charge_specs(snapshot, &catalogs.dogma, &catalogs.metadata, &after)?;
        let persistent = [character, ship].into_iter().chain(snapshot.module_states.iter().map(|s| s.module_id));
        let deltas = plan::attribute_deltas(&prepared.world, &after, persistent)?;
        let mut trailing: Vec<Arc<SelectedEvent>> =
            crate::dogma_service::attribute_changes_event(character, at, &deltas, limits)?.into_iter().collect();
        let changes: Vec<SublocationChange> = sublocations.into_values().filter(|c| c.old_quantity != c.new_quantity).collect();
        trailing.extend(crate::dogma_service::sublocation_events(&after, catalogs, character, ship, &changes, at, limits)?);
        if partial {
            trailing.push(notice_event(NOT_ENOUGH_CHARGES, limits)?);
        }
        Ok(Plan {
            commit: FittingCommit {
                base_data_revision: snapshot.profile.data_revision,
                at_sim_time: at,
                steps,
                passive_effects: after.passive_effects(),
                charges: specs,
                offline: Vec::new(),
                hull: None,
                cleared_banks: Vec::new(),
            },
            after,
            leading,
            trailing,
        })
    }
}

/// One module a load fills: its item, slot, and how many units it holds at most.
#[derive(Clone, Copy)]
struct Member {
    module: u64,
    flag: u32,
    units: u64,
}
/// A source stack being drawn from: (item, units left).
type Source = (u64, u64);

/// `LoadAmmoToBank`/`LoadAmmoToModules` and a charge dropped on a slot: `charge_type` from `sources` into `modules`, each named module with its
/// whole weapon bank, `quantity` in all or as many as fit.
pub(super) fn plan_load(
    planner: &Planner<'_>,
    prepared: &PreparedDockedDogma,
    modules: &[u64],
    charge_type: u32,
    sources: &[u64],
    quantity: Option<u64>,
) -> Result<std::result::Result<Plan, FitRefusal>> {
    let catalogs = planner.catalogs;
    let snapshot = &prepared.snapshot;
    let profile = &snapshot.profile;
    let (character, ship) = (profile.character_id, profile.ship_item_id);
    let ctx = planner.rules(snapshot);
    let charge = catalogs.types.classify(u64::from(charge_type))?;
    if charge.category_id != crate::dogma_service::CATEGORY_CHARGE {
        return Ok(Err(FitRefusal::ItemChanged));
    }
    let crystal = catalogs.types.is_crystal_group(charge.group_id);
    let volume = catalogs.types.columns(u64::from(charge_type))?.volume;
    let at = planner.at;
    // Rule 5: the sources, each the pilot's own, in a hold or the hangar, never a slot.
    let found = planner.store.fitting_items(character, sources.to_vec())?;
    let mut available: Vec<(u64, u64, u64, u32)> = Vec::with_capacity(sources.len());
    for source in sources {
        let Some(item) = found.iter().find(|i| i.item.id == *source) else {
            return Ok(Err(FitRefusal::ItemChanged));
        };
        if flags::is_fitted(item.flag_id) {
            return Ok(Err(FitRefusal::ChargesBetweenModules));
        }
        let in_cargo = item.item.location_id == ship && item.flag_id == flags::CARGO;
        let in_hangar = profile.station_id == Some(item.item.location_id) && item.flag_id == flags::HANGAR;
        if item.item.type_id != u64::from(charge_type) || !(in_cargo || in_hangar) {
            return Ok(Err(FitRefusal::ItemChanged));
        }
        available.push((item.item.id, item.item.quantity, item.item.location_id, item.flag_id));
    }
    // Each named module with its whole bank, in flag order.
    let flag_of = |id: u64| snapshot.ship_items.iter().find(|i| i.item.id == id).map(|i| i.flag_id);
    let banks = banks::WeaponBanks::from_rows(&snapshot.banks);
    let mut groups: Vec<Vec<Member>> = Vec::new();
    let mut capacity = 0.0;
    for group in banks::load_groups(&banks, modules, flag_of)? {
        let mut members = Vec::with_capacity(group.len());
        for module in group {
            let Some(item) = snapshot.ship_items.iter().find(|i| i.item.id == module) else {
                return Ok(Err(FitRefusal::ChargeRequiresLauncher));
            };
            let Some(state) = crate::dogma_service::module_state(snapshot, module) else {
                return Ok(Err(FitRefusal::ChargeRequiresLauncher));
            };
            let module_type = u32::try_from(item.item.type_id)?;
            let module_capacity = match charge_capacity(catalogs, module_type, charge_type, charge.group_id)? {
                Ok(capacity) => capacity,
                Err(refusal) => return Ok(Err(refusal)),
            };
            // Rule 4.
            if let Some((skills, count)) = ctx.missing_skills(charge_type)? {
                return Ok(Err(FitRefusal::Skills { type_id: charge_type, skills, count }));
            }
            // Rule 9: one load at a time in space.
            if profile.is_in_space() && state.ready_at.is_some_and(|ready| ready > at) {
                return Ok(Err(FitRefusal::LoadingAlready { charge_type }));
            }
            // Rule 6: what the module holds (its type's capacity column over the
            // charge's volume).
            capacity += module_capacity;
            let units = units_per_slot(module_capacity, volume, crystal);
            members.push(Member { module, flag: item.flag_id, units });
        }
        groups.push(members);
    }
    let mut loading = Loading::new(planner, prepared)?;
    // Rule 7: another charge goes back where the new one comes from.
    for member in groups.iter().flatten() {
        if let Some(&(_, old_type, _, _)) = loading.charges.get(&member.flag)
            && old_type != charge_type
        {
            let (location, place_flag, to) = match available.first() {
                Some(&(_, _, location, place_flag)) if place_flag == flags::HANGAR => (location, place_flag, UnfitPlace::Hangar),
                _ => (ship, flags::CARGO, UnfitPlace::Cargo { capacity_bits: loading.world().attribute(ship, crate::dogma_service::CAPACITY_ATTRIBUTE)?.to_bits() }),
            };
            let merge = planner.store.stack_of_type(character, location, place_flag, u64::from(old_type))?;
            loading.unload(member.flag, to, None, merge)?;
        }
    }
    let held = |loading: &Loading<'_>, member: &Member| loading.charges.get(&member.flag).map_or(0, |c| c.2);
    let room: u64 = groups.iter().flatten().map(|m| m.units.saturating_sub(held(&loading, m))).sum();
    if room == 0 {
        // A bank already full is refused as one.
        return Ok(Err(if groups.iter().any(|g| g.len() > 1) { FitRefusal::NoCapacityInGroup } else { FitRefusal::NotEnoughCharges }));
    }
    if let Some(q) = quantity
        && q > room
    {
        return Ok(Err(FitRefusal::ChargeSpace { capacity, volume: q as f64 * volume }));
    }
    let mut supply = available.iter().map(|s| s.1).sum::<u64>().min(quantity.unwrap_or(u64::MAX));
    let mut sources: Vec<Source> = available.iter().map(|s| (s.0, s.1)).collect();
    let mut reserved: Vec<u64> = Vec::new();
    let members_count = groups.iter().map(Vec::len).sum();
    let mut loaded_modules = Vec::new();
    let mut total = 0u64;
    let mut reload_ms = 0.0;
    for group in &groups {
        // The bank is one load: what it holds of this type and what may be added,
        // split evenly, the remainder one each in slot order (root Q4,
        // reconstruction). A lone module simply fills.
        let n = group.len() as u64;
        let units = group[0].units;
        let pool = supply + group.iter().map(|m| held(&loading, m)).sum::<u64>();
        let base = units.min(pool / n);
        let extra = if base < units { pool % n } else { 0 };
        for (index, member) in group.iter().enumerate() {
            let target = base + u64::from((index as u64) < extra);
            let want = target.saturating_sub(held(&loading, member)).min(supply);
            if want == 0 {
                continue;
            }
            let ready_at = if profile.is_in_space() {
                reload_ms = loading.world().attribute(member.module, RELOAD_TIME)?;
                Some(at + (reload_ms as i64) * SIM_PER_MILLISECOND)
            } else {
                None
            };
            let fill = Fill { member: *member, charge_type, crystal, want, ready_at };
            let taken = fill.load(planner, &mut loading, &mut sources, &mut reserved, members_count)?;
            supply -= taken;
            total += taken;
            if taken > 0 {
                loaded_modules.push(member.module);
            }
        }
    }
    if total == 0 {
        return Ok(Err(FitRefusal::NotEnoughCharges));
    }
    // Not every module filled (or not all that was asked for): a notice after the
    // commit, not a refusal (rule 6).
    let partial = total < quantity.unwrap_or(room);
    // In space the client shows the reload delay first, for every module loading
    // (00877:571-582 takes a list).
    let leading = if profile.is_in_space() {
        vec![loading_event(&loaded_modules, charge_type, reload_ms, planner.limits)?]
    } else {
        Vec::new()
    };
    Ok(Ok(loading.finish(leading, partial)?))
}

/// Up to `want` units of `charge_type` into one module.
struct Fill {
    member: Member,
    charge_type: u32,
    crystal: bool,
    want: u64,
    ready_at: Option<i64>,
}
impl Fill {
    /// Load from the sources in order; how many units the module took. A new slot
    /// stack is named by an ID reserved for the load (`members` at a time).
    fn load(
        self,
        planner: &Planner<'_>,
        loading: &mut Loading<'_>,
        sources: &mut [Source],
        reserved: &mut Vec<u64>,
        members: usize,
    ) -> Result<u64> {
        let Self { member: Member { module, flag, .. }, charge_type, crystal, want, ready_at } = self;
        let profile = &loading.prepared.snapshot.profile;
        let (character, ship) = (profile.character_id, profile.ship_item_id);
        let mut taken = 0;
        while taken < want {
            let Some(source) = sources.iter_mut().find(|s| s.1 > 0) else {
                break;
            };
            let n = (want - taken).min(source.1);
            let existing = loading.charges.get(&flag).copied();
            let (world_item, new_id) = match existing {
                Some((item, _, _, _)) => (item, None),
                // Only a whole crystal or script moves itself; ammunition always
                // becomes the slot's own stack (storage `FitStep::LoadCharge`).
                None if crystal && n == source.1 => (source.0, None),
                None => {
                    if reserved.is_empty() {
                        *reserved = planner.store.reserve_item_ids(members)?;
                    }
                    let id = reserved.pop().context("reserved item ID")?;
                    (id, Some(id))
                }
            };
            loading.steps.push(FitStep::LoadCharge { source_id: source.0, flag, quantity: n, crystal, ready_at, new_id });
            source.1 -= n;
            match existing {
                Some((item, type_id, held, _)) => {
                    loading.apply(&FittingChange {
                        instance_values: vec![(item, vec![(crate::dogma_service::QUANTITY_ATTRIBUTE, (held + n) as f64)])],
                        ..FittingChange::default()
                    })?;
                    loading.charges.insert(flag, (item, type_id, held + n, crystal));
                    if !crystal {
                        loading.note(flag, type_id, held, held + n, Some(item));
                    }
                }
                None => {
                    let (facts, effects) = plan::fitted_entry(
                        planner.catalogs, character, ship, world_item, charge_type,
                        vec![(crate::dogma_service::QUANTITY_ATTRIBUTE, n as f64)], false, Some(module),
                    )?;
                    loading.apply(&FittingChange { add_items: vec![facts], add_effects: effects, ..FittingChange::default() })?;
                    loading.reattach(flag, Some(world_item))?;
                    loading.charges.insert(flag, (world_item, charge_type, n, crystal));
                    if !crystal {
                        loading.note(flag, charge_type, 0, n, Some(world_item));
                    }
                }
            }
            taken += n;
        }
        Ok(taken)
    }
}

/// `RemoveChargeToCargo`/`RemoveChargeToHangar((shipID, flagID, typeID), quantity)`
/// and a crystal dragged out of its slot (00299:733-748, 00416:516-543).
pub(super) fn plan_unload(
    planner: &Planner<'_>,
    prepared: &PreparedDockedDogma,
    flag: u32,
    charge_type: u32,
    quantity: Option<u64>,
    to: UnfitTarget,
    prefer_merge: bool,
) -> Result<std::result::Result<Plan, FitRefusal>> {
    let profile = &prepared.snapshot.profile;
    let (character, ship) = (profile.character_id, profile.ship_item_id);
    let mut loading = Loading::new(planner, prepared)?;
    if loading.charges.get(&flag).is_none_or(|c| c.1 != charge_type) {
        return Ok(Err(FitRefusal::ItemChanged));
    }
    let (place, location, place_flag) = match to {
        UnfitTarget::Hangar => match profile.station_id {
            Some(station) => (UnfitPlace::Hangar, station, flags::HANGAR),
            None => return Ok(Err(FitRefusal::ItemChanged)),
        },
        UnfitTarget::Cargo => (
            UnfitPlace::Cargo { capacity_bits: prepared.world.attribute(ship, crate::dogma_service::CAPACITY_ATTRIBUTE)?.to_bits() },
            ship,
            flags::CARGO,
        ),
    };
    let merge = if prefer_merge { planner.store.stack_of_type(character, location, place_flag, u64::from(charge_type))? } else { None };
    loading.unload(flag, place, quantity, merge)?;
    Ok(Ok(loading.finish(Vec::new(), false)?))
}

/// `OnChargeBeingLoadedToModule(moduleIDs, chargeTypeID, reloadTimeMs)`
/// (00877:571-582; the client shows `LauncherLoadDelay`).
fn loading_event(modules: &[u64], charge_type: u32, reload_ms: f64, limits: Limits) -> Result<Arc<SelectedEvent>> {
    use crate::wire::Out;
    let ids = modules.iter().map(|m| Ok(Out::Int(i64::try_from(*m)?))).collect::<Result<Vec<_>>>()?;
    let graph = Out::Tuple(vec![Out::List(ids), Out::Int(i64::from(charge_type)), Out::Int(reload_ms as i64)]).graph(limits)?;
    Ok(Arc::new(SelectedEvent { name: "OnChargeBeingLoadedToModule", arguments: Arc::new(graph) }))
}
