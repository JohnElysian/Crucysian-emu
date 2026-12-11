//! The dogma side of a fitting change: the world entries of fitted items, the
//! changes that start or stop their effects, the attribute deltas the client is
//! told of, and the overload rule. Pure computations over a world and catalogs.
use crate::dogma_service::{
    CatalogBundle, DogmaItemFacts, DogmaWorld, EffectEnvironment, EffectKind, FittingChange,
    ModifierPlan,
};
use anyhow::{Result, ensure};
use crucysian_storage::dogma::DogmaAttributeDelta;
use std::{collections::BTreeSet, sync::Arc};

/// Target `isOnline` and `damage` (dgmAttributeTypes 2, 3).
pub(crate) const IS_ONLINE: u32 = 2;
pub(crate) const DAMAGE: u32 = 3;
/// cpuOutput 48, cpuLoad 49, cpu 50; powerOutput 11, powerLoad 15, power 30.
pub(crate) const CPU_OUTPUT: u32 = 48;
pub(crate) const CPU_LOAD: u32 = 49;
pub(crate) const CPU: u32 = 50;
pub(crate) const POWER_OUTPUT: u32 = 11;
pub(crate) const POWER_LOAD: u32 = 15;
pub(crate) const POWER: u32 = 30;

pub(crate) type StartedEffect = (EffectEnvironment, u32, EffectKind, Arc<[ModifierPlan]>);

/// One fitted item's world entry and its effects. `online` starts its online
/// effects too; `other` is its slot's other item (00678:7-16).
#[allow(clippy::too_many_arguments)]
pub(crate) fn fitted_entry(
    catalogs: &CatalogBundle,
    character: u64,
    ship: u64,
    item_id: u64,
    type_id: u32,
    instance: Vec<(u32, f64)>,
    online: bool,
    other: Option<u64>,
) -> Result<(DogmaItemFacts, Vec<StartedEffect>)> {
    let facts = catalogs.metadata.world_type(&catalogs.types, &catalogs.dogma, type_id)?;
    let compiled = catalogs.compile_type(type_id)?;
    let environment = EffectEnvironment { item: item_id, character, ship: Some(ship), target: None, other };
    let effects = compiled
        .iter()
        .filter(|effect| effect.kind == EffectKind::Passive || online)
        .map(|effect| (environment, effect.effect_id, effect.kind, effect.plans.as_slice().into()))
        .collect();
    Ok((
        DogmaItemFacts {
            item_id,
            type_id,
            owner_id: character,
            fitted_location: Some(ship),
            group_id: facts.kind.group_id,
            category_id: facts.kind.category_id,
            required_skills: facts.required_skills.clone(),
            instance_attributes: instance,
        },
        effects,
    ))
}
/// A fitted module's instance values (00260:59-78).
pub(crate) fn module_instance(online: bool, damage: f64) -> Vec<(u32, f64)> {
    vec![(IS_ONLINE, if online { 1.0 } else { 0.0 }), (DAMAGE, damage)]
}
/// Starting (or stopping) a module's online effects: effect 16 and every
/// category-4 effect of its type (00260:437-447, 525-533), with its `isOnline`.
pub(crate) fn online_change(
    catalogs: &CatalogBundle,
    world: &DogmaWorld,
    environment: EffectEnvironment,
    type_id: u32,
    online: bool,
    damage: f64,
) -> Result<FittingChange> {
    let compiled = catalogs.compile_type(type_id)?;
    let online_effects = compiled.iter().filter(|e| e.kind == EffectKind::Online);
    let mut change = FittingChange {
        instance_values: vec![(environment.item, module_instance(online, damage))],
        ..FittingChange::default()
    };
    if online {
        change.add_effects = online_effects
            .map(|e| (environment, e.effect_id, e.kind, e.plans.as_slice().into()))
            .collect();
    } else {
        let started: BTreeSet<u32> = world
            .online_effects()
            .into_iter()
            .filter(|key| key.item_id == environment.item)
            .map(|key| key.effect_id)
            .collect();
        change.remove_effects = online_effects
            .filter(|e| started.contains(&e.effect_id))
            .map(|e| (environment.item, e.effect_id))
            .collect();
    }
    Ok(change)
}
/// Every value that differs between the two worlds on items in both: what the
/// client's godma is told after the change (00612:134-142).
pub(crate) fn attribute_deltas(
    before: &DogmaWorld,
    after: &DogmaWorld,
    items: impl IntoIterator<Item = u64>,
) -> Result<Vec<DogmaAttributeDelta>> {
    let mut deltas = Vec::new();
    for item in items {
        if !before.contains(item) || !after.contains(item) {
            continue;
        }
        let attributes: BTreeSet<u32> = before
            .affected_attribute_ids(item)
            .chain(after.affected_attribute_ids(item))
            .chain([IS_ONLINE])
            .collect();
        for attribute in attributes {
            let (old_value, new_value) = (before.attribute(item, attribute)?, after.attribute(item, attribute)?);
            ensure!(old_value.is_finite() && new_value.is_finite(), "non-finite fitting attribute");
            if old_value != new_value {
                deltas.push(DogmaAttributeDelta { item_id: item, attribute_id: attribute, old_value, new_value });
            }
        }
    }
    Ok(deltas)
}
/// `CheckShipOnlineModules` (00260:823-895): while power or CPU usage exceeds 1.0,
/// the online module using the most of the more overused resource goes offline
/// (power first when `powerUsage > 1 and (cpuUsage <= 1 or powerUsage >
/// cpuUsage)`). Returns the modules taken offline, in order, and the world after.
pub(crate) fn offline_overloaded(
    catalogs: &CatalogBundle,
    world: DogmaWorld,
    ship: u64,
    character: u64,
    online: &[(u64, u32, Option<u64>, f64)],
) -> Result<(Vec<u64>, DogmaWorld)> {
    let mut world = world;
    let mut offlined = Vec::new();
    loop {
        let usage = |load: u32, output: u32| -> Result<f64> {
            let output = world.attribute(ship, output)?;
            let load = world.attribute(ship, load)?;
            Ok(if output > 0.0 { load / output } else if load > 0.0 { f64::INFINITY } else { 0.0 })
        };
        let (cpu, power) = (usage(CPU_LOAD, CPU_OUTPUT)?, usage(POWER_LOAD, POWER_OUTPUT)?);
        if cpu <= 1.0 && power <= 1.0 {
            return Ok((offlined, world));
        }
        let resource = if power > 1.0 && (cpu <= 1.0 || power > cpu) { POWER } else { CPU };
        let mut chosen: Option<(f64, u64, u32, Option<u64>, f64)> = None;
        for &(module, type_id, other, damage) in online {
            if offlined.contains(&module) {
                continue;
            }
            let used = world.attribute(module, resource)?;
            if chosen.is_none_or(|c| used > c.0) {
                chosen = Some((used, module, type_id, other, damage));
            }
        }
        let Some((_, module, type_id, other, damage)) = chosen else {
            return Ok((offlined, world));
        };
        let environment = EffectEnvironment { item: module, character, ship: Some(ship), target: None, other };
        let change = online_change(catalogs, &world, environment, type_id, false, damage)?;
        world = world.with_fitting(&change)?;
        offlined.push(module);
    }
}

