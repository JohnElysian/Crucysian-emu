//! Weapon groups (weapon banks): the bank map of one ship,
//! the planner of the seven grouping calls on the dogma location, their refusals,
//! and the service that commits them. A bank is server state sent with the ship
//! (`wbData`, the `shipState` triple's third element, 00612:61-87; every grouping
//! reply, 00612:571-600): `{masterID: [slaveIDs]}` for one ship (00260:641-650).
use super::{Failure, FittingService};
use crate::{
    login::LoginSession,
    outbound::{SelectedEvent, SelectedIdentity},
    service_registry::ServiceReply,
};
use anyhow::{Context, Result};
use crucysian_domain::flags::{self, Rack};
use crucysian_protocol::{
    Graph, Limits, Value,
    exceptions::{MessageParam as P, MessageParams, PublicError, UserError, UserErrorArgs, UserErrorCode},
};
use crucysian_storage::{CharacterStateSnapshot, dogma::DockedDogmaSnapshot, fitting::BankCommit};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

/// Target `const.dgmGroupableGroupIDs` (01750:3727-3740): groupEnergyWeapon 53
/// (01750:380), groupProjectileWeapon 55 (540), groupHybridWeapon 74 (410),
/// groupMissileLauncher 56 (448), groupMissileLauncherAssault 511 (449),
/// ...Citadel 524 (451), ...Cruise 506 (452), ...Defender 512 (453), ...Heavy 510
/// (454), ...HeavyAssault 771 (455), ...Rocket 507 (456), ...Siege 508 (457),
/// ...Standard 509 (459).
pub(crate) const GROUPABLE_GROUPS: [u32; 13] = [53, 55, 74, 56, 511, 524, 506, 512, 510, 771, 507, 508, 509];
/// `GROUPALL_THROTTLE_TIMER = 2 * const.SEC` (00612:7): Group All and Ungroup All
/// per ship. The server's own throttle and its `remainingTime` in seconds are a
/// reconstruction (root Q3).
pub(crate) const GROUP_ALL_THROTTLE: Duration = Duration::from_secs(2);

/// One ship's weapon banks: each master and its slaves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WeaponBanks {
    banks: BTreeMap<u64, BTreeSet<u64>>,
}
impl WeaponBanks {
    /// From stored rows `(slave, master)`.
    pub(crate) fn from_rows(rows: &[(u64, u64)]) -> Self {
        let mut banks: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for &(slave, master) in rows {
            banks.entry(master).or_default().insert(slave);
        }
        Self { banks }
    }
    /// The rows to store, `(slave, master)` by master then slave.
    pub(crate) fn rows(&self) -> Vec<(u64, u64)> {
        self.banks.iter().flat_map(|(&master, slaves)| slaves.iter().map(move |&slave| (slave, master))).collect()
    }
    /// The bank `module` is in, by its master (itself when it heads one).
    pub(crate) fn master_of(&self, module: u64) -> Option<u64> {
        if self.banks.contains_key(&module) {
            return Some(module);
        }
        self.banks.iter().find(|(_, slaves)| slaves.contains(&module)).map(|(&master, _)| master)
    }
    /// Every bank: its master and slaves.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, &BTreeSet<u64>)> {
        self.banks.iter().map(|(&master, slaves)| (master, slaves))
    }
    /// A bank's members, master first (a module in no bank alone).
    pub(crate) fn members(&self, master: u64) -> Vec<u64> {
        std::iter::once(master).chain(self.banks.get(&master).into_iter().flatten().copied()).collect()
    }
    /// The rows `other` removes and adds against these banks.
    pub(crate) fn diff(&self, other: &Self) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
        let (before, after): (BTreeSet<_>, BTreeSet<_>) = (self.rows().into_iter().collect(), other.rows().into_iter().collect());
        (before.difference(&after).copied().collect(), after.difference(&before).copied().collect())
    }
    /// Take `module` out of its bank. A bank left without slaves is gone; a master
    /// taken out leaves its slaves banked under the lowest-flag one while two remain
    /// (reconstruction: only a stale client names a master here).
    fn remove(&mut self, module: u64, flag_of: impl Fn(u64) -> u32) {
        if let Some(slaves) = self.banks.remove(&module) {
            let mut rest: Vec<u64> = slaves.into_iter().collect();
            rest.sort_by_key(|id| flag_of(*id));
            if let [master, slaves @ ..] = rest.as_slice()
                && !slaves.is_empty()
            {
                self.banks.insert(*master, slaves.iter().copied().collect());
            }
            return;
        }
        if let Some(master) = self.master_of(module) {
            let slaves = self.banks.get_mut(&master).expect("bank of its master");
            slaves.remove(&module);
            if slaves.is_empty() {
                self.banks.remove(&master);
            }
        }
    }
    fn join(&mut self, master: u64, module: u64) {
        self.banks.entry(master).or_default().insert(module);
    }
}

