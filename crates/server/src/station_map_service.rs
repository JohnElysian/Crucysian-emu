//! Source-bound station extra information for the host.
//!
//! Station/operation-service rows use the verified target map and operation
//! masks. The serviceID-only third rowset is a documented project policy, not
//! a claim about the historical server's complete services descriptor.
use crate::{
    bulk_publication::{VerifiedBulkPublication, VerifiedMapSnapshot},
    bulk_service::BulkBaseline,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
    station_item_service::StationItemFacts,
};
use anyhow::{Context, Result, ensure};
use crucysian_cache::native_bulk::{NativeRowset, NormalizedCell, RowsetBase};
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, pack_dbrow_literals, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::{
    Error as StorageError, Storage,
    static_snapshot::{SnapshotRow, SnapshotTable, StaticSnapshot},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_STATIONS: usize = 100_000;
const MAX_OPERATIONS: usize = 4096;
const MAX_PAIRS: usize = MAX_OPERATIONS * 31;

/// Prepared synchronously before listening, off the I/O and simulation threads.
/// Drop this object and its baseline before explicitly shutting down Storage.
pub struct StationMapService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
    owner_systems: BTreeMap<u32, Arc<Graph>>,
    /// The same `solarSystemID` rowset with no rows, for owners holding no station.
    no_stations: Arc<Graph>,
    item_facts: Box<[StationItemFacts]>,
    non_conquerable_stations: Box<[u32]>,
    solar_systems: SolarSystemRows,
    _baseline: Arc<BulkBaseline>,
}
impl StationMapService {
    pub fn prepare(
        storage: Storage,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        Self::prepare_using(storage, baseline, strings, limits, |proof| {
            proof.open_verified_map_snapshot()
        })
    }

    pub(crate) fn prepare_preverified(
        storage: Storage,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        verified: VerifiedMapSnapshot,
    ) -> Result<Self> {
        Self::prepare_using(storage, baseline, strings, limits, |proof| {
            verified.consume(proof)
        })
    }

