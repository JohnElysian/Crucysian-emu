//! Source-shaped config locations for the selected pilot's assembled docked
//! ships and containers. Explicitly unnamed items use the verified type display
//! name/message ID, including repair-shop consumers that do not apply a fallback.
//! Missing custom-name authority is never represented as an invented name. Belt
//! rocks in the pilot's system take their type's display name at their position.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    item_index::ItemIndex,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crate::space::SpaceService;
use crucysian_domain::{compatibility::matches_target_marshal_table, ids};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::{Storage, location_lookup::MAX_LOCATION_LOOKUP};
use rusqlite::types::ValueRef;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock, Weak},
};

pub const LOCATION_METHODS: &[&str] = &["GetLocationsEx", "GetMultiLocationsEx"];
/// Target `cfg.__containergroups__`, which the client names through `evelocations`.
const CONTAINER_GROUPS: [u32; 4] = [12, 340, 448, 649];
const MAX_STATIONS: usize = 100_000;
const HEADER: [&[u8]; 6] = [
    b"locationID",
    b"locationName",
    b"x",
    b"y",
    b"z",
    b"locationNameID",
];

pub struct LocationService {
    storage: Storage,
    work: BlockingWork,
    index: Arc<ItemIndex>,
    strings: Arc<[Vec<u8>]>,
    types: Arc<InventoryTypeCatalog>,
    stations: Arc<BTreeMap<u64, [f64; 3]>>,
    limits: Limits,
    sample_count: std::sync::atomic::AtomicU64,
    sample_nanos: std::sync::atomic::AtomicU64,
    sample_max_nanos: std::sync::atomic::AtomicU64,
    type_names: Arc<BTreeMap<u64, (String, Option<i64>)>>,
    /// Belt rocks' placement, once space is installed.
    space: OnceLock<Weak<SpaceService>>,
}
impl LocationService {
    pub(crate) fn install_space(&self, space: &Arc<SpaceService>) -> Result<()> {
        self.space.set(Arc::downgrade(space)).map_err(|_| anyhow::anyhow!("location space already installed"))
    }
    /// Blocking preparation. Retains one small coordinate-only station index;
    /// names and complete static rows are not copied into a parallel catalog.
    pub fn prepare(
        storage: Storage,
        work: BlockingWork,
        index: Arc<ItemIndex>,
        strings: Arc<[Vec<u8>]>,
        baseline: Arc<BulkBaseline>,
        types: Arc<InventoryTypeCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "location marshal table mismatch"
        );
        ensure!(
            types.matches_baseline(&baseline) && types.matches_storage(&storage)?,
            "location catalog authority mismatch"
        );
        ensure!(
            limits.container_items >= HEADER.len() && limits.nodes >= 9,
            "location reply graph limits"
        );
        let stations = Arc::new(prepare_stations(&baseline)?);
        let type_names = storage
            .read_rows(
                "SELECT typeID,typeName,typeNameID FROM static_cache_600004 ORDER BY typeID",
                Vec::new(),
            )?
            .into_iter()
            .map(|row| -> Result<_> {
                let [
                    rusqlite::types::Value::Integer(id),
                    rusqlite::types::Value::Text(name),
                    message,
                ] = row.as_slice()
                else {
                    bail!("type display name authority");
                };
                let message = match message {
                    rusqlite::types::Value::Null => None,
                    rusqlite::types::Value::Integer(id) => Some(*id),
                    _ => bail!("type display message identity"),
                };
                Ok((u64::try_from(*id)?, (name.clone(), message)))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok(Self {
            sample_count: std::sync::atomic::AtomicU64::new(0),
            sample_nanos: std::sync::atomic::AtomicU64::new(0),
            sample_max_nanos: std::sync::atomic::AtomicU64::new(0),
            type_names: Arc::new(type_names),
            space: OnceLock::new(),
            storage,
            work,
            index,
            strings,
            types,
            stations,
            limits,
        })
    }
}
impl ServiceHandler for LocationService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("location reads require selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "location session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("location lookup requires a selected character")?;
            ensure!(
                selected.account_id == session.account().id,
                "location selected account mismatch"
            );
            let started = std::time::Instant::now();
            let mut requested = requested_ids(request, &self.strings)?;
            // Belt rocks are scenery, not items: placed from the pilot's own system.
            let rocks = requested
                .iter()
                .filter_map(|&id| i64::try_from(id).ok().filter(|&id| ids::is_belt_asteroid(id)))
                .collect::<Vec<_>>();
            requested.retain(|&id| i64::try_from(id).map_or(true, |id| !ids::is_belt_asteroid(id)));
            let space = self
                .space
                .get()
                .and_then(Weak::upgrade)
                .filter(|_| !rocks.is_empty() && selected.is_in_space());
            let system = selected.solar_system_id;
            let names = self
                .index
                .read_consistent(selected.character_id, || {
                    Ok(self.index.names(selected.character_id, &requested)?)
                })
                .await?;
            // The index owns immutable, commit-fed item/name facts. A location read
            // never borrows the SQLite writer, even when a cold asset list asks for
            // thousands of names in successive hundred-ID batches.
            let (stations, types, type_names, owner, limits) = (
                Arc::clone(&self.stations),
                Arc::clone(&self.types),
                Arc::clone(&self.type_names),
                selected.character_id,
                self.limits,
            );
            let graph = self
                .work
                .submit(move || -> Result<Arc<Graph>> {
                    let mut placed = Vec::with_capacity(rocks.len());
                    if let Some(space) = &space {
                        for rock in rocks {
                            if let Some((type_id, position)) = space.belt_asteroid_blocking(system, rock)? {
                                placed.push((u64::try_from(rock)?, u64::from(type_id), position));
                            }
                        }
                    }
                    Ok(Arc::new(project_items(
                        owner,
                        names
                            .iter()
                            .map(|(item, station)| (item.as_ref(), *station)),
                        |station| {
                            stations
                                .get(&station)
                                .copied()
                                .context("unverified item station")
                        },
                        |type_id| {
                            let facts = types.classify(type_id)?;
                            ensure!(
                                facts.category_id == 6
                                    || CONTAINER_GROUPS.contains(&facts.group_id),
                                "location lookup supports assembled ships and containers"
                            );
                            Ok(())
                        },
                        |type_id| {
                            type_names
                                .get(&type_id)
                                .map(|(name, id)| (name.as_str(), *id))
                                .context("type display name missing")
                        },
                        &placed,
                        limits,
                    )?))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                "location selection changed during preparation"
            );
            if requested.len() >= 64 {
                use std::sync::atomic::Ordering::Relaxed;
                let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                self.sample_nanos.fetch_add(ns, Relaxed);
                self.sample_max_nanos.fetch_max(ns, Relaxed);
                let count = self.sample_count.fetch_add(1, Relaxed) + 1;
                if count % 64 == 0 {
                    eprintln!(
                        "location batches: samples={count} mean_us={:.1} max_us={:.1}",
                        self.sample_nanos.load(Relaxed) as f64 / count as f64 / 1000.0,
                        self.sample_max_nanos.load(Relaxed) as f64 / 1000.0
                    );
                }
            }
            Ok(ServiceReply::graph(graph))
        })
    }
}
fn requested_ids(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Vec<u64>> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs), Some(Value::Dict(fields)) if fields.is_empty()),
            "location methods take no keywords"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        bail!("invalid location arguments")
    };
    ensure!(args.len() == 1, "location lookup takes one argument");
    let value = graph
        .nodes
        .get(args[0])
        .context("missing location argument")?;
    // A location ID, or None when the value names no location: the client primes whatever
    // IDs a result holds, including 0 for a contract's unset start or end (contractsearch
    // SearchContracts -> cfg Prime), and such an ID simply has no row, as with owners.
    let positive = |value: &Value| -> Result<Option<u64>> {
        // The native cache asks for assembled item IDs as Python longs even
        // when their magnitude fits an I4. Preserve the shared signed-I8 bound.
        let value = crate::bulk_service::integer(value)?;
        Ok((value > 0).then_some(value as u64))
    };
    let requested = match method {
        b"GetLocationsEx" => positive(value)?.into_iter().collect(),
        b"GetMultiLocationsEx" => {
            let (Value::List(ids) | Value::Tuple(ids)) = value else {
                bail!("location batch must be a finite sequence")
            };
            ensure!(
                ids.len() <= MAX_LOCATION_LOOKUP,
                "location batch exceeds bounds"
            );
            let mut requested = BTreeSet::new();
            for &id in ids {
                let value = graph.nodes.get(id).context("missing location batch value")?;
                requested.extend(positive(value)?);
            }
            requested
        }
        _ => bail!("unsupported location method"),
    };
    Ok(requested.into_iter().collect())
}
fn prepare_stations(baseline: &BulkBaseline) -> Result<BTreeMap<u64, [f64; 3]>> {
    let map = baseline.proof()?.open_verified_map_snapshot()?;
    let tables = map
        .tables()
        .iter()
        .filter(|table| table.source_name == "npcStations")
        .collect::<Vec<_>>();
    ensure!(
        tables.len() == 1 && tables[0].rows > 0 && tables[0].rows <= MAX_STATIONS as u64,
        "station coordinate source bounds"
    );
    let table = tables[0];
    let mut indices = Vec::with_capacity(4);
    for (name, declaration) in [
        ("stationID", "INTEGER"),
        ("x", "REAL"),
        ("y", "REAL"),
        ("z", "REAL"),
    ] {
        let found = table
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.name == name)
            .collect::<Vec<_>>();
        ensure!(
            found.len() == 1 && found[0].1.matches_declaration(declaration)?,
            "station coordinate source descriptor"
        );
        indices.push(found[0].0);
    }
    let mut stations = BTreeMap::new();
    map.visit_rows("npcStations", |_, row| {
        let ValueRef::Integer(id) = row.cell(indices[0])? else {
            return Err(crucysian_storage::Error::Integrity(
                "invalid station coordinate identity".into(),
            ));
        };
        let coordinates = [
            coordinate(row.cell(indices[1])?)?,
            coordinate(row.cell(indices[2])?)?,
            coordinate(row.cell(indices[3])?)?,
        ];
        if id <= 0
            || stations.len() >= MAX_STATIONS
            || stations.insert(id as u64, coordinates).is_some()
        {
            return Err(crucysian_storage::Error::Integrity(
                "invalid or duplicate station coordinates".into(),
            ));
        }
        Ok(())
    })?;
    ensure!(
        stations.len() as u64 == table.rows,
        "station coordinate row count mismatch"
    );
    Ok(stations)
}
fn coordinate(cell: ValueRef<'_>) -> crucysian_storage::Result<f64> {
    let value = match cell {
        ValueRef::Real(value) => value,
        ValueRef::Integer(value) => value as f64,
        _ => {
            return Err(crucysian_storage::Error::Integrity(
                "station coordinate is not numeric".into(),
            ));
        }
    };
    if !value.is_finite() {
        return Err(crucysian_storage::Error::Integrity(
            "station coordinate is not finite".into(),
        ));
    }
    Ok(value)
}
use crucysian_protocol::push;
#[cfg(test)]
fn project(
    snapshot: &crucysian_storage::location_lookup::DockedItemLocations,
    coordinates: [f64; 3],
    validate_ship: impl Fn(u64) -> Result<()>,
    limits: Limits,
) -> Result<Graph> {
    project_items(
        snapshot.profile.character_id,
        snapshot
            .items
            .iter()
            .map(|item| (item, snapshot.profile.station_id.expect("docked fixture"))),
        |_| Ok(coordinates),
        validate_ship,
        |_| Ok(("", None)),
        &[],
        limits,
    )
}
fn project_items<'a, 'n>(
    owner: u64,
    items: impl ExactSizeIterator<
        Item = (
            &'a crucysian_storage::location_lookup::DockedItemLocation,
            u64,
        ),
    >,
    coordinates: impl Fn(u64) -> Result<[f64; 3]>,
    validate_ship: impl Fn(u64) -> Result<()>,
    default_name: impl Fn(u64) -> Result<(&'n str, Option<i64>)>,
    rocks: &[(u64, u64, [f64; 3])],
    limits: Limits,
) -> Result<Graph> {
    let len = items.len().checked_add(rocks.len()).context("location row overflow")?;
    ensure!(
        len <= MAX_LOCATION_LOOKUP && len <= limits.container_items,
        "location reply row budget"
    );
    let count = len
        .checked_mul(7)
        .and_then(|n| n.checked_add(9))
        .context("location graph overflow")?;
    ensure!(count <= limits.nodes, "location graph node budget");
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(count),
    };
    let header = HEADER
        .iter()
        .map(|name| push(&mut graph, Value::Bytes(name.to_vec())))
        .collect();
    let header = push(&mut graph, Value::List(header));
    let mut rows = Vec::with_capacity(len);
    for (location, station) in items {
        let item = &location.item;
        ensure!(
            item.item.owner_id == owner && item.encoded_singleton == 1 && item.item.quantity == 1,
            "location item is not an assembled owned item"
        );
        validate_ship(item.item.type_id)?;
        let (name, name_id) = match location.custom_name.as_deref() {
            Some(name) => (name, None),
            None => default_name(item.item.type_id)?,
        };
        rows.push(location_row(&mut graph, item.item.id, name, coordinates(station)?, name_id)?);
    }
    for &(id, type_id, position) in rocks {
        let (name, name_id) = default_name(type_id)?;
        rows.push(location_row(&mut graph, id, name, position, name_id)?);
    }
    let rows = push(&mut graph, Value::List(rows));
    graph.root = push(&mut graph, Value::Tuple(vec![header, rows]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
/// One `evelocations` row in `HEADER` order.
fn location_row(
    graph: &mut Graph,
    id: u64,
    name: &str,
    coordinates: [f64; 3],
    name_id: Option<i64>,
) -> Result<usize> {
    ensure!(
        coordinates.iter().all(|v| v.is_finite()),
        "invalid location coordinates"
    );
    ensure!(
        name.len() <= 4096 && !name.contains('\0'),
        "invalid known location name"
    );
    let values = [
        Value::Int(i64::try_from(id)?),
        Value::Unicode(name.to_owned()),
        Value::Float(coordinates[0]),
        Value::Float(coordinates[1]),
        Value::Float(coordinates[2]),
        name_id.map_or(Value::None, Value::Int),
    ]
    .into_iter()
    .map(|value| push(graph, value))
    .collect();
    Ok(push(graph, Value::List(values)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::{fixture, request};
    use crucysian_protocol::{decode, rpc::build_service_request_payload};
    use rusqlite::Connection;

    fn batch(values: Vec<Value>) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(b"GetMultiLocationsEx".to_vec())],
        };
        let values = values
            .into_iter()
            .map(|value| push(&mut graph, value))
            .collect();
        let values = push(&mut graph, Value::List(values));
        let args = push(&mut graph, Value::Tuple(vec![values]));
        let payload = build_service_request_payload(&graph, 0, args, None, &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        Ok(ServiceRequest::decode(
            &graph,
            graph.root,
            &[],
            Limits::default(),
        )?)
    }
    #[test]
    fn location_arguments_keep_i8_identity_and_reject_unbounded_or_ambiguous_forms() -> Result<()> {
        let wide = 9_000_000_000_000_000_000_i64;
        assert_eq!(
            requested_ids(
                &request("GetLocationsEx", vec![Value::Int(wide)], false)?,
                &[]
            )?,
            vec![wide as u64]
        );
        assert_eq!(
            requested_ids(
                &batch(vec![Value::Int(wide), Value::Int(1), Value::Int(wide)])?,
                &[]
            )?,
            vec![1, wide as u64]
        );
        assert!(requested_ids(&batch(vec![])?, &[])?.is_empty());
        // IDs that name no location (a contract's unset end) are skipped, not refused.
        assert!(requested_ids(&batch(vec![Value::Int(0), Value::Int(-1)])?, &[])?.is_empty());
        assert!(requested_ids(&request("GetLocationsEx", vec![Value::Int(0)], false)?, &[])?.is_empty());
        for query in [
            request("GetLocationsEx", vec![Value::Bool(true)], false)?,
            request("GetLocationsEx", vec![Value::Int(1)], true)?,
            request("GetLocationsEx", vec![], false)?,
            request("GetLocationsEx", vec![Value::Int(1), Value::Int(2)], false)?,
            request("GetMultiLocationsEx", vec![Value::Int(1)], false)?,
            request("UnsupportedLocation", vec![Value::Int(1)], false)?,
            batch(vec![Value::Int(1); MAX_LOCATION_LOOKUP + 1])?,
            batch(vec![Value::Unicode("123".into())])?,
        ] {
            assert!(requested_ids(&query, &[]).is_err());
        }
        assert!(coordinate(ValueRef::Null).is_err());
        assert!(coordinate(ValueRef::Real(f64::NAN)).is_err());
        assert!(coordinate(ValueRef::Real(f64::INFINITY)).is_err());
        assert_eq!(
            coordinate(ValueRef::Integer(0))?,
            0.0,
            "a genuine numeric zero is not a missing-coordinate fallback"
        );
        Ok(())
    }
    #[test]
    fn actual_item_name_and_station_coordinates_roundtrip_without_inventing_an_unnamed_ship_title()
    -> Result<()> {
        let fixture = fixture()?;
        let profile = fixture
            .storage
            .character_state_snapshot(fixture.account, fixture.character)?;
        let unnamed = fixture.storage.docked_item_locations(
            fixture.account,
            fixture.character,
            profile.context_revision,
            vec![profile.ship_item_id],
        )?;
        let coordinates = [1.234567890123456e16, -7.654321098765432e17, 9.875e18];
        let ship = |type_id| {
            ensure!(type_id == 10, "not a synthetic verified ship");
            Ok(())
        };
        let graph = project(&unnamed, coordinates, ship, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(tuple) = &graph.nodes[graph.root] else {
            bail!("location tuple required")
        };
        let Value::List(header) = &graph.nodes[tuple[0]] else {
            bail!("location header required")
        };
        assert_eq!(
            header
                .iter()
                .map(|&id| resolve_bytes(&graph, id, &[]))
                .collect::<crucysian_protocol::Result<Vec<_>>>()?,
            HEADER
        );
        let Value::List(rows) = &graph.nodes[tuple[1]] else {
            bail!("location rows required")
        };
        let Value::List(row) = &graph.nodes[rows[0]] else {
            bail!("location row required")
        };
        assert_eq!(
            row.iter()
                .map(|&id| graph.nodes[id].clone())
                .collect::<Vec<_>>(),
            vec![
                Value::Int(profile.ship_item_id as i64),
                Value::Unicode(String::new()),
                Value::Float(coordinates[0]),
                Value::Float(coordinates[1]),
                Value::Float(coordinates[2]),
                Value::None
            ]
        );
        let conn = Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        conn.execute(
            "UPDATE item_custom_names SET custom_name='Pilot’s actual hull' WHERE item_id=?1",
            [profile.ship_item_id as i64],
        )?;
        let named = fixture.storage.docked_item_locations(
            fixture.account,
            fixture.character,
            profile.context_revision,
            vec![profile.ship_item_id],
        )?;
        let graph = project(&named, coordinates, ship, Limits::default())?;
        assert!(
            graph
                .nodes
                .contains(&Value::Unicode("Pilot’s actual hull".into()))
        );
        assert!(
            project(
                &named,
                coordinates,
                |_| bail!("type is not a verified ship"),
                Limits::default()
            )
            .is_err()
        );
        assert!(project(&named, [f64::NAN, 0.0, 0.0], ship, Limits::default()).is_err());
        assert!(
            project(
                &named,
                coordinates,
                ship,
                Limits {
                    nodes: 9,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            project(
                &named,
                coordinates,
                ship,
                Limits {
                    bytes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        drop(conn);
        fixture.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn a_belt_rock_row_takes_its_type_name_at_its_position() -> Result<()> {
        let rock = crucysian_domain::ids::belt_asteroid_id(40_008_607, 0).unwrap() as u64;
        let position = [1.5e11, -2.25e10, 3.0e9];
        let name = |type_id| {
            ensure!(type_id == 1230, "not the rock's type");
            Ok(("Veldspar", Some(235_510)))
        };
        let none = std::iter::empty::<(&crucysian_storage::location_lookup::DockedItemLocation, u64)>();
        let graph = project_items(1, none, |_| bail!("no station"), |_| bail!("no item"), name, &[(rock, 1230, position)], Limits::default())?;
        let graph = decode(&encode_legacy(&graph, Limits::default())?, Limits::default())?;
        let Value::Tuple(tuple) = &graph.nodes[graph.root] else { bail!("location tuple required") };
        let Value::List(rows) = &graph.nodes[tuple[1]] else { bail!("location rows required") };
        let Value::List(row) = &graph.nodes[rows[0]] else { bail!("location row required") };
        assert_eq!(
            row.iter().map(|&id| graph.nodes[id].clone()).collect::<Vec<_>>(),
            vec![
                Value::Int(rock as i64),
                Value::Unicode("Veldspar".into()),
                Value::Float(position[0]),
                Value::Float(position[1]),
                Value::Float(position[2]),
                Value::Int(235_510),
            ]
        );
        let none = std::iter::empty::<(&crucysian_storage::location_lookup::DockedItemLocation, u64)>();
        assert!(project_items(1, none, |_| bail!("no station"), |_| bail!("no item"), name, &[(rock, 1230, [f64::NAN, 0.0, 0.0])], Limits::default()).is_err());
        Ok(())
    }
}
