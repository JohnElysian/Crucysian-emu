//! Source-shaped Godma projection from a complete rookie snapshot.
//! The outer KeyVals and instance lists are explicit project wire policy.
use super::{DogmaDependencies, PreparedDockedDogma};
use anyhow::{Context, Result, ensure};
use crucysian_protocol::{Graph, Limits, NodeId, Value, encode_legacy};
use crucysian_storage::{Item, dogma::charges::StoredPassiveEffect, inventory::InventoryItem};

fn push(g: &mut Graph, value: Value, limits: Limits) -> Result<NodeId> {
    ensure!(g.nodes.len() < limits.nodes, "dogma wire node budget");
    let id = g.nodes.len();
    g.nodes.push(value);
    Ok(id)
}
fn number(g: &mut Graph, value: u64, limits: Limits) -> Result<NodeId> {
    push(g, Value::Int(i64::try_from(value)?), limits)
}
// The native character sheet passes skillLevel to xrange, which requires an
// integer. Other Dogma attributes retain their existing floating-point shape.
fn attribute_scalar(attribute_id: u32, value: f64) -> Result<Value> {
    ensure!(value.is_finite(), "non-finite dogma output");
    if attribute_id == 280 {
        ensure!(
            (0.0..=5.0).contains(&value) && value.fract() == 0.0,
            "invalid skill level dogma output"
        );
        Ok(Value::Int(value as i64))
    } else {
        Ok(Value::Float(value))
    }
}
fn attribute_change(
    g: &mut Graph,
    character: u64,
    at: i64,
    delta: &crucysian_storage::dogma::DogmaAttributeDelta,
    limits: Limits,
) -> Result<NodeId> {
    let name = push(g, Value::Bytes(b"OnModuleAttributeChange".to_vec()), limits)?;
    let owner = number(g, character, limits)?;
    let item = number(g, delta.item_id, limits)?;
    let attribute = number(g, u64::from(delta.attribute_id), limits)?;
    let time = push(g, Value::Int(at), limits)?;
    let new = push(
        g,
        attribute_scalar(delta.attribute_id, delta.new_value)?,
        limits,
    )?;
    let old = push(
        g,
        attribute_scalar(delta.attribute_id, delta.old_value)?,
        limits,
    )?;
    push(
        g,
        Value::Tuple(vec![name, owner, item, attribute, time, new, old]),
        limits,
    )
}
fn none(g: &mut Graph, limits: Limits) -> Result<NodeId> {
    push(g, Value::None, limits)
}
fn kv(g: &mut Graph, fields: Vec<(&[u8], NodeId)>, limits: Limits) -> Result<NodeId> {
    ensure!(
        fields.len() <= limits.container_items,
        "dogma KeyVal budget"
    );
    let mut state = Vec::new();
    for (name, value) in fields {
        let key = push(g, Value::Bytes(name.to_vec()), limits)?;
        state.push((key, value));
    }
    let state = push(g, Value::Dict(state), limits)?;
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()), limits)?;
    push(g, Value::Instance { class, state }, limits)
}

/// Immutable names shared only inside this reply graph. Each item still owns
/// a separate instance, state dictionary, row, attributes, effects and time.
struct ItemInfoShape {
    class: NodeId,
    keys: [NodeId; 5],
}
impl ItemInfoShape {
    fn new(g: &mut Graph, limits: Limits) -> Result<Self> {
        ensure!(limits.container_items >= 5, "dogma KeyVal budget");
        let mut keys = [0; 5];
        for (key, name) in keys.iter_mut().zip([
            b"invItem".as_slice(),
            b"itemID",
            b"attributes",
            b"activeEffects",
            b"time",
        ]) {
            *key = push(g, Value::Bytes(name.to_vec()), limits)?;
        }
        let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()), limits)?;
        Ok(Self { class, keys })
    }
}
/// `skill_points` is set for a skill item: its trained points come from the
/// snapshot, never from a (possibly reused) world (see `DogmaWorldCache`).
#[allow(clippy::too_many_arguments)]
fn attribute_dict(
    g: &mut Graph,
    prepared: &PreparedDockedDogma,
    item: u64,
    type_id: u32,
    extras: &[u32],
    skill_points: Option<f64>,
    deps: &DogmaDependencies,
    at: i64,
    limits: Limits,
) -> Result<NodeId> {
    let type_attributes = deps.catalogs.dogma.type_attributes(type_id)?;
    // Target type rows and world modifiers are already in attribute order.
    // Every caller's explicit extras are sorted too; merge without two scratch
    // vectors or sorting every skill's dictionary on every reply.
    ensure!(
        extras.windows(2).all(|pair| pair[0] < pair[1]),
        "unordered dogma extra attributes"
    );
    let ids = sorted_union(
        type_attributes.iter().map(|value| value.attribute_id),
        prepared.world.affected_attribute_ids(item),
        extras.iter().copied(),
    );
    let mut result = Vec::with_capacity(type_attributes.len() + extras.len());
    let mut values = prepared.world.values();
    let booster = prepared
        .snapshot
        .boosters
        .iter()
        .find(|booster| booster.item_id == item);
    for id in ids {
        ensure!(
            result.len() < limits.container_items,
            "dogma attribute dictionary budget"
        );
        if id == super::EXPIRY_TIME_ATTRIBUTE
            && let Some(booster) = booster
        {
            let key = number(g, u64::from(id), limits)?;
            let value = push(g, Value::Int(i64::try_from(booster.expiry_filetime)?), limits)?;
            result.push((key, value));
            continue;
        }
        let value = if id == super::SKILL_POINTS_ATTRIBUTE
            && let Some(points) = skill_points
        {
            points
        } else if item == prepared.snapshot.profile.ship_item_id {
            match id {
                2 => {
                    if prepared.snapshot.ship_condition.online {
                        1.0
                    } else {
                        0.0
                    }
                }
                3 => prepared.snapshot.ship_condition.hull_damage,
                266 => prepared.snapshot.ship_condition.armor_damage,
                1168 => {
                    if prepared.snapshot.ship_condition.incapacitated {
                        1.0
                    } else {
                        0.0
                    }
                }
                18 | 264 => prepared
                    .charges
                    .samples
                    .iter()
                    .find(|c| c.spec.charge_attribute == id)
                    .context("stored ship charge missing")?
                    .value_at(at)?,
                _ => values.attribute(item, id)?,
            }
        } else {
            values.attribute(item, id)?
        };
        let key = number(g, u64::from(id), limits)?;
        let value = push(g, attribute_scalar(id, value)?, limits)?;
        result.push((key, value));
    }
    push(g, Value::Dict(result), limits)
}