    fn prepare_using(
        storage: Storage,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        map: impl FnOnce(&VerifiedBulkPublication) -> Result<StaticSnapshot>,
    ) -> Result<Self> {
        let proof = baseline.proof()?;
        ensure!(
            proof.uses_storage(&storage),
            "station map belongs to a different storage authority"
        );
        ensure!(
            matches_target_marshal_table(&strings),
            "marshal string table mismatch"
        );
        // The returned transaction has already compared original map data with
        // this publication. It stays open only through graph preparation.
        let snapshot = map(&proof)?;
        let stations = table(snapshot.tables(), "npcStations")?;
        let ops = table(snapshot.tables(), "cache_2209999")?;
        ensure!(
            stations.rows > 0
                && stations.rows <= MAX_STATIONS as u64
                && ops.rows > 0
                && ops.rows <= MAX_OPERATIONS as u64,
            "station source exceeds preparation bounds"
        );
        let station_cols = indices(
            stations,
            &[
                "stationID",
                "solarSystemID",
                "ownerID",
                "operationID",
                "typeID",
            ],
        )?;
        let operation_cols = indices(ops, &["operationID", "serviceMask"])?;
        let conquerable_column = indices(stations, &["isConquerable"])?[0];
        let mut station_rows = Vec::with_capacity(stations.rows as usize);
        let mut non_conquerable_stations = Vec::with_capacity(stations.rows as usize);
        let mut seen = BTreeSet::new();
        snapshot.visit_rows("npcStations", |_, row| {
            let values = integers::<5>(&row, &station_cols)?;
            if !seen.insert(values[0]) {
                return Err(StorageError::Integrity("duplicate station ID".into()));
            }
            match row.cell(conquerable_column)? {
                NormalizedCell::Integer(0) => non_conquerable_stations.push(values[0] as u32),
                NormalizedCell::Integer(1) => {}
                _ => {
                    return Err(StorageError::Integrity(
                        "invalid station conquerable flag".into(),
                    ));
                }
            }
            station_rows.push(values);
            Ok(())
        })?;
        let mut operations = BTreeMap::new();
        snapshot.visit_rows("cache_2209999", |_, row| {
            let values = integers::<2>(&row, &operation_cols)?;
            if operations.insert(values[0], values[1]).is_some() {
                return Err(StorageError::Integrity("duplicate operation ID".into()));
            }
            Ok(())
        })?;
        ensure!(
            station_rows
                .iter()
                .all(|row| operations.contains_key(&row[3])),
            "station operation is absent from verified cache"
        );
        let reply = build_reply(&station_rows, &operations, limits)?;
        let owner_systems = prepare_owner_systems(&proof, &station_rows, limits)?;
        let mut no_stations = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        no_stations.root = rowset(&mut no_stations, &[b"solarSystemID"], &[] as &[[i32; 1]], limits.bytes)?;
        encode_legacy(&no_stations, limits)?;
        let mut item_facts = station_rows
            .iter()
            .map(|row| StationItemFacts::from_verified_row(*row, operations[&row[3]]))
            .collect::<Result<Vec<_>>>()?;
        item_facts.sort_unstable_by_key(|facts| facts.station_id);
        non_conquerable_stations.sort_unstable();
        drop(snapshot);
        let solar_systems = SolarSystemRows::prepare(&proof)?;
        ensure!(
            item_facts
                .iter()
                .all(|facts| solar_systems.find(facts.solar_system_id).is_ok()),
            "station parent absent from verified solar-system source"
        );
        Ok(Self {
            storage,
            strings,
            reply: Arc::new(reply),
            owner_systems,
            no_stations: Arc::new(no_stations),
            item_facts: item_facts.into_boxed_slice(),
            non_conquerable_stations: non_conquerable_stations.into_boxed_slice(),
            solar_systems,
            _baseline: baseline,
        })
    }
    pub(crate) fn uses_storage(&self, storage: &Storage) -> bool {
        self.storage.same_authority(storage)
    }
    pub(crate) fn station_facts(&self, station_id: u64) -> Option<StationItemFacts> {
        let index = self
            .item_facts
            .binary_search_by_key(&station_id, |facts| u64::from(facts.station_id))
            .ok()?;
        Some(self.item_facts[index])
    }
    pub(crate) fn is_conquerable(&self, station_id: u32) -> bool {
        self.non_conquerable_stations
            .binary_search(&station_id)
            .is_err()
    }
    pub(crate) fn selected_station_item(
        &self,
        profile: &crucysian_storage::CharacterStateSnapshot,
    ) -> Result<StationItemFacts> {
        ensure!(
            profile.catalog_generation == self._baseline.generation()
                && sha256_matches_hex(
                    &profile.catalog_manifest_sha256,
                    self._baseline.manifest_sha256()
                ),
            "station item publication mismatch"
        );
        let index = self
            .item_facts
            .binary_search_by_key(&profile.docked_station()?, |facts| u64::from(facts.station_id))
            .map_err(|_| anyhow::anyhow!("selected NPC station is absent from verified map"))?;
        let facts = self.item_facts[index];
        ensure!(
            u64::from(facts.solar_system_id) == profile.solar_system_id,
            "selected station parent changed"
        );
        Ok(facts)
    }
    pub(crate) fn selected_station_inventory_item(
        &self,
        profile: &crucysian_storage::CharacterStateSnapshot,
    ) -> Result<crucysian_storage::inventory::InventoryItem> {
        Ok(self.selected_station_item(profile)?.inventory_item())
    }
    /// The local NPC office-capacity policy never applies to conquerable
    /// stations, whose capacity can depend on independently mutable upgrades.
    pub(crate) fn selected_station_has_npc_capacity_policy(
        &self,
        profile: &crucysian_storage::CharacterStateSnapshot,
    ) -> Result<bool> {
        let facts = self.selected_station_item(profile)?;
        Ok(self
            .non_conquerable_stations
            .binary_search(&facts.station_id)
            .is_ok())
    }
    /// Preserve the source row's descriptor and cells, projecting only its
    /// client-evidenced inherited NPC faction when the direct cell is null.
    pub(crate) fn solar_system_row(
        &self,
        system_id: u32,
    ) -> Result<(RowsetBase, Vec<Value>, usize)> {
        let ordinal = self.solar_systems.find(system_id)?;
        let (base, extra, _) = self
            .solar_systems
            .rows
            .fragment(ordinal..ordinal + 1, 1)?
            .into_overlay();
        let Some(Value::NewObj { list, .. }) = extra.first() else {
            anyhow::bail!("verified solar-system fragment changed shape");
        };
        ensure!(list.len() == 1, "solar-system row fragment is incomplete");
        if let Some(projected) = &self.solar_systems.projected[ordinal] {
            let root = base.graph().nodes.len();
            return Ok((base, vec![projected.clone()], root));
        }
        Ok((base, vec![], list[0]))
    }