/// Whether the hull's CPU or power load exceeds its output.
pub(crate) fn overloaded(world: &DogmaWorld, ship: u64) -> Result<bool> {
    Ok(world.attribute(ship, CPU_LOAD)? > world.attribute(ship, CPU_OUTPUT)?
        || world.attribute(ship, POWER_LOAD)? > world.attribute(ship, POWER_OUTPUT)?)
}
/// The stored-online modules of a snapshot: (module, type, slot's other item, damage).
pub(crate) fn online_modules(
    snapshot: &crucysian_storage::dogma::DockedDogmaSnapshot,
) -> Result<Vec<(u64, u32, Option<u64>, f64)>> {
    snapshot
        .module_states
        .iter()
        .filter(|state| state.online)
        .map(|state| {
            let item = snapshot
                .ship_items
                .iter()
                .find(|i| i.item.id == state.module_id)
                .ok_or_else(|| anyhow::anyhow!("online module missing"))?;
            Ok((
                state.module_id,
                u32::try_from(item.item.type_id)?,
                crate::dogma_service::slot_other(snapshot, item),
                state.damage,
            ))
        })
        .collect()
}
/// Boarding (C.3, 00260:205-237): the stored-online modules come online again in
/// flag order, and one that no longer fits the hull's CPU or power stays offline,
/// silently (00260:1340-1341). None when they all fit; otherwise the modules left
/// offline and the world after.
pub(crate) fn reonline_in_flag_order(
    catalogs: &CatalogBundle,
    world: &DogmaWorld,
    snapshot: &crucysian_storage::dogma::DockedDogmaSnapshot,
) -> Result<Option<(Vec<u64>, DogmaWorld)>> {
    let (character, ship) = (snapshot.profile.character_id, snapshot.profile.ship_item_id);
    if !overloaded(world, ship)? {
        return Ok(None);
    }
    let mut online = online_modules(snapshot)?;
    // ship_items are in flag order; keep that order.
    online.sort_by_key(|module| snapshot.ship_items.iter().position(|i| i.item.id == module.0));
    let environment = |module: u64, other| EffectEnvironment { item: module, character, ship: Some(ship), target: None, other };
    let mut current = world.with_fitting(&FittingChange::default())?;
    for &(module, type_id, other, damage) in &online {
        let change = online_change(catalogs, &current, environment(module, other), type_id, false, damage)?;
        current = current.into_fitted(&change)?;
    }
    let mut offline = Vec::new();
    for &(module, type_id, other, damage) in &online {
        if super::online::resource_refusal(&current, ship, module, type_id)?.is_none() {
            let change = online_change(catalogs, &current, environment(module, other), type_id, true, damage)?;
            current = current.into_fitted(&change)?;
        } else {
            offline.push(module);
        }
    }
    Ok(Some((offline, current)))
}

/// A module's started effects again, with a new other item: its loaded charge, or
/// none (00678:7-16). Its passive effects always, its online ones while online.
pub(crate) fn reattach(
    catalogs: &CatalogBundle,
    world: &DogmaWorld,
    character: u64,
    ship: u64,
    module: u64,
    type_id: u32,
    online: bool,
    other: Option<u64>,
) -> Result<FittingChange> {
    let started: BTreeSet<u32> = world
        .passive_effects()
        .into_iter()
        .chain(world.online_effects())
        .filter(|key| key.item_id == module)
        .map(|key| key.effect_id)
        .collect();
    let compiled = catalogs.compile_type(type_id)?;
    let environment = EffectEnvironment { item: module, character, ship: Some(ship), target: None, other };
    Ok(FittingChange {
        remove_effects: started.iter().map(|effect| (module, *effect)).collect(),
        add_effects: compiled
            .iter()
            .filter(|effect| effect.kind == EffectKind::Passive || online)
            .map(|effect| (environment, effect.effect_id, effect.kind, effect.plans.as_slice().into()))
            .collect(),
        ..FittingChange::default()
    })
}