/// A fitted module as grouping sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BankModule {
    pub id: u64,
    pub type_id: u32,
    pub group_id: u32,
    pub flag: u32,
    pub online: bool,
    pub damage: f64,
    /// A charge loaded in space is not ready yet.
    pub loading: bool,
    /// The slot's charge: its type and quantity (one for a crystal or script).
    pub charge: Option<(u32, u64)>,
}
impl BankModule {
    fn groupable(&self) -> bool {
        flags::rack_of(self.flag) == Some(Rack::High) && GROUPABLE_GROUPS.contains(&self.group_id)
    }
}
/// The fitted modules of a snapshot as grouping sees them, at simulation time `at`.
pub(crate) fn bank_view(
    types: &crate::static_catalog::InventoryTypeCatalog,
    snapshot: &DockedDogmaSnapshot,
    at: i64,
) -> Result<Vec<BankModule>> {
    let mut modules = Vec::new();
    for item in &snapshot.ship_items {
        let Some(state) = crate::dogma_service::module_state(snapshot, item.item.id) else { continue };
        let charge = snapshot
            .ship_items
            .iter()
            .find(|c| c.flag_id == item.flag_id && c.item.id != item.item.id)
            .map(|c| -> Result<(u32, u64)> { Ok((u32::try_from(c.item.type_id)?, c.item.quantity)) })
            .transpose()?;
        modules.push(BankModule {
            id: item.item.id,
            type_id: u32::try_from(item.item.type_id)?,
            group_id: types.classify(item.item.type_id)?.group_id,
            flag: item.flag_id,
            online: state.online,
            damage: state.damage,
            loading: state.ready_at.is_some_and(|ready| ready > at),
            charge,
        });
    }
    Ok(modules)
}