    /// Refuses an ID that is not a solar system in the verified map.
    pub(crate) fn require_solar_system(&self, system_id: u32) -> Result<()> {
        self.solar_systems.find(system_id).map(|_| ())
    }
    /// A solar system's (constellation, region) in the verified map.
    pub(crate) fn system_parents(&self, system_id: u32) -> Option<(u32, u32)> {
        self.solar_systems.parents(system_id)
    }
}

struct SolarSystemRows {
    rows: NativeRowset,
    index: Box<[(u32, usize)]>,
    /// Each system's constellation and region, sorted by system.
    parents: Box<[(u32, u32, u32)]>,
    projected: Box<[Option<Value>]>,
}
impl SolarSystemRows {
    fn prepare(proof: &VerifiedBulkPublication) -> Result<Self> {
        let rows = proof.load_verified_source(1_400_011, 64 * 1024 * 1024)?;
        ensure!(
            rows.source().rows > 0 && rows.source().rows <= 100_000,
            "solar-system source bounds"
        );
        let columns = rows
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name == "solarSystemID")
            .collect::<Vec<_>>();
        ensure!(
            columns.len() == 1 && columns[0].1.db_type == 3,
            "solar-system identity descriptor mismatch"
        );
        let column = columns[0].0;
        let source_column = |name: &str| -> Result<usize> {
            let matches = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, column)| column.name == name)
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            ensure!(matches.len() == 1, "missing or ambiguous system {name}");
            Ok(matches[0])
        };
        let security_column = source_column("security")?;
        let constellation_column = source_column("constellationID")?;
        let faction_column = source_column("factionID")?;
        ensure!(
            rows.columns()[faction_column].db_type == 3,
            "unexpected faction descriptor"
        );
        let regions = faction_locations(proof, 1_400_009, "regionID", None)?;
        let constellations =
            faction_locations(proof, 1_400_010, "constellationID", Some("regionID"))?;
        let faction_rows = proof.load_verified_source(3_200_015, 64 * 1024 * 1024)?;
        let faction_id_column = named_column(&faction_rows, "factionID")?;
        let mut known_factions = BTreeSet::new();
        for row in faction_rows.normalized_rows()? {
            let row = row?;
            ensure!(
                known_factions.insert(source_id(row.cells[faction_id_column])?),
                "duplicate faction identity"
            );
        }
        for (_, (_, faction)) in regions.iter().chain(constellations.iter()) {
            ensure!(
                faction.is_none_or(|f| known_factions.contains(&f)),
                "unknown map faction"
            );
        }
        let (fixed_offset, null_bit, raw_size) = faction_layout(&rows, faction_column)?;
        let (base, _, _) = rows.fragment(0..1, 1)?.into_overlay();
        let source_rows = match &base.graph().nodes[base.graph().root] {
            Value::NewObj { list, .. } => list,
            _ => anyhow::bail!("invalid solar-system rowset"),
        };
        let mut projected = vec![None; rows.source().rows];
        let mut index = Vec::with_capacity(rows.source().rows);
        let mut parents = Vec::with_capacity(rows.source().rows);
        for row in rows.normalized_rows()? {
            let row = row?;
            let NormalizedCell::Integer(id) = row.cells[column] else {
                anyhow::bail!("solar-system identity is not an integer");
            };
            ensure!(
                (1..=i64::from(i32::MAX)).contains(&id),
                "invalid solar-system identity"
            );
            index.push((id as u32, row.ordinal));
            let constellation = source_id(row.cells[constellation_column])?;
            let &(region, constellation_faction) = constellations
                .get(&constellation)
                .context("system constellation missing")?;
            let region = region.context("constellation region missing")?;
            parents.push((id as u32, constellation, region));
            let &(_, region_faction) = regions
                .get(&region)
                .context("constellation region absent")?;
            let direct_faction = optional_source_id(row.cells[faction_column])?;
            ensure!(
                direct_faction.is_none_or(|f| known_factions.contains(&f)),
                "unknown system faction"
            );
            if direct_faction.is_none()
                && let Some(faction) = constellation_faction.or(region_faction)
            {
                let Value::DbRow {
                    descriptor,
                    packed,
                    objects,
                } = &base.graph().nodes[source_rows[row.ordinal]]
                else {
                    anyhow::bail!("solar-system row is not DBRow");
                };
                let mut raw = unpack_row(packed, raw_size)?;
                ensure!(
                    (raw[null_bit / 8] & (1 << (null_bit % 8))) != 0,
                    "source faction is not null"
                );
                raw[null_bit / 8] &= !(1 << (null_bit % 8));
                raw[fixed_offset..fixed_offset + 4]
                    .copy_from_slice(&(faction as i32).to_le_bytes());
                projected[row.ordinal] = Some(Value::DbRow {
                    descriptor: *descriptor,
                    packed: pack_dbrow_literals(&raw, 1024)?,
                    objects: objects.clone(),
                });
            }
            match row.cells[security_column] {
                NormalizedCell::Null => {}
                NormalizedCell::Real(security)
                    if security.is_finite() && (-1.0..=1.0).contains(&security) => {}
                NormalizedCell::Integer(security) if (-1..=1).contains(&security) => {}
                _ => anyhow::bail!("invalid system security value"),
            }
        }
        index.sort_unstable_by_key(|&(id, _)| id);
        parents.sort_unstable_by_key(|&(id, _, _)| id);
        ensure!(
            index.len() == rows.source().rows
                && index.windows(2).all(|pair| pair[0].0 != pair[1].0),
            "solar-system source has duplicate or missing rows"
        );
        Ok(Self {
            rows,
            index: index.into_boxed_slice(),
            parents: parents.into_boxed_slice(),
            projected: projected.into_boxed_slice(),
        })
    }
    /// A system's (constellation, region).
    fn parents(&self, system_id: u32) -> Option<(u32, u32)> {
        let at = self.parents.binary_search_by_key(&system_id, |&(id, _, _)| id).ok()?;
        let (_, constellation, region) = self.parents[at];
        Some((constellation, region))
    }
    fn find(&self, system_id: u32) -> Result<usize> {
        let index = self
            .index
            .binary_search_by_key(&system_id, |&(id, _)| id)
            .map_err(|_| anyhow::anyhow!("solar system absent from verified source"))?;
        Ok(self.index[index].1)
    }
}

