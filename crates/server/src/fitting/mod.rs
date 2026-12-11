//! Ship fitting: fitting, moving and unfitting modules, rigs and subsystems on the
//! active ship while docked. The one owner of the fitting rules. A plan
//! is made on a bounded worker from the pilot's kept dogma state (rules, the world
//! after, its passive effects and rechargeable parameters, the attribute deltas),
//! then one storage transaction commits it with its notifications reserved.
pub(crate) mod banks;
pub(crate) mod charges;
pub(crate) mod gm;
pub(crate) mod online;
pub(crate) mod plan;
pub(crate) mod racks;
pub(crate) mod rules;

use crate::{
    blocking_work::BlockingWork,
    dogma_service::{CatalogBundle, DogmaService, DogmaWorld, FittingChange, PilotCache, PreparedDockedDogma},
    inventory_descriptor::InventoryDescriptorService,
    item_move_service::{MoveOutcome, move_events, move_request, storage_reply},
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::ServiceReply,
    skills_service::SkillUpdateWake,
    static_catalog::InventoryTypeCatalog,
    type_requirements::TypeRequirements,
};
use anyhow::{Context, Result};
use crucysian_domain::flags::{self, Rack};
use crucysian_protocol::{Limits, exceptions::PublicError};
use crucysian_storage::{
    CharacterStateSnapshot, Error as StorageError, Storage,
    fitting::{FitStep, FittingCommit, FittingReceipt, UnfitPlace},
    inventory::InventoryItem,
    item_moves::{ItemMove, MoveTarget},
};
use rules::{FitContext, FitRefusal};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

const CHUNK_DEADLINE: Duration = Duration::from_secs(10);
const FENCE_RETRY: Duration = Duration::from_millis(50);
/// Target `const.attributeCapacity` (an invTypes column): the cargo an unfit
/// module goes to is checked against the hull's evaluated capacity.
const CAPACITY: u32 = crate::dogma_service::CAPACITY_ATTRIBUTE;
/// The notice of a subsystem swap that removed modules (R23), `OnRemoteMessage`
/// (00924:247-251).
const SLOT_LAYOUT_CHANGED: &str = "SlotLayoutChangedModulesMoveToHangar";

/// What a pilot asks of their fitting.
#[derive(Clone, Debug)]
pub(crate) enum FitRequest {
    /// Items (with the place each stands) into `flag`, or wherever each goes
    /// (`flags::AUTO_FIT`); one plan, the first refusal refuses all (A-Q2).
    Fit { items: Vec<(u64, u64)>, flag: u32 },
    Unfit { items: Vec<u64>, to: UnfitTarget },
    DestroyRig { item: u64 },
    /// Charges of `charge_type` from `sources` into `modules`.
    Load { modules: Vec<u64>, charge_type: u32, sources: Vec<u64>, quantity: Option<u64> },
    /// A slot's charge, `(flag, type)`, out to the hangar or the cargo.
    Unload { flag: u32, charge_type: u32, quantity: Option<u64>, to: UnfitTarget, prefer_merge: bool },
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum UnfitTarget {
    Hangar,
    Cargo,
}

/// What a fitting plan reads besides the pilot's prepared state: the shared
/// catalogs, each type's required skills, the few item facts only storage holds,
/// the plan's simulation time and the wire limits. The server passes its own; the
/// opt-in real-catalog tests pass the working universe's catalogs and staged items.
pub(crate) struct Planner<'a> {
    pub catalogs: &'a CatalogBundle,
    pub requirements: &'a TypeRequirements,
    pub store: &'a dyn FittingStore,
    pub at: i64,
    pub limits: Limits,
}
impl Planner<'_> {
    fn rules<'s>(&'s self, snapshot: &'s crucysian_storage::dogma::DockedDogmaSnapshot) -> FitContext<'s> {
        FitContext { catalogs: self.catalogs, requirements: self.requirements, snapshot }
    }
}
/// The item facts a plan reads from storage (`crucysian_storage::fitting`).
pub(crate) trait FittingStore: Sync {
    /// The pilot's own live items among `ids`, with their place.
    fn fitting_items(&self, character: u64, ids: Vec<u64>) -> Result<Vec<InventoryItem>>;
    /// The pilot's plain stack of `type_id` in a place, which an unloaded charge joins.
    fn stack_of_type(&self, character: u64, location: u64, flag: u32, type_id: u64) -> Result<Option<u64>>;
    /// The heat damage of a module in no slot.
    fn module_damage(&self, item: u64) -> Result<f64>;
    /// Item IDs for the charge stacks a plan creates.
    fn reserve_item_ids(&self, count: usize) -> Result<Vec<u64>>;
}
impl FittingStore for Storage {
    fn fitting_items(&self, character: u64, ids: Vec<u64>) -> Result<Vec<InventoryItem>> {
        Ok(Storage::fitting_items(self, character, ids)?)
    }
    fn stack_of_type(&self, character: u64, location: u64, flag: u32, type_id: u64) -> Result<Option<u64>> {
        Ok(Storage::stack_of_type(self, character, location, flag, type_id)?)
    }
    fn module_damage(&self, item: u64) -> Result<f64> {
        Ok(Storage::module_damage(self, item)?)
    }
    fn reserve_item_ids(&self, count: usize) -> Result<Vec<u64>> {
        Ok(Storage::reserve_item_ids(self, count)?)
    }
}