/// The seven grouping calls, by the IDs they name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BankRequest {
    /// `LinkWeapons(shipID, masterID, moduleID)`.
    Link { master: u64, module: u64 },
    /// `MergeModuleGroups(shipID, masterID, otherMasterID)`.
    Merge { master: u64, other: u64 },
    /// `PeelAndLink(shipID, masterID, otherMasterID)`.
    Peel { master: u64, other: u64 },
    /// `UnlinkModule(shipID, masterID)`.
    Unlink { master: u64 },
    /// `DestroyWeaponBank(shipID, masterID)`.
    Destroy { master: u64 },
    /// `LinkAllWeapons(shipID)`.
    LinkAll,
    /// `UnlinkAllModules(shipID)`.
    UnlinkAll,
}
impl BankRequest {
    fn throttled(self) -> bool {
        matches!(self, Self::LinkAll | Self::UnlinkAll)
    }
    /// The refusal of this call when a module it touches runs (which
    /// of the two "ungroup active" keys goes with which call is a reconstruction,
    /// `Unlink` for `UnlinkModule`).
    fn active_refusal(self) -> BankRefusal {
        match self {
            Self::Link { .. } | Self::Merge { .. } | Self::LinkAll => BankRefusal::LinkActive,
            Self::Unlink { .. } => BankRefusal::UnlinkActive,
            Self::Peel { .. } | Self::Destroy { .. } | Self::UnlinkAll => BankRefusal::UngroupActive,
        }
    }
}
/// What a grouping call replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BankReply {
    /// The ship's whole bank map (`info`).
    Info,
    /// The peeled slave's item ID (`UnlinkModule`).
    Slave(u64),
    /// None (`DestroyWeaponBank`; the client ignores it).
    Nothing,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BankPlan {
    pub after: WeaponBanks,
    pub reply: BankReply,
}
/// A refused grouping call: the client's own message keys.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BankRefusal {
    /// A shape no client UI sends (another ship, a module not fitted to it, not a
    /// groupable high-slot module, two types): a protocol refusal.
    Invalid,
    NotOnline,
    Damaged,
    Loading,
    ChargesDiffer,
    AlreadyBanked,
    Unsuccessful,
    UngroupLoading,
    /// In space, a module the call touches is running or loading.
    LinkActive,
    UnlinkActive,
    UngroupActive,
    StopSpamming { remaining_seconds: f64 },
}
impl BankRefusal {
    pub(crate) fn user_error(self) -> Result<UserError> {
        let key = match self {
            Self::Invalid => anyhow::bail!("an invalid grouping call has no message"),
            Self::NotOnline => "CantLinkModuleNotOnline",
            Self::Damaged => "CantLinkModuleDamaged",
            Self::Loading => "CantLinkModuleLoading",
            Self::ChargesDiffer => "CantLinkAmmoInWeapon",
            Self::AlreadyBanked => "ModuleAlreadyBanked",
            Self::Unsuccessful => "UnlinkingUnsuccessful",
            Self::UngroupLoading => "CantUngroupModuleLoading",
            Self::LinkActive => "CantLinkModuleActive",
            Self::UnlinkActive => "CantUnlinkModuleActive",
            Self::UngroupActive => "CantUngroupModuleActive",
            Self::StopSpamming { remaining_seconds } => {
                let params = MessageParams::new(&[("remainingTime", P::float(remaining_seconds))])?;
                return Ok(UserError::new(UserErrorCode::Named("LinkAllStopSpamming"), UserErrorArgs::Params(params))?);
            }
        };
        Ok(UserError::new(UserErrorCode::Named(key), UserErrorArgs::None)?)
    }
}

/// The grouping checks over every member of a resulting bank, rule by
/// rule (the first failure refuses the call): groupable high-slot modules of one
/// type, online, undamaged, not loading, equally charged (root Q1: the same charge
/// type and quantity, or all empty).
fn check_link(members: &[&BankModule]) -> std::result::Result<(), BankRefusal> {
    let Some(first) = members.first() else { return Err(BankRefusal::Invalid) };
    if members.iter().any(|m| !m.groupable() || m.type_id != first.type_id) {
        return Err(BankRefusal::Invalid);
    }
    if members.iter().any(|m| !m.online) {
        return Err(BankRefusal::NotOnline);
    }
    if members.iter().any(|m| m.damage != 0.0) {
        return Err(BankRefusal::Damaged);
    }
    if members.iter().any(|m| m.loading) {
        return Err(BankRefusal::Loading);
    }
    if members.iter().any(|m| m.charge != first.charge) {
        return Err(BankRefusal::ChargesDiffer);
    }
    Ok(())
}
/// The ungrouping check: no member is being loaded.
fn check_ungroup(members: &[&BankModule]) -> std::result::Result<(), BankRefusal> {
    if members.iter().any(|m| m.loading) {
        return Err(BankRefusal::UngroupLoading);
    }
    Ok(())
}