fn named_column(rows: &NativeRowset, name: &str) -> Result<usize> {
    let found = rows
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name == name)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    ensure!(found.len() == 1, "missing or ambiguous location column");
    Ok(found[0])
}
fn source_id(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        anyhow::bail!("invalid map location identity")
    };
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&value),
        "map identity out of range"
    );
    Ok(value as u32)
}
fn optional_source_id(cell: NormalizedCell<'_>) -> Result<Option<u32>> {
    if matches!(cell, NormalizedCell::Null) {
        Ok(None)
    } else {
        Ok(Some(source_id(cell)?))
    }
}
fn faction_locations(
    proof: &VerifiedBulkPublication,
    source: u64,
    key: &str,
    parent: Option<&str>,
) -> Result<BTreeMap<u32, (Option<u32>, Option<u32>)>> {
    let rows = proof.load_verified_source(source, 64 * 1024 * 1024)?;
    ensure!(
        rows.source().rows > 0 && rows.source().rows <= 100_000,
        "map location bound"
    );
    let id = named_column(&rows, key)?;
    let faction = named_column(&rows, "factionID")?;
    let parent = parent.map(|name| named_column(&rows, name)).transpose()?;
    let mut output = BTreeMap::new();
    for row in rows.normalized_rows()? {
        let row = row?;
        let id = source_id(row.cells[id])?;
        let parent = parent
            .map(|column| source_id(row.cells[column]))
            .transpose()?;
        let faction = optional_source_id(row.cells[faction])?;
        ensure!(
            output.insert(id, (parent, faction)).is_none(),
            "duplicate map location"
        );
    }
    Ok(output)
}
/// Match the existing DBRow decoder's width ordering and null bitmap while
/// preserving every source byte and object cell except the one projected I4.
fn faction_layout(rows: &NativeRowset, faction: usize) -> Result<(usize, usize, usize)> {
    let width = |kind| -> Result<Option<usize>> {
        Ok(match kind {
            11 => Some(0),
            16 | 17 => Some(1),
            2 | 18 => Some(2),
            3 | 19 | 4 => Some(4),
            20 | 21 | 5 | 6 | 64 => Some(8),
            128..=130 => None,
            _ => anyhow::bail!("unsupported source row column"),
        })
    };
    let widths = rows
        .columns()
        .iter()
        .map(|c| width(c.db_type))
        .collect::<Result<Vec<_>>>()?;
    let fixed = widths.iter().flatten().copied().sum::<usize>();
    let booleans = widths.iter().filter(|w| **w == Some(0)).count();
    let offset = widths.iter().flatten().filter(|&&w| w > 4).sum::<usize>()
        + widths[..faction].iter().filter(|w| **w == Some(4)).count() * 4;
    let null_bit = fixed * 8 + booleans + faction;
    let size = (fixed * 8 + booleans + widths.len()).div_ceil(8);
    ensure!(
        offset + 4 <= size && null_bit / 8 < size && size <= 1024,
        "invalid map row layout"
    );
    Ok((offset, null_bit, size))
}
fn unpack_row(input: &[u8], length: usize) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(length);
    let mut pos = 0;
    while pos < input.len() && output.len() < length {
        let marker = input[pos];
        pos += 1;
        for (half, nibble) in [marker & 15, marker >> 4].into_iter().enumerate() {
            if output.len() == length {
                break;
            }
            if pos == input.len() && half == 1 {
                break;
            }
            if pos == input.len() && nibble < 8 {
                anyhow::bail!("truncated map row");
            }
            let count = if nibble >= 8 {
                usize::from(nibble - 8 + 1)
            } else {
                usize::from(8 - nibble)
            };
            ensure!(count <= length - output.len(), "invalid map row run");
            if nibble >= 8 {
                output.resize(output.len() + count, 0);
            } else {
                ensure!(count <= input.len() - pos, "truncated map row literal");
                output.extend_from_slice(&input[pos..pos + count]);
                pos += count;
            }
        }
    }
    ensure!(pos == input.len(), "trailing map row data");
    output.resize(length, 0);
    Ok(output)
}