/// A planned change, ready to commit.
pub(crate) struct Plan {
    commit: FittingCommit,
    /// The world after, kept for the pilot when its items keep their IDs.
    after: DogmaWorld,
    /// Notifications before the item changes (a load's delay in space).
    leading: Vec<Arc<SelectedEvent>>,
    /// Notifications after them: attribute changes, godma's ammunition, notices.
    trailing: Vec<Arc<SelectedEvent>>,
}

#[derive(Clone)]
pub struct FittingService {
    storage: Storage,
    work: BlockingWork,
    dogma: Arc<DogmaService>,
    descriptor: Arc<InventoryDescriptorService>,
    types: Arc<InventoryTypeCatalog>,
    hub: Arc<OutboundHub>,
    updates: Arc<dyn SkillUpdateWake>,
    limits: Limits,
    /// Each pilot's last accepted Group All or Ungroup All: (ship, when), for the
    /// grouping throttle (`banks::GROUP_ALL_THROTTLE`); sized to online pilots.
    group_all: Arc<PilotCache<(u64, Instant)>>,
}
impl FittingService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        dogma: Arc<DogmaService>,
        descriptor: Arc<InventoryDescriptorService>,
        types: Arc<InventoryTypeCatalog>,
        hub: Arc<OutboundHub>,
        updates: Arc<dyn SkillUpdateWake>,
        limits: Limits,
    ) -> Self {
        Self { storage, work, dogma, descriptor, types, hub, updates, limits, group_all: Arc::default() }
    }

    /// The fitting request a move is, if it is one: into a slot (or autofit) of the
    /// active ship, or a fitted module out of its slot. None leaves it a plain move.
    pub(crate) async fn route(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
        moves: &[ItemMove],
    ) -> Result<Option<std::result::Result<FitRequest, ServiceReply>>> {
        let ship = expected.ship_item_id;
        if let MoveTarget::Item { item_id, flag: Some(flag), .. } = target
            && (flag == flags::AUTO_FIT || flags::is_fitted(flag))
        {
            // Only the active ship is fitted (R1, A-Q4).
            if item_id != ship {
                return Ok(Some(Err(ServiceReply::public_error(PublicError::BadRequest))));
            }
            let items = moves.iter().map(|m| (m.item_id, m.source_id)).collect();
            return Ok(Some(Ok(FitRequest::Fit { items, flag })));
        }
        let from_ship: Vec<u64> = moves.iter().filter(|m| m.source_id == ship).map(|m| m.item_id).collect();
        if from_ship.is_empty() {
            return Ok(None);
        }
        let (storage, character) = (self.storage.clone(), expected.character_id);
        let items = self.work.submit(move || storage.fitting_items(character, from_ship))?.await??;
        let fitted: Vec<u64> = items
            .iter()
            .filter(|i| i.item.location_id == ship && flags::is_fitted(i.flag_id))
            .map(|i| i.item.id)
            .collect();
        if fitted.is_empty() {
            return Ok(None);
        }
        let to = match target {
            _ if fitted.len() != moves.len() => None,
            MoveTarget::Hangar => Some(UnfitTarget::Hangar),
            MoveTarget::Item { item_id, flag: None | Some(flags::CARGO), .. } if item_id == ship => {
                Some(UnfitTarget::Cargo)
            }
            _ => None,
        };
        Ok(Some(match to {
            Some(to) => Ok(FitRequest::Unfit { items: fitted, to }),
            None => Err(ServiceReply::public_error(PublicError::BadRequest)),
        }))
    }

    /// Plan, commit and announce one fitting request; the items placed.
    pub(crate) async fn execute(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        request: FitRequest,
    ) -> Result<MoveOutcome> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let deadline = tokio::time::Instant::now() + CHUNK_DEADLINE;
        loop {
            if !session.selected_character()?.is_some_and(|current| Arc::ptr_eq(&current, expected)) {
                return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
            }
            let capacity_revision = self.hub.capacity_revision();
            let (storage, dogma, hub, descriptor, types, limits, profile, attempt) = (
                self.storage.clone(),
                Arc::clone(&self.dogma),
                Arc::clone(&self.hub),
                Arc::clone(&self.descriptor),
                Arc::clone(&self.types),
                self.limits,
                Arc::clone(expected),
                request.clone(),
            );
            let outcome = self
                .work
                .submit(move || -> Result<std::result::Result<Vec<u64>, Failure>> {
                    let mut combat = if profile.is_in_space() {
                        Some(dogma.space().context("space fitting unavailable")?.pause_fitting(&profile)?)
                    } else {
                        None
                    };
                    let prepared = dogma.fitting_state(&profile)?;
                    let deps = dogma.dependencies();
                    let planner = Planner {
                        catalogs: &deps.catalogs,
                        requirements: dogma.requirements(),
                        store: &storage,
                        at: deps.clock.now()?,
                        limits,
                    };
                    let plan = match plan_request(&planner, &prepared, &attempt)? {
                        Ok(plan) => plan,
                        Err(refusal) => return Ok(Err(Failure::Refused(refusal))),
                    };
                    let request = move_request(&profile, &dogma.dependencies().clock)?;
                    let (leading, trailing) = (plan.leading, plan.trailing);
                    let committed = storage.commit_fitting(request, plan.commit, move |receipt: &FittingReceipt| {
                        let mut events = leading;
                        events.extend(
                            move_events(&receipt.moves, &descriptor, &types, limits)
                                .map_err(|_| StorageError::Invalid("fitting notification failed"))?,
                        );
                        events.extend(trailing);
                        hub.try_reserve_selected_at(identity, selected, &events)
                            .map_err(|_| StorageError::PublicationBusy)
                    });
                    let done = match committed {
                        Ok(done) => done,
                        Err(error) => return Ok(Err(Failure::Storage(error))),
                    };
                    done.reservation.commit();
                    let receipt = done.receipt;
                    if let Some(combat) = &mut combat { combat.refit(None); }
                    // Items that kept their IDs: the planned world is the committed
                    // one. An item made from a stack has a new ID; the next call
                    // builds its world from the committed snapshot instead.
                    if receipt.created.is_empty() {
                        dogma.adopt_fitted(&receipt.profile, Arc::new(plan.after))?;
                    }
                    Ok(Ok(placed(&receipt)))
                })?
                .await??;
            match outcome {
                Ok(placed) => return Ok(Ok(placed)),
                Err(failure) => {
                    if let Some(reply) = self.failure_reply(failure, identity, selected, deadline, capacity_revision).await? {
                        return Ok(Err(reply));
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
            }
        }
    }
    /// The reply a failed attempt becomes, or None to plan and try again: a plan
    /// made stale by another commit, a pending dogma transition (drained first) or
    /// a busy publication fence.
    async fn failure_reply(
        &self,
        failure: Failure,
        identity: crate::outbound::OutboundIdentity,
        selected: SelectedIdentity,
        deadline: tokio::time::Instant,
        capacity_revision: usize,
    ) -> Result<Option<ServiceReply>> {
        Ok(match failure {
            Failure::Refused(refusal) => Some(ServiceReply::user_error(refusal.user_error()?)),
            Failure::Online(refusal) => Some(ServiceReply::user_error(refusal.user_error()?)),
            Failure::Banks(refusal) => Some(ServiceReply::user_error(refusal.user_error()?)),
            Failure::Invalid => Some(ServiceReply::public_error(PublicError::BadRequest)),
            Failure::Storage(StorageError::StalePlan) => None,
            Failure::Storage(StorageError::PendingDogmaTransition) => {
                let drained = crate::skills_service::drain_dogma_frontier(
                    &self.storage, &self.work, self.updates.as_ref(), &self.hub, identity, selected, deadline,
                )
                .await?;
                (!drained).then(|| ServiceReply::public_error(PublicError::Busy))
            }
            Failure::Storage(StorageError::PublicationBusy) => {
                let _ = tokio::time::timeout(FENCE_RETRY, self.hub.wait_capacity_change(capacity_revision)).await;
                None
            }
            Failure::Storage(error) => Some(storage_reply(error)?),
        })
    }
}
enum Failure {
    Refused(FitRefusal),
    Online(online::OnlineRefusal),
    Banks(banks::BankRefusal),
    /// A call no client UI makes (not the active ship, no online effect).
    Invalid,
    Storage(StorageError),
}
fn placed(receipt: &FittingReceipt) -> Vec<u64> {
    if let Some(unloaded) = receipt.unloaded {
        return vec![unloaded];
    }
    receipt
        .moves
        .moved
        .iter()
        .map(|moved| moved.item.item.id)
        .chain(receipt.moves.created.iter().map(|item| item.item.id))
        .collect()
}
/// `OnRemoteMessage(msgID, {})` (00924:247-251).
fn notice_event(message: &'static str, limits: Limits) -> Result<Arc<SelectedEvent>> {
    use crate::wire::Out;
    let graph = Out::Tuple(vec![Out::Name(message), Out::Dict(Vec::new())]).graph(limits)?;
    Ok(Arc::new(SelectedEvent { name: "OnRemoteMessage", arguments: Arc::new(graph) }))
}