fn sorted_union(
    a: impl Iterator<Item = u32>,
    b: impl Iterator<Item = u32>,
    c: impl Iterator<Item = u32>,
) -> impl Iterator<Item = u32> {
    let (mut a, mut b, mut c) = (a.peekable(), b.peekable(), c.peekable());
    std::iter::from_fn(move || {
        let id = [a.peek(), b.peek(), c.peek()]
            .into_iter()
            .flatten()
            .copied()
            .min()?;
        while a.peek() == Some(&id) {
            a.next();
        }
        while b.peek() == Some(&id) {
            b.next();
        }
        while c.peek() == Some(&id) {
            c.next();
        }
        Some(id)
    })
}
fn active_dict(
    g: &mut Graph,
    effects: &[StoredPassiveEffect],
    online: &[(u32, i64)],
    character_id: u64,
    ship_id: u64,
    item: u64,
    limits: Limits,
) -> Result<NodeId> {
    // Stored passives arrive in key order (storage read_passives: ORDER BY
    // item_id, effect_id), so one item's effects are one contiguous slice. An
    // online module's online effects follow, started when it came online (B.5).
    let start = effects.partition_point(|e| e.key.item_id < item);
    let end = start + effects[start..].partition_point(|e| e.key.item_id == item);
    let started = effects[start..end]
        .iter()
        .map(|e| (e.key.effect_id, e.started_at))
        .chain(online.iter().copied());
    let mut entries = Vec::new();
    for (effect_id, started_at) in started {
        ensure!(
            entries.len() < limits.container_items,
            "dogma effect dictionary budget"
        );
        let key = number(g, u64::from(effect_id), limits)?;
        let actor = number(g, item, limits)?;
        let character = number(g, character_id, limits)?;
        let ship = number(g, ship_id, limits)?;
        let target = none(g, limits)?;
        let other = none(g, limits)?;
        let area = push(g, Value::List(vec![]), limits)?;
        let effect_id = number(g, u64::from(effect_id), limits)?;
        let started = push(g, Value::Int(started_at), limits)?;
        let duration = push(g, Value::Int(-1), limits)?;
        let repeat = push(g, Value::Int(0), limits)?;
        let seed = none(g, limits)?;
        let data = push(
            g,
            Value::Tuple(vec![
                actor, character, ship, target, other, area, effect_id, started, duration, repeat,
                seed,
            ]),
            limits,
        )?;
        entries.push((key, data));
    }
    push(g, Value::Dict(entries), limits)
}
#[allow(clippy::too_many_arguments)]
fn item_info(
    g: &mut Graph,
    shape: &ItemInfoShape,
    prepared: &PreparedDockedDogma,
    item: u64,
    type_id: u32,
    row: NodeId,
    extras: &[u32],
    skill_points: Option<f64>,
    deps: &DogmaDependencies,
    at: i64,
    limits: Limits,
) -> Result<NodeId> {
    let attributes = attribute_dict(
        g,
        prepared,
        item,
        type_id,
        extras,
        skill_points,
        deps,
        at,
        limits,
    )?;
    let online: Vec<(u32, i64)> = match super::module_state(&prepared.snapshot, item) {
        Some(state) if state.online => prepared
            .world
            .online_effects()
            .into_iter()
            .filter(|key| key.item_id == item)
            .map(|key| (key.effect_id, state.online_since.unwrap_or(at)))
            .collect(),
        _ => Vec::new(),
    };
    let effects = active_dict(
        g,
        &prepared.charges.passive_effects,
        &online,
        prepared.snapshot.profile.character_id,
        prepared.snapshot.profile.ship_item_id,
        item,
        limits,
    )?;
    let time = push(g, Value::Int(at), limits)?;
    item_info_keyval(g, shape, item, row, attributes, effects, time, limits)
}
fn item_info_keyval(
    g: &mut Graph,
    shape: &ItemInfoShape,
    item: u64,
    row: NodeId,
    attributes: NodeId,
    effects: NodeId,
    time: NodeId,
    limits: Limits,
) -> Result<NodeId> {
    // Both the DBRow and this field are derived from the same canonical item
    // selected by the caller. UpdateItem reads infoz.itemID even for ordinary
    // (non-sublocation) inventory items.
    let item_id = number(g, item, limits)?;
    ensure!(
        limits.container_items >= shape.keys.len(),
        "dogma KeyVal budget"
    );
    let fields = shape
        .keys
        .into_iter()
        .zip([row, item_id, attributes, effects, time])
        .collect();
    let state = push(g, Value::Dict(fields), limits)?;
    push(
        g,
        Value::Instance {
            class: shape.class,
            state,
        },
        limits,
    )
}
struct ShipInstance {
    ship: u64,
    online: bool,
    hull_damage: f64,
    capacitor: f64,
    skill_points: f64,
    armor_damage: f64,
    shield: f64,
    incapacitated: bool,
}
/// One instance row in `dgmAttributesByIdx` order (01750:3720-3726): itemID,
/// isOnline, damage, charge, skillPoints, armorDamage, shieldCharge, incapacitated.
fn instance_row(g: &mut Graph, source: &ShipInstance, limits: Limits) -> Result<(NodeId, NodeId)> {
    let item = number(g, source.ship, limits)?;
    let online = push(g, Value::Bool(source.online), limits)?;
    let damage = push(g, Value::Float(source.hull_damage), limits)?;
    let capacitor = push(g, Value::Float(source.capacitor), limits)?;
    let sp = push(g, Value::Float(source.skill_points), limits)?;
    let armor = push(g, Value::Float(source.armor_damage), limits)?;
    let shield = push(g, Value::Float(source.shield), limits)?;
    let incap = push(g, Value::Bool(source.incapacitated), limits)?;
    let instance = push(
        g,
        Value::List(vec![
            item, online, damage, capacitor, sp, armor, shield, incap,
        ]),
        limits,
    )?;
    Ok((number(g, source.ship, limits)?, instance))
}
/// `shipState`: the instance rows of the hull and of each fitted module and
/// crystal (00612:255-267; zeros where the base `fakeInstanceRow` has them,
/// 00260:76-78), the flag-quantity rows of loaded ammunition (00612:182-185,
/// 00260:129-131), and the weapon banks `{masterID: [slaveIDs]}` (`wbData`,
/// 00612:61-87, 00260:641-650).
fn ship_state(
    g: &mut Graph,
    source: &ShipInstance,
    fitted: &[InventoryItem],
    states: &[crucysian_storage::fitting::ModuleState],
    crystals: &std::collections::BTreeMap<u64, f64>,
    banks: &[(u64, u64)],
    limits: Limits,
) -> Result<NodeId> {
    let mut instances = vec![instance_row(g, source, limits)?];
    let mut quantities = Vec::new();
    for item in fitted {
        let state = states
            .binary_search_by_key(&item.item.id, |s| s.module_id)
            .ok()
            .map(|i| &states[i]);
        if state.is_none() && item.encoded_singleton == 0 {
            quantities.push((item.flag_id, flag_quantity_row(g, source.ship, item, limits)?));
            continue;
        }
        instances.push(instance_row(
            g,
            &ShipInstance {
                ship: item.item.id,
                online: state.is_some_and(|s| s.online),
                hull_damage: state.map_or_else(|| crystals.get(&item.item.id).copied().unwrap_or(0.0), |s| s.damage),
                capacitor: 0.0,
                skill_points: 0.0,
                armor_damage: 0.0,
                shield: 0.0,
                incapacitated: false,
            },
            limits,
        )?);
    }
    let instances = push(g, Value::Dict(instances), limits)?;
    let quantities = if quantities.is_empty() {
        push(g, Value::Dict(vec![]), limits)?
    } else {
        let mut by_flag = Vec::with_capacity(quantities.len());
        for (flag, row) in quantities {
            by_flag.push((number(g, u64::from(flag), limits)?, row));
        }
        let flags = push(g, Value::Dict(by_flag), limits)?;
        let ship = number(g, source.ship, limits)?;
        push(g, Value::Dict(vec![(ship, flags)]), limits)?
    };
    let banks = bank_info(g, banks, limits)?;
    push(g, Value::Tuple(vec![instances, quantities, banks]), limits)
}
/// A ship's weapon banks as the client keeps them, `{masterID: [slaveIDs]}` (`{}`
/// without banks), from the snapshot's `(slave, master)` rows by master.
fn bank_info(g: &mut Graph, banks: &[(u64, u64)], limits: Limits) -> Result<NodeId> {
    let mut entries = Vec::new();
    for bank in banks.chunk_by(|a, b| a.1 == b.1) {
        let master = number(g, bank[0].1, limits)?;
        let mut slaves = Vec::with_capacity(bank.len());
        for (slave, _) in bank {
            slaves.push(number(g, *slave, limits)?);
        }
        let slaves = push(g, Value::List(slaves), limits)?;
        entries.push((master, slaves));
    }
    push(g, Value::Dict(entries), limits)
}
/// One loaded charge as `util.Row(header=['locationID', 'flagID', 'typeID',
/// 'quantity'], line=[shipID, flagID, typeID, qty])`: the client reads indexes 0-2
/// and `.quantity` (00612:182-185, 00260:129-131; `util.Row`, 00390:22-35). The
/// first three column names are not read anywhere: a reconstruction (B-Q1).
fn flag_quantity_row(g: &mut Graph, ship: u64, item: &InventoryItem, limits: Limits) -> Result<NodeId> {
    let mut header = Vec::with_capacity(4);
    for name in [b"locationID".as_slice(), b"flagID", b"typeID", b"quantity"] {
        header.push(push(g, Value::Bytes(name.to_vec()), limits)?);
    }
    let header = push(g, Value::List(header), limits)?;
    let line = vec![
        number(g, ship, limits)?,
        number(g, u64::from(item.flag_id), limits)?,
        number(g, item.item.type_id, limits)?,
        number(g, item.item.quantity, limits)?,
    ];
    let line = push(g, Value::List(line), limits)?;
    let (header_key, line_key) = (
        push(g, Value::Bytes(b"header".to_vec()), limits)?,
        push(g, Value::Bytes(b"line".to_vec()), limits)?,
    );
    let state = push(g, Value::Dict(vec![(header_key, header), (line_key, line)]), limits)?;
    let class = push(g, Value::Bytes(b"util.Row".to_vec()), limits)?;
    push(g, Value::Instance { class, state }, limits)
}
/// A fitted item's attributes beyond its type's: a module's `isOnline` and
/// `damage`, a charge's `quantity` (godma logs "QUANTITY MISSING" without it,
/// 00109:1576-1583).
fn fitted_extras(prepared: &PreparedDockedDogma, item: &InventoryItem) -> &'static [u32] {
    if super::module_state(&prepared.snapshot, item.item.id).is_some() {
        &[super::preparation::IS_ONLINE_ATTRIBUTE, super::preparation::DAMAGE_ATTRIBUTE]
    } else if item.encoded_singleton != 0 {
        // A loaded crystal: attribute order, as `attribute_dict` merges them.
        &[super::preparation::DAMAGE_ATTRIBUTE, super::preparation::QUANTITY_ATTRIBUTE]
    } else {
        &[super::preparation::QUANTITY_ATTRIBUTE]
    }
}
/// The key a fitted item has for godma: a module's or crystal's item ID, or the
/// `(shipID, flagID, typeID)` of loaded ammunition, which has no item ID on the
/// wire (00260:124-134, 01035:9-41).
fn fitted_key(g: &mut Graph, ship: u64, item: &InventoryItem, sublocation: bool, limits: Limits) -> Result<NodeId> {
    if !sublocation {
        return number(g, item.item.id, limits);
    }
    let parts = vec![
        number(g, ship, limits)?,
        number(g, u64::from(item.flag_id), limits)?,
        number(g, item.item.type_id, limits)?,
    ];
    push(g, Value::Tuple(parts), limits)
}
/// Whether this fitted item is loaded ammunition (a stack beside its module).
fn is_sublocation(prepared: &PreparedDockedDogma, item: &InventoryItem) -> bool {
    super::module_state(&prepared.snapshot, item.item.id).is_none() && item.encoded_singleton == 0
}
/// Every fitted item's `ItemInfo` after the hull's, keyed as godma keys it: a
/// module or crystal with its inventory row, loaded ammunition with `invItem`
/// None and its sublocation key (B.5).
#[allow(clippy::too_many_arguments)]
fn fitted_infos(
    g: &mut Graph,
    shape: &ItemInfoShape,
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    at: i64,
    limits: Limits,
    row_for: &dyn Fn(u64) -> Result<NodeId>,
) -> Result<Vec<(NodeId, NodeId)>> {
    let ship = prepared.snapshot.profile.ship_item_id;
    let mut infos = Vec::with_capacity(prepared.snapshot.ship_items.len());
    for item in &prepared.snapshot.ship_items {
        let type_id = u32::try_from(item.item.type_id)?;
        let extras = fitted_extras(prepared, item);
        let sublocation = is_sublocation(prepared, item);
        let info = if sublocation {
            let attributes = attribute_dict(g, prepared, item.item.id, type_id, extras, None, deps, at, limits)?;
            let effects = push(g, Value::Dict(vec![]), limits)?;
            let time = push(g, Value::Int(at), limits)?;
            let row = none(g, limits)?;
            let key = fitted_key(g, ship, item, true, limits)?;
            let fields = shape.keys.into_iter().zip([row, key, attributes, effects, time]).collect();
            let state = push(g, Value::Dict(fields), limits)?;
            push(g, Value::Instance { class: shape.class, state }, limits)?
        } else {
            let row = row_for(item.item.id)?;
            item_info(g, shape, prepared, item.item.id, type_id, row, extras, None, deps, at, limits)?
        };
        infos.push((fitted_key(g, ship, item, sublocation, limits)?, info));
    }
    Ok(infos)
}