/// Plan one grouping call against the ship's fitted modules and banks.
/// The throttle (`LinkAll`, `UnlinkAll`) is the service's, before this; in space
/// the ship's system refuses a change touching a running module.
pub(crate) fn plan_banks(
    modules: &[BankModule],
    banks: &WeaponBanks,
    request: BankRequest,
) -> std::result::Result<BankPlan, BankRefusal> {
    let find = |id: u64| modules.iter().find(|m| m.id == id).ok_or(BankRefusal::Invalid);
    let flag_of = |id: u64| modules.iter().find(|m| m.id == id).map_or(u32::MAX, |m| m.flag);
    let resolve = |id: u64| banks.master_of(id).unwrap_or(id);
    let of = |ids: &[u64]| -> std::result::Result<Vec<&BankModule>, BankRefusal> { ids.iter().map(|id| find(*id)).collect() };
    // The highest-flag slave of a bank (which slave TQ peeled is not in the client:
    // a reconstruction).
    let highest_slave = |master: u64| banks.iter().find(|(m, _)| *m == master).and_then(|(_, slaves)| slaves.iter().copied().max_by_key(|id| flag_of(*id)));
    let mut after = banks.clone();
    let linked = |after: &WeaponBanks, master: u64| -> std::result::Result<(), BankRefusal> { check_link(&of(&after.members(master))?) };
    let reply = match request {
        BankRequest::Link { master, module } => {
            find(master)?;
            find(module)?;
            let master = resolve(master);
            if module == master || banks.master_of(module) == Some(master) {
                return Err(BankRefusal::AlreadyBanked);
            }
            // A banked module named here comes alone from a stale client.
            after.remove(module, flag_of);
            after.join(master, module);
            linked(&after, master)?;
            BankReply::Info
        }
        BankRequest::Merge { master, other } => {
            find(master)?;
            find(other)?;
            let (master, other) = (resolve(master), resolve(other));
            if master == other {
                return Err(BankRefusal::AlreadyBanked);
            }
            after.banks.remove(&other);
            for member in banks.members(other) {
                after.join(master, member);
            }
            linked(&after, master)?;
            BankReply::Info
        }
        BankRequest::Peel { master, other } => {
            find(master)?;
            find(other)?;
            let (master, other) = (resolve(master), resolve(other));
            if master == other {
                return Err(BankRefusal::AlreadyBanked);
            }
            let peeled = match highest_slave(other) {
                Some(slave) => {
                    check_ungroup(&of(&banks.members(other))?)?;
                    slave
                }
                None => other,
            };
            after.remove(peeled, flag_of);
            after.join(master, peeled);
            linked(&after, master)?;
            BankReply::Info
        }
        BankRequest::Unlink { master } => {
            let Some(slave) = highest_slave(master) else { return Err(BankRefusal::Unsuccessful) };
            check_ungroup(&of(&banks.members(master))?)?;
            after.remove(slave, flag_of);
            BankReply::Slave(slave)
        }
        BankRequest::Destroy { master } => {
            let master = resolve(master);
            if highest_slave(master).is_none() {
                return Err(BankRefusal::Unsuccessful);
            }
            check_ungroup(&of(&banks.members(master))?)?;
            after.banks.remove(&master);
            BankReply::Nothing
        }
        BankRequest::UnlinkAll => {
            let banked: Vec<u64> = banks.iter().flat_map(|(master, _)| banks.members(master)).collect();
            check_ungroup(&of(&banked)?)?;
            after = WeaponBanks::default();
            BankReply::Info
        }
        BankRequest::LinkAll => {
            // Per type: the online groupable high-slot modules (the client's
            // `GetGroupableTypes`, 00612:622-638) and every member of a bank of it.
            let mut by_type: BTreeMap<u32, Vec<&BankModule>> = BTreeMap::new();
            for module in modules {
                if module.groupable() && (module.online || banks.master_of(module.id).is_some()) {
                    by_type.entry(module.type_id).or_default().push(module);
                }
            }
            by_type.retain(|_, candidates| candidates.len() >= 2);
            for candidates in by_type.values_mut() {
                candidates.sort_by_key(|m| m.flag);
                check_link(candidates)?;
            }
            for candidates in by_type.values() {
                // The master of the type's largest bank (ties: lowest flag), else
                // the lowest-flag module: the client keys group numbers by master
                // (00612:682-698). A reconstruction.
                let master = banks
                    .iter()
                    .filter(|(master, _)| candidates.iter().any(|m| m.id == *master))
                    .max_by_key(|(master, slaves)| (slaves.len(), std::cmp::Reverse(flag_of(*master))))
                    .map_or(candidates[0].id, |(master, _)| master);
                for module in candidates {
                    after.banks.remove(&module.id);
                }
                after.banks.insert(master, candidates.iter().map(|m| m.id).filter(|id| *id != master).collect());
            }
            BankReply::Info
        }
    };
    Ok(BankPlan { after, reply })
}