/// The modules fitted now: flag to (item, type), and the slot's charge if any.
struct Fitted {
    modules: BTreeMap<u32, (u64, u32)>,
    charged: Vec<u32>,
}
impl Fitted {
    fn of(prepared: &PreparedDockedDogma) -> Result<Self> {
        let snapshot = &prepared.snapshot;
        let mut modules = BTreeMap::new();
        let mut charged = Vec::new();
        for item in &snapshot.ship_items {
            if crate::dogma_service::module_state(snapshot, item.item.id).is_some() {
                modules.insert(item.flag_id, (item.item.id, u32::try_from(item.item.type_id)?));
            } else {
                charged.push(item.flag_id);
            }
        }
        Ok(Self { modules, charged })
    }
    fn group_count(&self, types: &InventoryTypeCatalog, group: u32) -> i64 {
        self.modules
            .values()
            .filter(|(_, type_id)| types.classify(u64::from(*type_id)).is_ok_and(|f| f.group_id == group))
            .count() as i64
    }
}

/// The plan of one request against the pilot's prepared state.
pub(crate) fn plan_request(
    planner: &Planner<'_>,
    prepared: &PreparedDockedDogma,
    request: &FitRequest,
) -> Result<std::result::Result<Plan, FitRefusal>> {
    let catalogs = planner.catalogs;
    let snapshot = &prepared.snapshot;
    let ctx = planner.rules(snapshot);
    let profile = &snapshot.profile;
    let (character, ship) = (profile.character_id, profile.ship_item_id);
    match request {
        FitRequest::Load { modules, charge_type, sources, quantity } => {
            return charges::plan_load(planner, prepared, modules, *charge_type, sources, *quantity);
        }
        &FitRequest::Unload { flag, charge_type, quantity, to, prefer_merge } => {
            return charges::plan_unload(planner, prepared, flag, charge_type, quantity, to, prefer_merge);
        }
        // A charge dropped on a module's slot loads (00416:383-384, 637-666).
        FitRequest::Fit { items, flag } if flags::is_fitted(*flag) => {
            let found = planner.store.fitting_items(character, items.iter().map(|(item, _)| *item).collect())?;
            let charge_types: Vec<u64> = found.iter().map(|i| i.item.type_id).collect();
            let all_charges = !found.is_empty()
                && found.iter().all(|i| catalogs.types.classify(i.item.type_id).is_ok_and(|f| f.category_id == crate::dogma_service::CATEGORY_CHARGE));
            if all_charges {
                let Some(module) = snapshot.ship_items.iter().find(|i| {
                    i.flag_id == *flag && crate::dogma_service::module_state(snapshot, i.item.id).is_some()
                }) else {
                    return Ok(Err(FitRefusal::ChargeRequiresLauncher));
                };
                if charge_types.windows(2).any(|w| w[0] != w[1]) {
                    return Ok(Err(FitRefusal::ItemChanged));
                }
                let sources: Vec<u64> = found.iter().map(|i| i.item.id).collect();
                return charges::plan_load(planner, prepared, &[module.item.id], u32::try_from(charge_types[0])?, &sources, None);
            }
        }
        // A crystal or script dragged out of its slot unloads.
        FitRequest::Unfit { items, to } if items.len() == 1 => {
            if let Some(charge) = snapshot.ship_items.iter().find(|i| {
                i.item.id == items[0] && crate::dogma_service::module_state(snapshot, i.item.id).is_none()
            }) {
                return charges::plan_unload(
                    planner, prepared, charge.flag_id, u32::try_from(charge.item.type_id)?, None, *to, true,
                );
            }
        }
        _ => {}
    }
    let mut fitted = Fitted::of(prepared)?;
    let mut world: Option<DogmaWorld> = None;
    let mut steps = Vec::new();
    let mut notice = false;
    let apply = |world: &mut Option<DogmaWorld>, change: &FittingChange| -> Result<()> {
        let next = world.as_ref().unwrap_or(&prepared.world).with_fitting(change)?;
        *world = Some(next);
        Ok(())
    };
    match request {
        FitRequest::Fit { items, flag } => {
            let ids = items.iter().map(|(item, _)| *item).collect();
            let found = planner.store.fitting_items(character, ids)?;
            for &(item_id, source) in items {
                let Some(item) = found.iter().find(|i| i.item.id == item_id && i.item.location_id == source) else {
                    return Ok(Err(FitRefusal::ItemChanged));
                };
                let type_id = u32::try_from(item.item.type_id)?;
                let current = world.as_ref().unwrap_or(&prepared.world);
                // A fitted module to another slot of its rack keeps its state.
                if item.item.location_id == ship && flags::is_fitted(item.flag_id) {
                    if !profile.is_docked() {
                        return Ok(Err(FitRefusal::InSpace));
                    }
                    let rack = flags::rack_of(item.flag_id);
                    if *flag == flags::AUTO_FIT || flags::rack_of(*flag) != rack || rack == Some(Rack::Subsystem) {
                        return Ok(Err(FitRefusal::WrongRack));
                    }
                    let slots = current.attribute(ship, racks::slot_count_attribute(rack.context("rack")?))?;
                    if f64::from(rack.and_then(|r| r.index(*flag)).unwrap_or(u32::MAX)) >= slots {
                        return Ok(Err(FitRefusal::SlotNotPresent { ship_type: u32::try_from(profile.ship_type_id)? }));
                    }
                    if fitted.modules.contains_key(flag) || fitted.charged.contains(&item.flag_id) {
                        return Ok(Err(if fitted.modules.contains_key(flag) { FitRefusal::SlotOccupied } else { FitRefusal::Charged }));
                    }
                    let module = fitted.modules.remove(&item.flag_id).context("fitted module missing")?;
                    fitted.modules.insert(*flag, module);
                    steps.push(FitStep::Refit { item_id, flag: *flag });
                    continue;
                }
                let rack = racks::rack_of_type(&catalogs.dogma, type_id)?;
                let target = match (rack, *flag) {
                    (Some(Rack::Subsystem), flags::AUTO_FIT) => {
                        catalogs.dogma.type_override(type_id, rules::SUBSYSTEM_SLOT)?.unwrap_or(0.0) as u32
                    }
                    (Some(rack), flags::AUTO_FIT) => {
                        let slots = current.attribute(ship, racks::slot_count_attribute(rack))?;
                        match racks::autofit_flag(rack, slots, |f| fitted.modules.contains_key(&f)) {
                            Some(flag) => flag,
                            None => return Ok(Err(FitRefusal::NoFreeSlots)),
                        }
                    }
                    (_, flag) => flag,
                };
                // A subsystem dropped on an occupied subsystem slot swaps (00416:657-658;
                // the replaced one goes to the station hangar, A-Q6).
                if rack == Some(Rack::Subsystem)
                    && profile.is_docked()
                    && let Some(&(old, _)) = fitted.modules.get(&target)
                    && flags::rack_of(target) == Some(Rack::Subsystem)
                {
                    apply(&mut world, &FittingChange { remove_items: vec![old], ..FittingChange::default() })?;
                    fitted.modules.remove(&target);
                    steps.push(FitStep::Unfit { item_id: old, to: UnfitPlace::Hangar });
                    notice = true;
                }
                let current = world.as_ref().unwrap_or(&prepared.world);
                let checked = ctx.check_fit(
                    current,
                    type_id,
                    target,
                    |f| fitted.modules.contains_key(&f),
                    |group| fitted.group_count(&catalogs.types, group),
                )?;
                if let Err(refusal) = checked {
                    return Ok(Err(refusal));
                }
                // From a stack the slot gets a new item; the plan names it by the
                // stack's ID, which no world holds (FitStep::Fit).
                let damage = if item.encoded_singleton == 0 { 0.0 } else { planner.store.module_damage(item_id)? };
                let (facts, effects) = plan::fitted_entry(
                    catalogs, character, ship, item_id, type_id, plan::module_instance(false, damage), false, None,
                )?;
                apply(&mut world, &FittingChange { add_items: vec![facts], add_effects: effects, ..FittingChange::default() })?;
                fitted.modules.insert(target, (item_id, type_id));
                steps.push(FitStep::Fit { item_id, source_id: source, flag: target });
            }
            // A swap can shrink a rack: modules in slots the hull no longer has move to
            // the hangar (R23).
            if notice {
                let current = world.as_ref().unwrap_or(&prepared.world);
                let mut vanished = Vec::new();
                for (&flag, &(module, _)) in &fitted.modules {
                    let rack = flags::rack_of(flag).context("fitted flag")?;
                    if rack != Rack::Subsystem
                        && f64::from(rack.index(flag).unwrap_or(0)) >= current.attribute(ship, racks::slot_count_attribute(rack))?
                    {
                        if fitted.charged.contains(&flag) {
                            return Ok(Err(FitRefusal::Charged));
                        }
                        vanished.push((flag, module));
                    }
                }
                notice = !vanished.is_empty();
                for (flag, module) in vanished {
                    apply(&mut world, &FittingChange { remove_items: vec![module], ..FittingChange::default() })?;
                    fitted.modules.remove(&flag);
                    steps.push(FitStep::Unfit { item_id: module, to: UnfitPlace::Hangar });
                }
            }
        }
        FitRequest::Unfit { items, to } => {
            if !profile.is_docked() {
                return Ok(Err(FitRefusal::InSpace));
            }
            let current = &prepared.world;
            let to = match to {
                UnfitTarget::Hangar => UnfitPlace::Hangar,
                UnfitTarget::Cargo => UnfitPlace::Cargo { capacity_bits: current.attribute(ship, CAPACITY)?.to_bits() },
            };
            for &item_id in items {
                let Some((&flag, _)) = fitted.modules.iter().find(|(_, (id, _))| *id == item_id) else {
                    return Ok(Err(FitRefusal::ItemChanged));
                };
                match flags::rack_of(flag) {
                    Some(Rack::Rig) => return Ok(Err(FitRefusal::RigManual)),
                    Some(Rack::Subsystem) => return Ok(Err(FitRefusal::CantUnfitSubsystem)),
                    _ => {}
                }
                if fitted.charged.contains(&flag) {
                    return Ok(Err(FitRefusal::Charged));
                }
                apply(&mut world, &FittingChange { remove_items: vec![item_id], ..FittingChange::default() })?;
                fitted.modules.remove(&flag);
                steps.push(FitStep::Unfit { item_id, to });
            }
        }
        FitRequest::Load { .. } | FitRequest::Unload { .. } => unreachable!("planned above"),
        FitRequest::DestroyRig { item } => {
            if !profile.is_docked() {
                return Ok(Err(FitRefusal::InSpace));
            }
            let Some((&flag, _)) = fitted.modules.iter().find(|(_, (id, _))| id == item) else {
                return Ok(Err(FitRefusal::ItemChanged));
            };
            if flags::rack_of(flag) != Some(Rack::Rig) {
                return Ok(Err(FitRefusal::WrongRack));
            }
            apply(&mut world, &FittingChange { remove_items: vec![*item], ..FittingChange::default() })?;
            fitted.modules.remove(&flag);
            steps.push(FitStep::DestroyRig { item_id: *item });
        }
    }
    let after = match world {
        Some(world) => world,
        None => prepared.world.with_fitting(&FittingChange::default())?,
    };
    // Output may have fallen (a Co-Processor unfitted, a subsystem swapped): the
    // overload rule offlines what no longer fits, in the same commit (C.3).
    let online: Vec<(u64, u32, Option<u64>, f64)> = snapshot
        .module_states
        .iter()
        .filter(|state| state.online && after.contains(state.module_id))
        .map(|state| -> Result<_> {
            let item = snapshot.ship_items.iter().find(|i| i.item.id == state.module_id).context("online module")?;
            Ok((state.module_id, u32::try_from(item.item.type_id)?, crate::dogma_service::slot_other(snapshot, item), state.damage))
        })
        .collect::<Result<_>>()?;
    let (offline, after) = plan::offline_overloaded(catalogs, after, ship, character, &online)?;
    let charges = crate::dogma_service::prepare_rookie_charge_specs(snapshot, &catalogs.dogma, &catalogs.metadata, &after)?;
    let persistent = [character, ship].into_iter().chain(snapshot.module_states.iter().map(|s| s.module_id));
    let deltas = plan::attribute_deltas(&prepared.world, &after, persistent)?;
    let (at, limits) = (planner.at, planner.limits);
    let mut trailing: Vec<Arc<SelectedEvent>> =
        crate::dogma_service::attribute_changes_event(character, at, &deltas, limits)?.into_iter().collect();
    if notice {
        trailing.push(notice_event(SLOT_LAYOUT_CHANGED, limits)?);
    }
    // A member unfitted or moved clears its bank in the same commit, and the client
    // is told first (the client clears nothing itself on a move,
    // 00612:856-882, 00804:698-709, 00416:652-655).
    let moved = steps.iter().filter_map(|step| match step {
        FitStep::Unfit { item_id, .. } | FitStep::Refit { item_id, .. } => Some(*item_id),
        _ => None,
    });
    let cleared_banks = banks::cleared_by(&banks::WeaponBanks::from_rows(&snapshot.banks), moved);
    let leading = cleared_banks
        .iter()
        .map(|master| banks::group_destroyed_event(ship, *master, limits))
        .collect::<Result<Vec<_>>>()?;
    Ok(Ok(Plan {
        commit: FittingCommit {
            base_data_revision: profile.data_revision,
            at_sim_time: at,
            steps,
            passive_effects: after.passive_effects(),
            charges,
            offline,
            hull: None,
            cleared_banks,
        },
        after,
        leading,
        trailing,
    }))
}