impl ServiceHandler for StationMapService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "session belongs to a different storage authority"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(s)) => s.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs), Some(Value::Dict(entries)) if entries.is_empty()),
                    "station extra info takes no keyword arguments"
                );
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("station lookup requires tuple arguments");
            };
            match method {
                b"GetStationExtraInfo" => {
                    ensure!(args.is_empty(), "station extra info takes no arguments");
                    Ok(Arc::clone(&self.reply))
                }
                b"GetStationSolarSystemsByOwner" => {
                    ensure!(args.len() == 1, "station owner lookup takes one identity");
                    let owner = crate::bulk_service::integer(
                        graph.nodes.get(args[0]).context("station owner missing")?,
                    )?;
                    // A player corporation owns no stations: none can exist before
                    // outposts and conquerable stations do.
                    if crucysian_domain::ids::is_player_corporation(owner) {
                        return Ok(Arc::clone(&self.no_stations));
                    }
                    let owner = u32::try_from(owner)?;
                    Ok(Arc::clone(self.owner_systems.get(&owner).context(
                        "station ownership is not in the verified NPC corporation catalog",
                    )?))
                }
                _ => anyhow::bail!("unsupported station map method"),
            }
        })
    }
}

/// Exact immutable NPC station ownership, prepared once from the retained
/// publication. A corporation with no stations has a real empty relation;
/// unknown/player-owned station authorities are not inferred to be empty.
fn prepare_owner_systems(
    proof: &VerifiedBulkPublication,
    stations: &[[i32; 5]],
    limits: Limits,
) -> Result<BTreeMap<u32, Arc<Graph>>> {
    let corporations = proof.load_verified_source(2_800_006, 64 * 1024 * 1024)?;
    ensure!(
        corporations.source().rows > 0 && corporations.source().rows <= 4096,
        "station-owner corporation source bounds"
    );
    let column = named_column(&corporations, "corporationID")?;
    let mut owners = BTreeMap::<u32, BTreeSet<i32>>::new();
    for row in corporations.normalized_rows()? {
        let row = row?;
        let owner = source_id(row.cells[column])?;
        ensure!(
            owners.insert(owner, BTreeSet::new()).is_none(),
            "duplicate station owner"
        );
    }
    for row in stations {
        owners
            .get_mut(&u32::try_from(row[2])?)
            .context("NPC station owner absent from corporation catalog")?
            .insert(row[1]);
    }
    let mut replies = BTreeMap::new();
    let mut retained_bytes = 0usize;
    let mut empty = None;
    for (owner, systems) in owners {
        let reply = if systems.is_empty() && empty.is_some() {
            Arc::clone(empty.as_ref().expect("checked empty reply"))
        } else {
            let rows = systems.iter().map(|system| [*system]).collect::<Vec<_>>();
            let mut graph = Graph {
                root: 0,
                nodes: Vec::new(),
            };
            graph.root = rowset(&mut graph, &[b"solarSystemID"], &rows, limits.bytes)?;
            encode_legacy(&graph, limits)?;
            retained_bytes = retained_bytes
                .checked_add(crate::cache_objects::graph_heap_bytes(&graph)?)
                .context("station owner reply memory overflow")?;
            ensure!(
                retained_bytes <= 4 * 1024 * 1024,
                "station owner replies exceed budget"
            );
            let reply = Arc::new(graph);
            if systems.is_empty() {
                empty = Some(Arc::clone(&reply));
            }
            reply
        };
        replies.insert(owner, reply);
    }
    Ok(replies)
}