/// The hull and its mounted items, under the hull's own location key.
fn ship_item_infos(
    g: &mut Graph,
    shape: &ItemInfoShape,
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    at: i64,
    limits: Limits,
    row_for: &dyn Fn(u64) -> Result<NodeId>,
) -> Result<(NodeId, NodeId)> {
    let ship = prepared.snapshot.profile.ship_item_id;
    let ship_type = u32::try_from(prepared.snapshot.ship.item.type_id)?;
    let info = item_info(g, shape, prepared, ship, ship_type, row_for(ship)?, SHIP_INFO_ATTRIBUTES, None, deps, at, limits)?;
    let key = number(g, ship, limits)?;
    let mut entries = vec![(key, info)];
    entries.extend(fitted_infos(g, shape, prepared, deps, at, limits, row_for)?);
    Ok((key, push(g, Value::Dict(entries), limits)?))
}

/// The fitted items with an inventory row (modules, rigs, subsystems, crystals).
fn fitted_rows(prepared: &PreparedDockedDogma) -> impl Iterator<Item = &InventoryItem> {
    prepared.snapshot.ship_items.iter().filter(|item| !is_sublocation(prepared, item))
}
pub(crate) fn project_ship_state(
    prepared: &PreparedDockedDogma,
    at: i64,
    limits: Limits,
) -> Result<Graph> {
    ensure!(at > 0, "invalid boarded ship state time");
    let cond = prepared.snapshot.ship_condition;
    let charge = |attribute| -> Result<f64> {
        Ok(prepared
            .charges
            .samples
            .iter()
            .find(|sample| sample.spec.charge_attribute == attribute)
            .context("ship charge missing")?
            .value_at(at)?)
    };
    let ship = prepared.snapshot.profile.ship_item_id;
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    graph.root = ship_state(
        &mut graph,
        &ShipInstance {
            ship,
            online: cond.online,
            hull_damage: cond.hull_damage,
            capacitor: charge(18)?,
            skill_points: prepared.world.attribute(ship, 276)?,
            armor_damage: cond.armor_damage,
            shield: charge(264)?,
            incapacitated: cond.incapacitated,
        },
        &prepared.snapshot.ship_items,
        &prepared.snapshot.module_states,
        &prepared.snapshot.crystal_damage,
        &prepared.snapshot.banks,
        limits,
    )?;
    // Boarding validates the complete bound/unbound reply before committing.
    Ok(graph)
}
/// Evaluate every value `project_ship_prime` reads from the world for this hull, so
/// a projection made later (inside the boarding commit) finds them evaluated.
pub(crate) fn warm_ship_prime(
    world: &super::DogmaWorld,
    deps: &DogmaDependencies,
    snapshot: &crucysian_storage::dogma::DockedDogmaSnapshot,
) -> Result<()> {
    let ship = snapshot.profile.ship_item_id;
    let type_id = u32::try_from(snapshot.ship.item.type_id)?;
    let type_attributes = deps.catalogs.dogma.type_attributes(type_id)?;
    let mut values = world.values();
    for id in sorted_union(
        type_attributes.iter().map(|value| value.attribute_id),
        world.affected_attribute_ids(ship),
        SHIP_INFO_ATTRIBUTES.iter().copied(),
    ) {
        // A value the projection refuses is refused there, with its context.
        let _ = values.attribute(ship, id);
    }
    Ok(())
}
/// Ship attributes the client reads beyond those its type declares, including
/// the evaluated `capacity` that the target's cargo gauge and moves rely on.
const SHIP_INFO_ATTRIBUTES: &[u32] = &[2, 3, 18, 38, 264, 266, 276, 1168];
/// The arguments of `ProcessGodmaPrimeLocation(shipID, {shipID: row})`. A docked
/// `Prime` never asks for ship facts (00109:1062) and its purge drops the old
/// hull, so this is how godma learns the ship the pilot now sits in. The target
/// ships this name in its marshal string table (01779) because it crosses the wire.
pub(crate) fn project_ship_prime(
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    at: i64,
    limits: Limits,
) -> Result<Graph> {
    // The rowset takes its items in ID order. Fitted items sit in flag order, and a
    // module's ID need not follow its slot (a kit's highs are issued before its lows).
    let mut items = vec![prepared.snapshot.ship.clone()];
    items.extend(fitted_rows(prepared).cloned());
    items.sort_unstable_by_key(|i| i.item.id);
    let mut g = deps.descriptor.rowset(&deps.catalogs.types, &items, limits)?;
    let rows = match &g.nodes[g.root] {
        Value::NewObj { list, .. } => list.clone(),
        _ => anyhow::bail!("inventory projection is not a rowset"),
    };
    ensure!(rows.len() == items.len(), "inventory rowset count mismatch");
    let row_for = |item: u64| -> Result<NodeId> {
        let index = items.binary_search_by_key(&item, |i| i.item.id).ok().context("fitted row missing")?;
        Ok(rows[index])
    };
    let shape = ItemInfoShape::new(&mut g, limits)?;
    let (location, data) = ship_item_infos(&mut g, &shape, prepared, deps, at, limits, &row_for)?;
    g.root = push(&mut g, Value::Tuple(vec![location, data]), limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}
/// `GetAllInfo(getCharInfo, getShipInfo)`: actual character/skill and ship facts
/// only. A docked `Prime` asks for neither ship facts nor a ship ID, and reads the
/// hull from `locationInfo`; a `Prime(shipID)` reads it from `shipInfo` instead.
/// The undilated sim-clock policy is provisional pending native acceptance.
pub(crate) fn project_all_info_for(
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    at: i64,
    get_character: bool,
    get_ship: bool,
    limits: Limits,
    timer: &mut crate::phase_timer::PhaseTimer,
) -> Result<Graph> {
    ensure!(at > 0, "invalid cold docked dogma state");
    let character = prepared.snapshot.profile.character_id;
    // Docked the pilot stands in the station; in space it sits in its ship, and
    // godma reads it there (00109:2313 `locationID = shipID or session.stationid`).
    let profile = &prepared.snapshot.profile;
    let character_location = profile.station_id.unwrap_or(profile.ship_item_id);
    let ship = prepared.snapshot.profile.ship_item_id;
    let char_type = deps
        .character_types
        .type_for_bloodline(u32::try_from(prepared.snapshot.profile.bloodline_id)?)?;
    ensure!(
        prepared
            .snapshot
            .character_items
            .windows(2)
            .all(|pair| pair[0].item.id < pair[1].item.id),
        "unordered or duplicate dogma inventory"
    );
    let count = prepared
        .snapshot
        .character_items
        .len()
        .checked_add(2 + prepared.snapshot.ship_items.len())
        .context("dogma inventory count overflow")?;
    ensure!(
        count <= limits.container_items,
        "dogma inventory row budget"
    );
    let mut items = Vec::with_capacity(count);
    items.extend_from_slice(&prepared.snapshot.character_items);
    let character_item = InventoryItem {
        item: Item {
            id: character,
            type_id: u64::from(char_type),
            owner_id: character,
            location_id: character_location,
            quantity: 1,
        },
        flag_id: 57,
        encoded_singleton: 1,
    };
    for item in [prepared.snapshot.ship.clone(), character_item].into_iter().chain(fitted_rows(prepared).cloned()) {
        let at = items
            .binary_search_by_key(&item.item.id, |row| row.item.id)
            .err()
            .context("duplicate dogma inventory identity")?;
        items.insert(at, item);
    }
    let mut g = deps.descriptor.rowset(&deps.catalogs.types, &items, limits)?;
    let rows = match &g.nodes[g.root] {
        Value::NewObj { list, .. } => list.clone(),
        _ => anyhow::bail!("inventory projection is not a rowset"),
    };
    ensure!(rows.len() == items.len(), "inventory rowset count mismatch");
    let row_for = |item| -> Result<NodeId> {
        let index = items
            .binary_search_by_key(&item, |row| row.item.id)
            .map_err(|_| anyhow::anyhow!("dogma inventory row missing"))?;
        Ok(rows[index])
    };
    let shape = ItemInfoShape::new(&mut g, limits)?;
    timer.mark("rowset");
    let char_info = if get_character {
        let char_row = row_for(character)?;
        let char_info = item_info(
            &mut g,
            &shape,
            prepared,
            character,
            char_type,
            char_row,
            &[164, 165, 166, 167, 168],
            None,
            deps,
            at,
            limits,
        )?;
        let mut chars = vec![(number(&mut g, character, limits)?, char_info)];
        for skill in &prepared.snapshot.skills.skills {
            let row = row_for(skill.item_id)?;
            let info = item_info(
                &mut g,
                &shape,
                prepared,
                skill.item_id,
                skill.type_id,
                row,
                &[super::SKILL_POINTS_ATTRIBUTE, 280],
                Some(skill.skill_points),
                deps,
                at,
                limits,
            )?;
            chars.push((number(&mut g, skill.item_id, limits)?, info));
        }
        for implant in prepared
            .snapshot
            .character_items
            .iter()
            .filter(|item| item.flag_id == 89)
        {
            let item_id = implant.item.id;
            let type_id = u32::try_from(implant.item.type_id)?;
            let row = row_for(item_id)?;
            let info = item_info(
                &mut g,
                &shape,
                prepared,
                item_id,
                type_id,
                row,
                &[super::IMPLANTNESS_ATTRIBUTE],
                None,
                deps,
                at,
                limits,
            )?;
            chars.push((number(&mut g, item_id, limits)?, info));
        }
        for booster in &prepared.snapshot.boosters {
            let row = row_for(booster.item_id)?;
            let info = item_info(
                &mut g,
                &shape,
                prepared,
                booster.item_id,
                booster.type_id,
                row,
                &[super::EXPIRY_TIME_ATTRIBUTE],
                None,
                deps,
                at,
                limits,
            )?;
            chars.push((number(&mut g, booster.item_id, limits)?, info));
        }
        ensure!(
            chars.len() <= limits.container_items,
            "dogma character item budget"
        );
        push(&mut g, Value::Dict(chars), limits)?
    } else {
        none(&mut g, limits)?
    };
    timer.mark("character items");
    let (ship_key, ship_map) = ship_item_infos(&mut g, &shape, prepared, deps, at, limits, &row_for)?;
    let (locations, ship_facts) = if get_ship {
        (none(&mut g, limits)?, ship_map)
    } else {
        // The stock client processes the row keyed by locationID before walking
        // the rest of the dict (00109:1157-1175). Fitted items need the hull to
        // exist first, regardless of Python's dictionary iteration order.
        let batches = push(&mut g, Value::List(vec![ship_map]), limits)?;
        (
            push(&mut g, Value::Dict(vec![(ship_key, batches)]), limits)?,
            none(&mut g, limits)?,
        )
    };
    let ship_effects = prepared.world.attributes_affected_by(character, ship);
    let modified = if ship_effects.is_empty() {
        none(&mut g, limits)?
    } else {
        let attributes = attribute_dict(
            &mut g,
            prepared,
            character,
            char_type,
            &ship_effects,
            None,
            deps,
            at,
            limits,
        )?;
        let time = push(&mut g, Value::Int(at), limits)?;
        kv(
            &mut g,
            vec![(b"attributes", attributes), (b"time", time)],
            limits,
        )?
    };
    let ship_id = number(&mut g, ship, limits)?;
    let cond = prepared.snapshot.ship_condition;
    let charge = prepared
        .charges
        .samples
        .iter()
        .find(|c| c.spec.charge_attribute == 18)
        .context("capacitor charge missing")?
        .value_at(at)?;
    let shield = prepared
        .charges
        .samples
        .iter()
        .find(|c| c.spec.charge_attribute == 264)
        .context("shield charge missing")?
        .value_at(at)?;
    let state = ship_state(
        &mut g,
        &ShipInstance {
            ship,
            online: cond.online,
            hull_damage: cond.hull_damage,
            capacitor: charge,
            skill_points: prepared.world.attribute(ship, 276)?,
            armor_damage: cond.armor_damage,
            shield,
            incapacitated: cond.incapacitated,
        },
        &prepared.snapshot.ship_items,
        &prepared.snapshot.module_states,
        &prepared.snapshot.crystal_damage,
        &prepared.snapshot.banks,
        limits,
    )?;
    g.root = kv(
        &mut g,
        vec![
            (b"locationInfo", locations),
            (b"charInfo", char_info),
            (b"shipInfo", ship_facts),
            (b"shipModifiedCharAttribs", modified),
            (b"activeShipID", ship_id),
            (b"shipState", state),
        ],
        limits,
    )?;
    timer.mark("ship");
    Ok(g)
}

/// Project the actual selected item for ItemGetInfo, including started passives.
pub fn project_item_info(
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    item_id: u64,
    at: i64,
    limits: Limits,
) -> Result<Graph> {
    let skill = prepared
        .snapshot
        .skills
        .skills
        .iter()
        .find(|s| s.item_id == item_id);
    let fitted = fitted_rows(prepared).find(|i| i.item.id == item_id);
    let item = prepared
        .snapshot
        .character_items
        .iter()
        .find(|i| i.item.id == item_id)
        .or(fitted)
        .context("dogma inventory item missing")?;
    let (type_id, extras): (u32, &[u32]) = match (skill, item.flag_id) {
        // A fitted module or crystal (godma asks after a fit, 00109:1613-1618).
        (None, _) if fitted.is_some() => (u32::try_from(item.item.type_id)?, fitted_extras(prepared, item)),
        (Some(skill), _) => (skill.type_id, &[super::SKILL_POINTS_ATTRIBUTE, 280]),
        (None, 89) => (
            u32::try_from(item.item.type_id)?,
            &[super::IMPLANTNESS_ATTRIBUTE],
        ),
        (None, crucysian_storage::skills::FLAG_BOOSTER) => (
            u32::try_from(item.item.type_id)?,
            &[super::EXPIRY_TIME_ATTRIBUTE],
        ),
        _ => anyhow::bail!("unsupported dogma item"),
    };
    let mut g = deps.descriptor.item(&deps.catalogs.types, item, limits)?;
    let row = g.root;
    let shape = ItemInfoShape::new(&mut g, limits)?;
    g.root = item_info(
        &mut g,
        &shape,
        prepared,
        item_id,
        type_id,
        row,
        extras,
        skill.map(|s| s.skill_points),
        deps,
        at,
        limits,
    )?;
    encode_legacy(&g, limits)?;
    Ok(g)
}
/// Build notifications from persisted facts; no fake prime is used for integer skill items.
pub fn project_transition_events(
    prepared: &PreparedDockedDogma,
    deps: &DogmaDependencies,
    pending: &crucysian_storage::dogma::PendingDogmaTransition,
    limits: Limits,
) -> Result<Vec<std::sync::Arc<crate::outbound::SelectedEvent>>> {
    use std::sync::Arc;
    ensure!(
        pending.character_id == prepared.snapshot.profile.character_id
            && pending.data_revision == prepared.snapshot.profile.data_revision,
        "dogma event snapshot changed"
    );
    let mut events = Vec::new();
    // Publish the actual inventory custody before Dogma attribute changes.
    for book in &pending.inventory_changes {
        let item = book.current.clone();
        let mut graph = deps.descriptor.rowset(&deps.catalogs.types, &[item], limits)?;
        let rows = match &graph.nodes[graph.root] {
            Value::NewObj { list, .. } => list.clone(),
            _ => anyhow::bail!("invalid injected inventory rows"),
        };
        let rows = push(&mut graph, Value::List(rows), limits)?;
        let mut changes = Vec::new();
        let mut fields = vec![
            (3, book.previous_location),
            (4, u64::from(book.previous_flag)),
        ];
        // A worn implant or booster leaves as the one item it was.
        if !matches!(book.previous_flag, 88 | 89) {
            fields.push((9, book.previous_quantity));
        }
        for (field, value) in fields {
            let key = push(&mut graph, Value::Int(field), limits)?;
            let value = number(&mut graph, value, limits)?;
            changes.push((key, value));
        }
        let change = push(&mut graph, Value::Dict(changes), limits)?;
        graph.root = push(&mut graph, Value::Tuple(vec![rows, change]), limits)?;
        encode_legacy(&graph, limits)?;
        events.push(Arc::new(crate::outbound::SelectedEvent {
            name: "OnItemsChanged",
            arguments: Arc::new(graph),
        }));
    }
    let remainder = pending
        .inventory_changes
        .iter()
        .filter_map(|change| change.remainder.clone())
        .collect::<Vec<_>>();
    if !remainder.is_empty() {
        let mut graph = deps.descriptor.rowset(&deps.catalogs.types, &remainder, limits)?;
        let rows = match &graph.nodes[graph.root] {
            Value::NewObj { list, .. } => list.clone(),
            _ => anyhow::bail!("invalid remaining skill book rows"),
        };
        let rows = push(&mut graph, Value::List(rows), limits)?;
        let mut changes = Vec::new();
        for field in [3, 4] {
            let key = push(&mut graph, Value::Int(field), limits)?;
            let value = none(&mut graph, limits)?;
            changes.push((key, value));
        }
        let change = push(&mut graph, Value::Dict(changes), limits)?;
        graph.root = push(&mut graph, Value::Tuple(vec![rows, change]), limits)?;
        encode_legacy(&graph, limits)?;
        events.push(Arc::new(crate::outbound::SelectedEvent {
            name: "OnItemsChanged",
            arguments: Arc::new(graph),
        }));
    }
    for previous_flag in [None, Some(7), Some(61)] {
        let items = pending
            .item_changes
            .iter()
            .filter(|c| {
                c.previous_flag == previous_flag
                    && !(previous_flag.is_none()
                        && pending
                            .inventory_changes
                            .iter()
                            .any(|book| book.item_id == c.item_id))
            })
            .map(|change| {
                prepared
                    .snapshot
                    .character_items
                    .iter()
                    .find(|i| i.item.id == change.item_id)
                    .cloned()
                    .context("changed skill item missing")
            })
            .collect::<Result<Vec<_>>>()?;
        if items.is_empty() {
            continue;
        }
        let mut g = deps.descriptor.rowset(&deps.catalogs.types, &items, limits)?;
        let rows = match &g.nodes[g.root] {
            Value::NewObj { list, .. } => list.clone(),
            _ => anyhow::bail!("invalid changed inventory rows"),
        };
        let rows = push(&mut g, Value::List(rows), limits)?;
        let flag = push(&mut g, Value::Int(4), limits)?;
        let old_flag = match previous_flag {
            Some(value) => push(&mut g, Value::Int(value.into()), limits)?,
            None => none(&mut g, limits)?,
        };
        let mut changes = vec![(flag, old_flag)];
        if previous_flag.is_none() {
            let loc = push(&mut g, Value::Int(3), limits)?;
            let old_loc = none(&mut g, limits)?;
            changes.push((loc, old_loc));
        }
        let change = push(&mut g, Value::Dict(changes), limits)?;
        g.root = push(&mut g, Value::Tuple(vec![rows, change]), limits)?;
        encode_legacy(&g, limits)?;
        events.push(Arc::new(crate::outbound::SelectedEvent {
            name: "OnItemsChanged",
            arguments: Arc::new(g),
        }));
    }
    events.extend(attribute_changes_event(
        pending.character_id,
        pending.sim_time,
        &pending.deltas,
        limits,
    )?);
    Ok(events)
}
/// One change of loaded ammunition, keyed as godma keys it: `(shipID, flagID,
/// typeID)` with its `quantity`, `world_item` being its item in the world after
/// (absent once emptied).
pub(crate) struct SublocationChange {
    pub flag: u32,
    pub type_id: u32,
    pub old_quantity: f64,
    pub new_quantity: f64,
    pub world_item: Option<u64>,
}
/// Godma's view of loaded ammunition changing: a new sublocation is
/// primed with `OnGodmaPrimeItem(shipID, ItemInfo{invItem None, itemID (shipID,
/// flagID, typeID), attributes, activeEffects {}, time})` (00109:251-264); a
/// changed one gets `quantity` (805) old -> new, an emptied one 805 n -> 0, which
/// godma and the client's dogma remove (00109:2476-2484, 00612:126-129).
pub(crate) fn sublocation_events(
    world: &super::DogmaWorld,
    catalogs: &super::CatalogBundle,
    character: u64,
    ship: u64,
    changes: &[SublocationChange],
    at: i64,
    limits: Limits,
) -> Result<Vec<std::sync::Arc<crate::outbound::SelectedEvent>>> {
    use std::sync::Arc;
    let mut events = Vec::new();
    let mut quantity_changes = Vec::new();
    let key = |g: &mut Graph, change: &SublocationChange| -> Result<NodeId> {
        let parts = vec![
            number(g, ship, limits)?,
            number(g, u64::from(change.flag), limits)?,
            number(g, u64::from(change.type_id), limits)?,
        ];
        push(g, Value::Tuple(parts), limits)
    };
    for change in changes {
        if change.old_quantity == 0.0 {
            let item = change.world_item.context("primed sublocation missing from world")?;
            let mut g = Graph { root: 0, nodes: Vec::new() };
            let type_attributes = catalogs.dogma.type_attributes(change.type_id)?;
            let mut values = world.values();
            let mut entries = Vec::new();
            for attribute in sorted_union(
                type_attributes.iter().map(|v| v.attribute_id),
                world.affected_attribute_ids(item),
                std::iter::once(super::preparation::QUANTITY_ATTRIBUTE),
            ) {
                let k = number(&mut g, u64::from(attribute), limits)?;
                let v = push(&mut g, attribute_scalar(attribute, values.attribute(item, attribute)?)?, limits)?;
                entries.push((k, v));
            }
            drop(values);
            let attributes = push(&mut g, Value::Dict(entries), limits)?;
            let effects = push(&mut g, Value::Dict(vec![]), limits)?;
            let time = push(&mut g, Value::Int(at), limits)?;
            let row = none(&mut g, limits)?;
            let item_key = key(&mut g, change)?;
            let info = kv(
                &mut g,
                vec![(b"invItem", row), (b"itemID", item_key), (b"attributes", attributes), (b"activeEffects", effects), (b"time", time)],
                limits,
            )?;
            let location = number(&mut g, ship, limits)?;
            g.root = push(&mut g, Value::Tuple(vec![location, info]), limits)?;
            encode_legacy(&g, limits)?;
            events.push(Arc::new(crate::outbound::SelectedEvent { name: "OnGodmaPrimeItem", arguments: Arc::new(g) }));
        } else {
            quantity_changes.push(change);
        }
    }
    events.extend(quantity_changes_event(character, ship, &quantity_changes, at, limits)?);
    Ok(events)
}
/// `quantity` (805) of loaded ammunition going from old to new, keyed as godma
/// keys it, `(shipID, flagID, typeID)` (00109:2470-2486); None for no changes. An
/// emptied sublocation (n -> 0) is removed by godma and the client's dogma
/// (00109:2476-2484, 00612:126-129).
pub(crate) fn quantity_changes_event(
    character: u64,
    ship: u64,
    changes: &[&SublocationChange],
    at: i64,
    limits: Limits,
) -> Result<Option<std::sync::Arc<crate::outbound::SelectedEvent>>> {
    if changes.is_empty() {
        return Ok(None);
    }
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let mut list = Vec::with_capacity(changes.len());
    for change in changes {
        let name = push(&mut g, Value::Bytes(b"OnModuleAttributeChange".to_vec()), limits)?;
        let owner = number(&mut g, character, limits)?;
        let parts = vec![
            number(&mut g, ship, limits)?,
            number(&mut g, u64::from(change.flag), limits)?,
            number(&mut g, u64::from(change.type_id), limits)?,
        ];
        let item = push(&mut g, Value::Tuple(parts), limits)?;
        let attribute = number(&mut g, u64::from(super::preparation::QUANTITY_ATTRIBUTE), limits)?;
        let time = push(&mut g, Value::Int(at), limits)?;
        let new = push(&mut g, Value::Float(change.new_quantity), limits)?;
        let old = push(&mut g, Value::Float(change.old_quantity), limits)?;
        list.push(push(&mut g, Value::Tuple(vec![name, owner, item, attribute, time, new, old]), limits)?);
    }
    let list = push(&mut g, Value::List(list), limits)?;
    g.root = push(&mut g, Value::Tuple(vec![list]), limits)?;
    encode_legacy(&g, limits)?;
    Ok(Some(std::sync::Arc::new(crate::outbound::SelectedEvent { name: "OnModuleAttributeChanges", arguments: std::sync::Arc::new(g) })))
}
/// `OnModuleAttributeChanges([('OnModuleAttributeChange', ownerID, itemID,
/// attributeID, time, new, old), ...])` for these deltas, or None when there are
/// none (00612:134-142; godma 00109:2476-2490).
pub(crate) fn attribute_changes_event(
    character: u64,
    at: i64,
    deltas: &[crucysian_storage::dogma::DogmaAttributeDelta],
    limits: Limits,
) -> Result<Option<std::sync::Arc<crate::outbound::SelectedEvent>>> {
    if deltas.is_empty() {
        return Ok(None);
    }
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    ensure!(deltas.len() <= limits.container_items, "dogma transition wire budget");
    let mut changes = Vec::with_capacity(deltas.len());
    for d in deltas {
        changes.push(attribute_change(&mut g, character, at, d, limits)?);
    }
    let list = push(&mut g, Value::List(changes), limits)?;
    g.root = push(&mut g, Value::Tuple(vec![list]), limits)?;
    encode_legacy(&g, limits)?;
    Ok(Some(std::sync::Arc::new(crate::outbound::SelectedEvent {
        name: "OnModuleAttributeChanges",
        arguments: std::sync::Arc::new(g),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, pack_dbrow_literals};
    use crucysian_storage::dogma::charges::PassiveEffectKey;
    #[test]
    fn attribute_union_preserves_order_and_removes_overlapping_ids() {
        let ids = sorted_union(
            [2, 18, 38, 276, 280].into_iter(),
            [18, 164, 276, 331].into_iter(),
            [164, 165, 280].into_iter(),
        )
        .collect::<Vec<_>>();
        assert_eq!(ids, [2, 18, 38, 164, 165, 276, 280, 331]);
        assert!(
            sorted_union(std::iter::empty(), std::iter::empty(), std::iter::empty())
                .next()
                .is_none()
        );
    }
    #[test]
    fn ordinary_item_info_exposes_the_same_id_as_its_inventory_row() -> Result<()> {
        let limits = Limits::default();
        for item_id in [90_000_001_u64, 100_000_424, 100_000_425] {
            let mut g = Graph {
                root: 0,
                nodes: Vec::new(),
            };
            let class = push(
                &mut g,
                Value::Global(b"blue.DBRowDescriptor".to_vec()),
                limits,
            )?;
            let name = push(&mut g, Value::Bytes(b"itemID".to_vec()), limits)?;
            let kind = push(&mut g, Value::Int(20), limits)?;
            let column = push(&mut g, Value::Tuple(vec![name, kind]), limits)?;
            let columns = push(&mut g, Value::Tuple(vec![column]), limits)?;
            let args = push(&mut g, Value::Tuple(vec![columns]), limits)?;
            let constructor = push(&mut g, Value::Tuple(vec![class, args]), limits)?;
            let descriptor = push(
                &mut g,
                Value::Reduce {
                    data: constructor,
                    list: vec![],
                    dict: vec![],
                },
                limits,
            )?;
            let mut raw = i64::try_from(item_id)?.to_le_bytes().to_vec();
            raw.push(0);
            let packed = pack_dbrow_literals(&raw, limits.bytes)?;
            let row = push(
                &mut g,
                Value::DbRow {
                    descriptor,
                    packed,
                    objects: vec![],
                },
                limits,
            )?;
            let level_key = push(&mut g, Value::Int(280), limits)?;
            let level = push(&mut g, attribute_scalar(280, 3.0)?, limits)?;
            let points_key = push(&mut g, Value::Int(276), limits)?;
            let points = push(&mut g, attribute_scalar(276, 250.25)?, limits)?;
            let attributes = push(
                &mut g,
                Value::Dict(vec![(level_key, level), (points_key, points)]),
                limits,
            )?;
            let effects = push(&mut g, Value::Dict(vec![]), limits)?;
            let time = push(&mut g, Value::Int(987), limits)?;
            let shape = ItemInfoShape::new(&mut g, limits)?;
            let first = item_info_keyval(
                &mut g, &shape, item_id, row, attributes, effects, time, limits,
            )?;
            let mut other_raw = i64::try_from(item_id + 1)?.to_le_bytes().to_vec();
            other_raw.push(0);
            let other_row = push(
                &mut g,
                Value::DbRow {
                    descriptor,
                    packed: pack_dbrow_literals(&other_raw, limits.bytes)?,
                    objects: vec![],
                },
                limits,
            )?;
            let other_attributes = push(&mut g, Value::Dict(vec![]), limits)?;
            let other_effects = push(&mut g, Value::Dict(vec![]), limits)?;
            let other_time = push(&mut g, Value::Int(988), limits)?;
            let second = item_info_keyval(
                &mut g,
                &shape,
                item_id + 1,
                other_row,
                other_attributes,
                other_effects,
                other_time,
                limits,
            )?;
            g.root = push(&mut g, Value::Tuple(vec![first, second]), limits)?;
            let mut g = decode(&encode_legacy(&g, limits)?, limits)?;
            let Value::Tuple(pair) = &g.nodes[g.root] else {
                anyhow::bail!("item pair")
            };
            let (first, second) = (pair[0], pair[1]);
            let Value::Instance {
                class: first_class,
                state: first_state,
            } = g.nodes[first]
            else {
                anyhow::bail!("first item instance")
            };
            let Value::Instance {
                class: second_class,
                state: second_state,
            } = g.nodes[second]
            else {
                anyhow::bail!("second item instance")
            };
            assert_eq!(first_class, second_class);
            assert_ne!(first_state, second_state);
            let (Value::Dict(first_fields), Value::Dict(second_fields)) =
                (&g.nodes[first_state], &g.nodes[second_state])
            else {
                anyhow::bail!("item states")
            };
            assert_eq!(first_fields.len(), 5);
            assert_eq!(second_fields.len(), 5);
            for ((first_key, first_value), (second_key, second_value)) in
                first_fields.iter().zip(second_fields)
            {
                assert_eq!(first_key, second_key); // Immutable strings may alias.
                assert_ne!(first_value, second_value); // Instance data must not.
            }
            let second_field = |name: &[u8]| {
                second_fields
                    .iter()
                    .find_map(|(key, value)| {
                        (g.nodes[*key] == Value::Bytes(name.to_vec())).then_some(*value)
                    })
                    .context("missing second item field")
            };
            assert_eq!(g.nodes[first_class], Value::Bytes(b"util.KeyVal".to_vec()));
            assert_eq!(
                g.nodes[second_field(b"itemID")?],
                Value::Int(i64::try_from(item_id + 1)?)
            );
            assert_eq!(
                dbrow_cells(&g, second_field(b"invItem")?)?.1,
                vec![DbCell::Signed(i64::try_from(item_id + 1)?)]
            );
            assert_eq!(g.nodes[second_field(b"time")?], Value::Int(988));
            assert_eq!(g.nodes[second_field(b"attributes")?], Value::Dict(vec![]));
            assert_eq!(
                g.nodes[second_field(b"activeEffects")?],
                Value::Dict(vec![])
            );
            g.root = first;
            let Value::Instance { state, .. } = g.nodes[g.root] else {
                anyhow::bail!("item info KeyVal")
            };
            let Value::Dict(fields) = &g.nodes[state] else {
                anyhow::bail!("item info state")
            };
            let field = |name: &[u8]| {
                fields
                    .iter()
                    .find_map(|(key, value)| {
                        (g.nodes[*key] == Value::Bytes(name.to_vec())).then_some(*value)
                    })
                    .context("missing item info field")
            };
            assert_eq!(fields.len(), 5);
            assert_eq!(
                g.nodes[field(b"itemID")?],
                Value::Int(i64::try_from(item_id)?)
            );
            assert_eq!(
                dbrow_cells(&g, field(b"invItem")?)?.1,
                vec![DbCell::Signed(i64::try_from(item_id)?)]
            );
            let Value::Dict(attributes) = &g.nodes[field(b"attributes")?] else {
                anyhow::bail!("missing item attributes")
            };
            assert!(
                attributes
                    .iter()
                    .any(|(k, v)| g.nodes[*k] == Value::Int(280) && g.nodes[*v] == Value::Int(3))
            );
            assert!(attributes.iter().any(
                |(k, v)| g.nodes[*k] == Value::Int(276) && g.nodes[*v] == Value::Float(250.25)
            ));
            assert!(matches!(g.nodes[field(b"activeEffects")?], Value::Dict(_)));
            assert_eq!(g.nodes[field(b"time")?], Value::Int(987));
        }
        let mut delta = Graph {
            root: 0,
            nodes: vec![],
        };
        let change = crucysian_storage::dogma::DogmaAttributeDelta {
            item_id: 100_000_424,
            attribute_id: 280,
            old_value: 3.0,
            new_value: 4.0,
        };
        delta.root = attribute_change(&mut delta, 90_000_001, 987, &change, limits)?;
        let delta = decode(&encode_legacy(&delta, limits)?, limits)?;
        let Value::Tuple(cells) = &delta.nodes[delta.root] else {
            anyhow::bail!("attribute change tuple")
        };
        assert_eq!(delta.nodes[cells[5]], Value::Int(4));
        assert_eq!(delta.nodes[cells[6]], Value::Int(3));
        let mut points_delta = Graph {
            root: 0,
            nodes: vec![],
        };
        let points_change = crucysian_storage::dogma::DogmaAttributeDelta {
            attribute_id: 276,
            old_value: 250.25,
            new_value: 250.75,
            ..change
        };
        points_delta.root =
            attribute_change(&mut points_delta, 90_000_001, 987, &points_change, limits)?;
        let points_delta = decode(&encode_legacy(&points_delta, limits)?, limits)?;
        let Value::Tuple(cells) = &points_delta.nodes[points_delta.root] else {
            anyhow::bail!("skill points change tuple")
        };
        assert_eq!(points_delta.nodes[cells[5]], Value::Float(250.75));
        assert_eq!(points_delta.nodes[cells[6]], Value::Float(250.25));
        for value in [-1.0, 1.5, 6.0, f64::NAN, f64::INFINITY] {
            assert!(attribute_scalar(280, value).is_err());
        }
        let mut small = Graph {
            root: 0,
            nodes: vec![],
        };
        assert!(
            ItemInfoShape::new(
                &mut small,
                Limits {
                    container_items: 4,
                    ..limits
                }
            )
            .is_err()
        );
        assert!(ItemInfoShape::new(&mut small, Limits { nodes: 5, ..limits }).is_err());
        Ok(())
    }
    #[test]
    fn actual_passive_effects_keep_environment_and_start_time() -> Result<()> {
        let limits = Limits::default();
        let mut g = Graph {
            root: 0,
            nodes: vec![],
        };
        let effects = [
            StoredPassiveEffect {
                key: PassiveEffectKey {
                    item_id: 100,
                    effect_id: 17,
                },
                started_at: 900,
            },
            StoredPassiveEffect {
                key: PassiveEffectKey {
                    item_id: 101,
                    effect_id: 18,
                },
                started_at: 901,
            },
        ];
        g.root = active_dict(&mut g, &effects, &[], 99, 200, 100, limits)?;
        let decoded = decode(&encode_legacy(&g, limits)?, limits)?;
        let Value::Dict(rows) = &decoded.nodes[decoded.root] else {
            anyhow::bail!("effect map")
        };
        assert_eq!(rows.len(), 1);
        assert!(matches!(decoded.nodes[rows[0].0], Value::Int(17)));
        let Value::Tuple(env) = &decoded.nodes[rows[0].1] else {
            anyhow::bail!("effect tuple")
        };
        assert_eq!(env.len(), 11);
        for (at, want) in [
            (0, 100),
            (1, 99),
            (2, 200),
            (6, 17),
            (7, 900),
            (8, -1),
            (9, 0),
        ] {
            assert!(matches!(decoded.nodes[env[at]],Value::Int(n) if n==want));
        }
        assert!(matches!(decoded.nodes[env[3]], Value::None));
        assert!(matches!(decoded.nodes[env[10]], Value::None));
        Ok(())
    }
    #[test]
    fn ship_state_carries_actual_indexed_values_charges_and_weapon_banks() -> Result<()> {
        let limits = Limits::default();
        // An online laser in high slot 27 with 40 loaded charges (no item ID on the
        // wire), and an empty hull for the rest.
        let row = |id, type_id, flag, quantity, singleton| InventoryItem {
            item: Item { id, type_id, owner_id: 7, location_id: 42, quantity },
            flag_id: flag,
            encoded_singleton: singleton,
        };
        let fitted = vec![row(100, 462, 27, 1, 1), row(101, 230, 27, 40, 0)];
        let states = vec![crucysian_storage::fitting::ModuleState {
            module_id: 100,
            online: true,
            online_since: Some(5),
            damage: 2.5,
            ready_at: None,
            revision: 1,
        }];
        let mut graph = Graph {
            root: 0,
            nodes: vec![],
        };
        graph.root = ship_state(
            &mut graph,
            &ShipInstance {
                ship: 42,
                online: false,
                hull_damage: 0.0,
                capacitor: 83.5,
                skill_points: 0.0,
                armor_damage: 0.0,
                shield: 47.25,
                incapacitated: false,
            },
            &fitted,
            &states,
            &std::collections::BTreeMap::new(),
            &[(102, 100), (103, 100)],
            limits,
        )?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let Value::Tuple(parts) = &graph.nodes[graph.root] else {
            anyhow::bail!("ship state tuple")
        };
        assert_eq!(parts.len(), 3);
        let Value::Dict(instances) = &graph.nodes[parts[0]] else {
            anyhow::bail!("instance cache")
        };
        assert_eq!(instances.len(), 2);
        let Value::List(row) = &graph.nodes[instances[0].1] else {
            anyhow::bail!("instance row")
        };
        assert_eq!(row.len(), 8);
        assert!(matches!(graph.nodes[row[0]], Value::Int(42)));
        assert!(matches!(graph.nodes[row[3]],Value::Float(v) if v==83.5));
        assert!(matches!(graph.nodes[row[6]],Value::Float(v) if v==47.25));
        let Value::List(module) = &graph.nodes[instances[1].1] else {
            anyhow::bail!("module instance row")
        };
        assert!(matches!(graph.nodes[module[0]], Value::Int(100)));
        assert!(matches!(graph.nodes[module[1]], Value::Bool(true)));
        assert!(matches!(graph.nodes[module[2]], Value::Float(v) if v == 2.5));
        // {shipID: {flagID: util.Row(header, [shipID, flagID, typeID, quantity])}}
        let Value::Dict(ships) = &graph.nodes[parts[1]] else { anyhow::bail!("quantities") };
        assert!(matches!(graph.nodes[ships[0].0], Value::Int(42)));
        let Value::Dict(by_flag) = &graph.nodes[ships[0].1] else { anyhow::bail!("flags") };
        assert!(matches!(graph.nodes[by_flag[0].0], Value::Int(27)));
        let Value::Instance { state, .. } = &graph.nodes[by_flag[0].1] else { anyhow::bail!("row") };
        let Value::Dict(fields) = &graph.nodes[*state] else { anyhow::bail!("row state") };
        let Value::List(line) = &graph.nodes[fields[1].1] else { anyhow::bail!("line") };
        assert!(matches!(graph.nodes[line[3]], Value::Int(40)));
        // {masterID: [slaveIDs]}: the shape `SetWeaponBanks` iterates (00260:641-650).
        let Value::Dict(banks) = &graph.nodes[parts[2]] else { anyhow::bail!("weapon banks") };
        assert_eq!(banks.len(), 1);
        assert!(matches!(graph.nodes[banks[0].0], Value::Int(100)));
        let Value::List(slaves) = &graph.nodes[banks[0].1] else { anyhow::bail!("slaves") };
        assert!(matches!((&graph.nodes[slaves[0]], &graph.nodes[slaves[1]]), (Value::Int(102), Value::Int(103))));
        Ok(())
    }
}