/// dgmAttributeTypes `maxSubSystems` 1367: a Tech 3 hull's subsystem count.
const MAX_SUBSYSTEMS: u32 = 1367;
/// The undock checks (the same prepared world as the undock):
/// hardpoints and rig slots not over-used, a Tech 3 hull complete, and the online
/// modules within CPU and power (`raiseOnOnlineFailure`, 00260:228-231). A
/// subsystem swap is what can leave a hull over-fitted (R23), so these are the
/// backstop. None when the ship may undock. Runs on a bounded worker.
pub(crate) fn undock_refusal(
    dogma: &DogmaService,
    profile: &CharacterStateSnapshot,
) -> Result<Option<crucysian_protocol::exceptions::UserError>> {
    use crucysian_protocol::exceptions::{MessageParam as P, MessageParams, UserError, UserErrorArgs, UserErrorCode};
    let prepared = dogma.fitting_state(profile)?;
    let catalogs = &dogma.dependencies().catalogs;
    let (world, ship) = (&prepared.world, profile.ship_item_id);
    let snapshot = &prepared.snapshot;
    let count = |test: &dyn Fn(&crucysian_storage::inventory::InventoryItem) -> Result<bool>| -> Result<i64> {
        let mut n = 0;
        for item in &snapshot.ship_items {
            if crate::dogma_service::module_state(snapshot, item.item.id).is_some() && test(item)? {
                n += 1;
            }
        }
        Ok(n)
    };
    let with_effect = |effect: u32| {
        count(&move |item| racks::has_effect(&catalogs.dogma, u32::try_from(item.item.type_id)?, effect))
    };
    let named = |key: &'static str, fields: &[(&'static str, P)]| -> Result<Option<UserError>> {
        let args = if fields.is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(MessageParams::new(fields)?) };
        Ok(Some(UserError::new(UserErrorCode::Named(key), args)?))
    };
    for (left, effect, key, names) in [
        (102, racks::EFFECT_TURRET_FITTED, "TooManyTurretsFittedUndock", ["have", "are"]),
        (101, racks::EFFECT_LAUNCHER_FITTED, "TooManyLaunchersFittedUndock", ["have", "are"]),
        (1154, racks::EFFECT_RIG_SLOT, "TooManyUpgradesFittedUndock", ["availableSlots", "fittedSlots"]),
    ] {
        let remaining = world.attribute(ship, left)?;
        if remaining < 0.0 {
            let fitted = with_effect(effect)?;
            let available = fitted + remaining as i64;
            return named(key, &[(names[0], P::Int(available)), (names[1], P::Int(fitted))]);
        }
    }
    let subsystems = world.attribute(ship, MAX_SUBSYSTEMS)?;
    if subsystems > 0.0 && (count(&|item| Ok(flags::rack_of(item.flag_id) == Some(Rack::Subsystem)))? as f64) < subsystems {
        return named("TooFewSubSystemsToUndock", &[]);
    }
    if plan::overloaded(world, ship)? {
        return named("FailedToOnlineModulesOnUndock", &[]);
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