fn table<'a>(tables: &'a [SnapshotTable], name: &str) -> Result<&'a SnapshotTable> {
    let mut matches = tables.iter().filter(|table| table.source_name == name);
    let t = matches
        .next()
        .ok_or_else(|| anyhow::anyhow!("required station table missing"))?;
    ensure!(matches.next().is_none(), "duplicate station table");
    Ok(t)
}
fn indices<const N: usize>(table: &SnapshotTable, names: &[&str; N]) -> Result<[usize; N]> {
    let mut result = [0; N];
    for (out, name) in result.iter_mut().zip(names) {
        let mut found = table
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name == *name && c.sqlite_type == "INTEGER");
        let (idx, _) = found
            .next()
            .ok_or_else(|| anyhow::anyhow!("required integer column missing"))?;
        ensure!(found.next().is_none(), "ambiguous source column");
        *out = idx;
    }
    Ok(result)
}
fn integers<const N: usize>(
    row: &SnapshotRow<'_>,
    columns: &[usize; N],
) -> std::result::Result<[i32; N], StorageError> {
    let mut result = [0; N];
    for (out, &i) in result.iter_mut().zip(columns) {
        let NormalizedCell::Integer(n) = row.cell(i)? else {
            return Err(StorageError::Integrity("station source cell type".into()));
        };
        *out = i32::try_from(n)
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| StorageError::Integrity("invalid station source integer".into()))?;
    }
    Ok(result)
}