/// `info`: `{masterID: [slaveIDs]}` of one ship, `{}` without banks
/// (`SetWeaponBanks` iterates `data.iteritems()` then each slave, 00260:641-650).
pub(crate) fn info_graph(banks: &WeaponBanks, limits: Limits) -> Result<Graph> {
    use crate::wire::Out;
    let id = |v: u64| -> Result<Out> { Ok(Out::Int(i64::try_from(v)?)) };
    let mut entries = Vec::new();
    for (master, slaves) in banks.iter() {
        entries.push((id(master)?, Out::List(slaves.iter().map(|s| id(*s)).collect::<Result<_>>()?)));
    }
    Ok(Out::Dict(entries).graph(limits)?)
}
/// `OnWeaponGroupDestroyed(shipID, masterID)`: a bank the client still holds is
/// gone (00612:676-680; `DogmaLocation.__notifyevents__`, marshal).
pub(crate) fn group_destroyed_event(ship: u64, master: u64, limits: Limits) -> Result<Arc<SelectedEvent>> {
    use crate::wire::Out;
    let graph = Out::Tuple(vec![Out::Int(i64::try_from(ship)?), Out::Int(i64::try_from(master)?)]).graph(limits)?;
    Ok(Arc::new(SelectedEvent { name: "OnWeaponGroupDestroyed", arguments: Arc::new(graph) }))
}