fn build_reply(
    stations: &[[i32; 5]],
    operations: &BTreeMap<i32, i32>,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        !stations.is_empty()
            && stations.len() <= MAX_STATIONS
            && !operations.is_empty()
            && operations.len() <= MAX_OPERATIONS,
        "invalid station response size"
    );
    let mut pairs = Vec::new();
    let mut service_bits = BTreeSet::new();
    for (&id, &mask) in operations {
        ensure!(id > 0 && mask > 0, "invalid operation mask");
        for bit in 0..31 {
            let service = 1_i32 << bit;
            if mask & service != 0 {
                pairs.push([id, service]);
                service_bits.insert(service);
            }
        }
    }
    ensure!(
        pairs.len() <= MAX_PAIRS && !service_bits.is_empty(),
        "invalid operation service set"
    );
    let services: Vec<[i32; 1]> = service_bits.into_iter().map(|x| [x]).collect();
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let a = rowset(
        &mut graph,
        &[
            b"stationID",
            b"solarSystemID",
            b"ownerID",
            b"operationID",
            b"stationTypeID",
        ],
        stations,
        limits.bytes,
    )?;
    let b = rowset(
        &mut graph,
        &[b"operationID", b"serviceID"],
        &pairs,
        limits.bytes,
    )?;
    let c = rowset(&mut graph, &[b"serviceID"], &services, limits.bytes)?;
    graph.root = push(&mut graph, Value::Tuple(vec![a, b, c]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

fn rowset<const N: usize>(
    g: &mut Graph,
    columns: &[&[u8]; N],
    rows: &[[i32; N]],
    max_packed: usize,
) -> Result<usize> {
    let global = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut desc = Vec::with_capacity(N);
    for name in columns {
        let name = push(g, Value::Bytes(name.to_vec()));
        let kind = push(g, Value::Int(3));
        desc.push(push(g, Value::Tuple(vec![name, kind])));
    }
    let desc = push(g, Value::Tuple(desc));
    let desc = push(g, Value::Tuple(vec![desc]));
    let desc = push(g, Value::Tuple(vec![global, desc]));
    let desc = push(
        g,
        Value::Reduce {
            data: desc,
            list: vec![],
            dict: vec![],
        },
    );
    let cls = push(g, Value::Global(b"dbutil.CRowset".to_vec()));
    let cls = push(g, Value::Tuple(vec![cls]));
    let header = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(header, desc)]));
    let state = push(g, Value::Tuple(vec![cls, state]));
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        // Literal runs of up to eight bytes; implicit trailing zero null bits.
        let raw = row.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>();
        let packed = pack_dbrow_literals(&raw, max_packed)?;
        ids.push(push(
            g,
            Value::DbRow {
                descriptor: desc,
                packed,
                objects: vec![],
            },
        ));
    }
    Ok(push(
        g,
        Value::NewObj {
            data: state,
            list: ids,
            dict: vec![],
        },
    ))
}
use crucysian_protocol::push;

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode};
    #[test]
    fn source_masks_produce_station_rows_and_every_service_bit() -> Result<()> {
        let limits = Limits::default();
        let graph = build_reply(
            &[[101, 201, 301, 26, 401]],
            &BTreeMap::from([(26, 1 | 64 | 131072)]),
            limits,
        )?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let Value::Tuple(parts) = &graph.nodes[graph.root] else {
            panic!("tuple")
        };
        assert_eq!(parts.len(), 3);
        let rows = |idx| match &graph.nodes[parts[idx]] {
            Value::NewObj { list, .. } => list,
            _ => panic!("rowset"),
        };
        let (cols, station) = dbrow_cells(&graph, rows(0)[0])?;
        assert_eq!(
            cols.iter()
                .map(|c| resolve_bytes(&graph, c.name, &[]))
                .collect::<std::result::Result<Vec<_>, _>>()?,
            vec![
                b"stationID".as_slice(),
                b"solarSystemID",
                b"ownerID",
                b"operationID",
                b"stationTypeID"
            ]
        );
        assert_eq!(
            station,
            vec![
                DbCell::Signed(101),
                DbCell::Signed(201),
                DbCell::Signed(301),
                DbCell::Signed(26),
                DbCell::Signed(401)
            ]
        );
        let bits = rows(1)
            .iter()
            .map(|id| dbrow_cells(&graph, *id).map(|(_, cells)| cells))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            bits,
            vec![
                vec![DbCell::Signed(26), DbCell::Signed(1)],
                vec![DbCell::Signed(26), DbCell::Signed(64)],
                vec![DbCell::Signed(26), DbCell::Signed(131072)]
            ]
        );
        let services = rows(2)
            .iter()
            .map(|id| dbrow_cells(&graph, *id).map(|(_, cells)| cells))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            services,
            vec![
                vec![DbCell::Signed(1)],
                vec![DbCell::Signed(64)],
                vec![DbCell::Signed(131072)]
            ]
        );
        Ok(())
    }
    #[test]
    fn refuses_missing_data_and_small_limits() {
        assert!(build_reply(&[], &BTreeMap::new(), Limits::default()).is_err());
        assert!(
            build_reply(
                &[[1, 2, 3, 4, 5]],
                &BTreeMap::from([(4, 1)]),
                Limits {
                    bytes: 4,
                    ..Limits::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    #[ignore = "requires a private authority copy and the installed target client"]
    fn private_installed_station_preflight() -> Result<()> {
        use crate::bulk_publication::{test_client_profile, verify_native_bulk};
        use std::path::PathBuf;
        let local =
            std::fs::canonicalize(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../_local"))?;
        let db = std::fs::canonicalize(PathBuf::from(
            std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
                .ok_or_else(|| anyhow::anyhow!("private database path required"))?,
        ))?;
        ensure!(
            db.starts_with(&local),
            "station preflight requires a database inside _local"
        );
        let client = PathBuf::from(
            std::env::var_os("CRUCYSIAN_TEST_CLIENT")
                .ok_or_else(|| anyhow::anyhow!("target client path required"))?,
        );
        let storage = Storage::open(db, 4)?;
        let profile = test_client_profile(&storage)?;
        let proof = Arc::new(verify_native_bulk(&storage, &client, Arc::clone(&profile))?);
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::clone(&proof))?);
        let strings = profile.marshal_table().into();
        let service =
            StationMapService::prepare(storage.clone(), baseline, strings, Limits::default())?;
        let Value::Tuple(parts) = &service.reply.nodes[service.reply.root] else {
            panic!("tuple")
        };
        let lengths = parts
            .iter()
            .map(|&id| match &service.reply.nodes[id] {
                Value::NewObj { list, .. } => list.len(),
                _ => panic!("rowset"),
            })
            .collect::<Vec<_>>();
        assert_eq!(lengths, vec![5185, 690, 24]);
        drop(service);
        drop(proof);
        storage.shutdown()?;
        Ok(())
    }
}