impl FittingService {
    /// One grouping call on the active ship `ship`.
    pub(crate) async fn banks(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        ship: u64,
        request: BankRequest,
    ) -> Result<ServiceReply> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity { character_id: expected.character_id, context_revision: expected.context_revision };
        let deadline = tokio::time::Instant::now() + super::CHUNK_DEADLINE;
        if request.throttled()
            && let Some(remaining) = self.group_all_wait(expected.character_id, ship, Instant::now())
        {
            // Seconds to one decimal, rounded up (root Q3, reconstruction).
            let remaining_seconds = (remaining.as_secs_f64() * 10.0).ceil() / 10.0;
            return Ok(ServiceReply::user_error(BankRefusal::StopSpamming { remaining_seconds }.user_error()?));
        }
        let this = Arc::new(self.clone());
        loop {
            if !session.selected_character()?.is_some_and(|current| Arc::ptr_eq(&current, expected)) {
                return Ok(ServiceReply::public_error(PublicError::Busy));
            }
            let capacity_revision = self.hub.capacity_revision();
            let (service, profile) = (Arc::clone(&this), Arc::clone(expected));
            let outcome = self
                .work
                .submit(move || -> Result<std::result::Result<Graph, Failure>> {
                    let prepared = service.dogma.fitting_state(&profile)?;
                    let snapshot = &prepared.snapshot;
                    if ship != snapshot.profile.ship_item_id {
                        return Ok(Err(Failure::Invalid));
                    }
                    let deps = service.dogma.dependencies();
                    let modules = bank_view(&deps.catalogs.types, snapshot, deps.clock.now()?)?;
                    let banks = WeaponBanks::from_rows(&snapshot.banks);
                    let plan = match plan_banks(&modules, &banks, request) {
                        Ok(plan) => plan,
                        Err(BankRefusal::Invalid) => return Ok(Err(Failure::Invalid)),
                        Err(refusal) => return Ok(Err(Failure::Banks(refusal))),
                    };
                    let (removed, added) = banks.diff(&plan.after);
                    if !(removed.is_empty() && added.is_empty()) {
                        // In space the system owns what runs: it takes the change
                        // first, or refuses it while a module it touches runs or
                        // loads.
                        let space = service.dogma.space();
                        let affected: Vec<u64> = removed.iter().chain(&added).flat_map(|(slave, master)| [*slave, *master]).collect();
                        if let Some(space) = &space
                            && !space.set_banks_blocking(&profile, plan.after.clone(), affected, true)?
                        {
                            return Ok(Err(Failure::Banks(request.active_refusal())));
                        }
                        let commit = BankCommit { base_data_revision: snapshot.profile.data_revision, ship, removed, added };
                        let request = crate::item_move_service::move_request(&profile, &deps.clock)?;
                        // The reply carries the banks; nothing else is published.
                        let committed = match service.storage.commit_weapon_banks(request, commit, |_| Ok(())) {
                            Ok((committed, ())) => committed,
                            Err(error) => {
                                // Not committed: the system goes back to the banks
                                // storage still has.
                                if let Some(space) = &space {
                                    space.set_banks_blocking(&profile, banks, Vec::new(), false)?;
                                }
                                return Ok(Err(Failure::Storage(error)));
                            }
                        };
                        service.dogma.adopt_banks(&prepared, &committed, plan.after.rows())?;
                    }
                    Ok(Ok(match plan.reply {
                        BankReply::Info => info_graph(&plan.after, service.limits)?,
                        BankReply::Slave(slave) => Graph { root: 0, nodes: vec![Value::Int(i64::try_from(slave)?)] },
                        BankReply::Nothing => Graph { root: 0, nodes: vec![Value::None] },
                    }))
                })?
                .await??;
            match outcome {
                Ok(graph) => {
                    if request.throttled() {
                        self.group_all.insert(expected.character_id, (ship, Instant::now()));
                    }
                    return Ok(ServiceReply::graph(Arc::new(graph)));
                }
                Err(failure) => {
                    if let Some(reply) = self.failure_reply(failure, identity, selected, deadline, capacity_revision).await? {
                        return Ok(reply);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(ServiceReply::public_error(PublicError::Busy));
            }
        }
    }
    /// How long this pilot's ship still waits for another Group All or Ungroup All.
    fn group_all_wait(&self, character: u64, ship: u64, now: Instant) -> Option<Duration> {
        throttle_wait(self.group_all.get(character), ship, now)
    }
}
/// The wait left after the last accepted Group All or Ungroup All `last` (its ship
/// and when) for another on `ship` at `now`.
fn throttle_wait(last: Option<(u64, Instant)>, ship: u64, now: Instant) -> Option<Duration> {
    let (last_ship, at) = last?;
    let waited = now.saturating_duration_since(at);
    (last_ship == ship && waited < GROUP_ALL_THROTTLE).then(|| GROUP_ALL_THROTTLE - waited)
}

/// A ship's banks after a fitting change: the masters whose bank an unfit or move
/// of a member clears, first-named first.
pub(crate) fn cleared_by(banks: &WeaponBanks, moved: impl IntoIterator<Item = u64>) -> Vec<u64> {
    let mut cleared = Vec::new();
    for module in moved {
        if let Some(master) = banks.master_of(module)
            && !cleared.contains(&master)
        {
            cleared.push(master);
        }
    }
    cleared
}

/// The members a charge load names: each module's whole bank in flag order, each
/// bank once (the client loads through the master, 00612:788-827).
pub(crate) fn load_groups(banks: &WeaponBanks, named: &[u64], flag_of: impl Fn(u64) -> Option<u32>) -> Result<Vec<Vec<u64>>> {
    let mut groups: Vec<Vec<u64>> = Vec::new();
    for &module in named {
        if groups.iter().any(|group| group.contains(&module)) {
            continue;
        }
        let Some(master) = banks.master_of(module) else {
            groups.push(vec![module]);
            continue;
        };
        let mut members = Vec::new();
        for member in banks.members(master) {
            members.push((flag_of(member).context("banked module not fitted")?, member));
        }
        members.sort_unstable();
        groups.push(members.into_iter().map(|(_, member)| member).collect());
    }
    Ok(groups)
}

#[cfg(test)]
mod tests;
