//! Target config owner lookups. Static NPC identities are prepared from the
//! retained target bulk; player identities are requested public SQLite facts.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_type_catalog::CharacterTypeCatalog,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
    wire::{Cell, Out, sql_cells},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    owner_lookup::{MAX_OWNER_LOOKUP, OrganizationScope, PublicCharacterOwner},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const OWNER_METHODS: &[&str] = &[
    "GetOwnersEx",
    "GetMultiOwnersEx",
    "GetCorpTickerNamesEx",
    "GetMultiCorpTickerNamesEx",
    "GetAllianceShortNamesEx",
    "GetMultiAllianceShortNamesEx",
];
const MAX_STATIC_OWNERS: usize = 100_000;
const MAX_STATIC_BYTES: usize = 32 * 1024 * 1024;
const HEADER: [&[u8]; 5] = [
    b"ownerID",
    b"ownerName",
    b"typeID",
    b"gender",
    b"ownerNameID",
];
const TICKER_COLUMNS: &[&str] = &[
    "corporationID", "tickerName", "shape1", "shape2", "shape3", "color1", "color2", "color3",
];
const ALLIANCE_COLUMNS: &[&str] = &["allianceID", "shortName"];

#[derive(Clone, Copy)]
enum LookupKind {
    Owner,
    CorporationTicker,
    AllianceShortName,
}

impl LookupKind {
    fn label_query(self) -> Option<(&'static str, &'static [&'static str])> {
        use crucysian_storage::misc_records::queries;
        match self {
            Self::Owner => None,
            Self::CorporationTicker => Some((queries::CORP_TICKER, TICKER_COLUMNS)),
            Self::AllianceShortName => Some((queries::ALLIANCE_SHORT, ALLIANCE_COLUMNS)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    id: u32,
    name: String,
    type_id: u32,
    gender: Option<u8>,
    name_id: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaticContactOwner {
    Character,
    Corporation,
    Faction,
}
// Target `const.groupCharacter`, `groupCorporation` and `groupFaction`.
const GROUP_CHARACTER: u32 = 1;
const GROUP_CORPORATION: u32 = 2;
const GROUP_FACTION: u32 = 19;
const GROUP_ALLIANCE: u32 = 32;
const TYPE_ALLIANCE: u32 = crucysian_domain::ids::ALLIANCE_TYPE_ID as u32;
pub(crate) struct OwnerLookupRow {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) type_id: u32,
    pub(crate) group_id: u32,
}
pub struct OwnerService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    types: Arc<CharacterTypeCatalog>,
    static_owners: Arc<BTreeMap<u32, Owner>>,
    search_names: Box<[(String, u32)]>,
    limits: Limits,
}
impl OwnerService {
    pub(crate) fn uses_storage(&self, storage: &Storage) -> bool {
        self.storage.same_authority(storage)
    }
    pub(crate) fn search_player_owners(
        &self,
        query: crucysian_domain::name_search::NameSearch,
        limit: usize,
    ) -> Result<Vec<u32>> {
        let public = self.storage.search_public_character_owners(query, limit)?;
        let requested = public.iter().map(|owner| owner.character_id).collect();
        Ok(merge_owners(
            &requested,
            &self.static_owners,
            public,
            self.types.generation(),
            self.types.manifest_sha256(),
            |bloodline| self.types.type_for_bloodline(bloodline),
        )?.into_iter().map(|owner| owner.id).collect())
    }
    /// `lookupSvc` rows: players when asked, then the NPC owners `accepts` admits.
    /// Player corporations and alliances whose names match.
    pub(crate) fn organization_rows(
        &self,
        query: &crucysian_domain::name_search::NameSearch,
        limit: usize,
        scope: OrganizationScope,
    ) -> Result<Vec<OwnerLookupRow>> {
        Ok(self
            .storage
            .search_organizations(query.clone(), limit, scope)?
            .into_iter()
            .map(|(id, name, type_id)| OwnerLookupRow {
                id,
                name,
                type_id,
                group_id: if type_id == TYPE_ALLIANCE { GROUP_ALLIANCE } else { GROUP_CORPORATION },
            })
            .collect())
    }
    pub(crate) fn lookup_owner_rows(
        &self,
        query: &crucysian_domain::name_search::NameSearch,
        players: bool,
        limit: usize,
        organizations: OrganizationScope,
        accepts: impl Fn(StaticContactOwner) -> bool,
    ) -> Result<Vec<OwnerLookupRow>> {
        let mut rows = Vec::new();
        if players && limit > 0 {
            rows.extend(self.organization_rows(query, limit, organizations)?);
        }
        if players {
            let public = self
                .storage
                .search_public_character_owners(query.clone(), limit)?;
            let requested = public.iter().map(|owner| owner.character_id).collect();
            let merged = merge_owners(
                &requested,
                &self.static_owners,
                public,
                self.types.generation(),
                self.types.manifest_sha256(),
                |bloodline| self.types.type_for_bloodline(bloodline),
            )?;
            rows.extend(merged.into_iter().map(|owner| OwnerLookupRow {
                id: owner.id,
                name: owner.name,
                type_id: owner.type_id,
                group_id: GROUP_CHARACTER,
            }));
        }
        if rows.len() < limit {
            for id in self.search_static_owners(query, limit - rows.len(), |_, kind| accepts(kind))? {
                let (Some(owner), Some(kind)) = (
                    self.static_owners.get(&id),
                    self.static_contact_owner(u64::from(id)),
                ) else {
                    continue;
                };
                rows.push(OwnerLookupRow {
                    id,
                    name: owner.name.clone(),
                    type_id: owner.type_id,
                    group_id: match kind {
                        StaticContactOwner::Character => GROUP_CHARACTER,
                        StaticContactOwner::Corporation => GROUP_CORPORATION,
                        StaticContactOwner::Faction => GROUP_FACTION,
                    },
                });
            }
        }
        Ok(rows)
    }
    /// A sorted derived index into this service's sole pinned NPC owner catalog.
    /// Matching work is bounded to the literal-prefix range, off the sim thread.
    pub(crate) fn search_static_owners(
        &self,
        query: &crucysian_domain::name_search::NameSearch,
        limit: usize,
        accepts: impl Fn(u32, StaticContactOwner) -> bool,
    ) -> Result<Vec<u32>> {
        let start = self.search_names.partition_point(|(name, _)| name.as_str() < query.prefix());
        let mut found = Vec::new();
        for (visited, (name, id)) in self.search_names[start..].iter()
            .take_while(|(name, _)| name.starts_with(query.prefix())).enumerate() {
            if visited == crucysian_domain::name_search::MAX_SEARCH_CANDIDATES {
                bail!(crucysian_storage::Error::Conflict("public search work budget exhausted"));
            }
            if query.matches_folded(name)
                && self.static_contact_owner(u64::from(*id)).is_some_and(|kind| accepts(*id, kind)) {
                found.push(*id);
                if found.len() == limit { break; }
            }
        }
        Ok(found)
    }
    /// Classify only identities from the pinned target owner catalog.
    pub(crate) fn static_contact_owner(&self, id: u64) -> Option<StaticContactOwner> {
        let owner = self.static_owners.get(&u32::try_from(id).ok()?)?;
        Some(if owner.gender.is_some() {
            StaticContactOwner::Character
        } else if owner.type_id == 2 {
            StaticContactOwner::Corporation
        } else if owner.type_id == 30 {
            StaticContactOwner::Faction
        } else {
            return None;
        })
    }
    /// mailMgr.PrimeOwners inserts these raw rows directly into cfg.eveowners.
    /// Reuse the same pinned static and dynamic owner authority as config.
    pub(crate) fn prime_mail_owners(&self, requested: Vec<u64>) -> Result<Graph> {
        ensure!(
            requested.len() <= MAX_OWNER_LOOKUP,
            "owner batch exceeds bounds"
        );
        let requested = requested
            .into_iter()
            .map(|id| {
                let id = u32::try_from(id)?;
                ensure!(id > 0 && id <= i32::MAX as u32, "invalid owner ID");
                Ok(id)
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let dynamic = requested
            .iter()
            .filter(|id| !self.static_owners.contains_key(id))
            .map(|id| u64::from(*id))
            .collect();
        let public = self.storage.public_character_owners(dynamic)?;
        let mut owners = merge_owners(
            &requested,
            &self.static_owners,
            public,
            self.types.generation(),
            self.types.manifest_sha256(),
            |bloodline| self.types.type_for_bloodline(bloodline),
        )?;
        add_organizations(&self.storage, &requested, &mut owners)?;
        let mut graph = project(&owners, self.limits)?;
        let Value::Tuple(pair) = &graph.nodes[graph.root] else {
            bail!("invalid owner projection")
        };
        let Value::List(rows) = &graph.nodes[pair[1]] else {
            bail!("invalid owner rows")
        };
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            let Value::List(cells) = &graph.nodes[*row] else {
                bail!("invalid owner row")
            };
            entries.push((cells[0], *row));
        }
        graph.root = push(&mut graph, Value::Dict(entries));
        encode_legacy(&graph, self.limits)?;
        Ok(graph)
    }
    /// Blocking preparation before registration. The shared character type
    /// catalog pins the same verified baseline and its publication lease.
    pub fn prepare(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        baseline: Arc<BulkBaseline>,
        types: Arc<CharacterTypeCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "owner marshal table mismatch"
        );
        ensure!(
            types.matches_baseline(&baseline) && types.matches_storage(&storage)?,
            "owner catalog authority mismatch"
        );
        ensure!(
            limits.container_items >= HEADER.len() && limits.nodes >= 8,
            "owner reply graph limits"
        );
        let static_owners = Arc::new(prepare_static(&baseline, &types)?);
        let mut search_names = static_owners.values()
            .map(|owner| (crucysian_domain::text::name_key(&owner.name), owner.id))
            .collect::<Vec<_>>();
        search_names.sort_unstable();
        Ok(Self {
            storage,
            work,
            strings,
            types,
            static_owners,
            search_names: search_names.into_boxed_slice(),
            limits,
        })
    }
}
impl ServiceHandler for OwnerService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "owner session authority mismatch"
            );
            let (lookup, requested) = lookup_request(request, &self.strings)?;
            let storage = self.storage.clone();
            let types = Arc::clone(&self.types);
            let static_owners = Arc::clone(&self.static_owners);
            let limits = self.limits;
            let graph = self
                .work
                .submit(move || -> Result<Graph> {
                    if let Some((query, columns)) = lookup.label_query() {
                        return project_labels(&storage, &requested, query, columns, limits);
                    }
                    let dynamic = requested
                        .iter()
                        .filter(|id| !static_owners.contains_key(id))
                        .map(|&id| u64::from(id))
                        .collect();
                    let public = storage.public_character_owners(dynamic)?;
                    let mut owners = merge_owners(
                        &requested,
                        &static_owners,
                        public,
                        types.generation(),
                        types.manifest_sha256(),
                        |bloodline| types.type_for_bloodline(bloodline),
                    )?;
                    add_organizations(&storage, &requested, &mut owners)?;
                    project(&owners, limits)
                })?
                .await??;
            Ok(Arc::new(graph))
        })
    }
}

/// Character selection primes public corporation names before a pilot exists
/// in the session. Use one bounded read against the same catalog used in station.
fn project_labels(
    storage: &Storage,
    requested: &BTreeSet<u32>,
    query: &str,
    columns: &[&str],
    limits: Limits,
) -> Result<Graph> {
    let rows = if requested.is_empty() {
        Vec::new()
    } else {
        let arguments = vec!["(?)"; requested.len()].join(",");
        let statement = format!("WITH wanted(id) AS (VALUES {arguments}) {query}");
        let ids = requested
            .iter()
            .map(|&id| rusqlite::types::Value::Integer(i64::from(id)))
            .collect();
        sql_cells(storage.read_rows(statement, ids)?)
    };
    let header = Out::List(columns.iter().map(|name| Out::from(*name)).collect());
    let body = rows
        .into_iter()
        .map(|row| {
            Out::List(row.into_iter().map(|cell| match cell {
                Cell::Null => Out::None,
                Cell::Int(value) => Out::Int(value),
                Cell::Float(value) => Out::Float(value),
                Cell::Text(value) => Out::Text(value),
            }).collect())
        })
        .collect();
    Out::Tuple(vec![header, Out::List(body)]).graph(limits)
}

/// Player corporations and alliances resolve like any other owner.
fn add_organizations(storage: &Storage, requested: &BTreeSet<u32>, owners: &mut Vec<Owner>) -> Result<()> {
    let wanted: Vec<u64> = requested
        .iter()
        .filter(|id| crucysian_domain::ids::is_player_organisation(**id))
        .map(|id| u64::from(*id))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    for (id, name, type_id) in storage.organization_owners(wanted)? {
        owners.push(Owner {
            id,
            name,
            type_id,
            gender: None,
            name_id: None,
        });
    }
    owners.sort_unstable_by_key(|owner| owner.id);
    Ok(())
}
/// An owner ID from a lookup, or None when the value names no owner. The client primes
/// whatever IDs a result holds, including 0 for an unset assignee (contractsearch
/// SearchContracts -> cfg Prime), and such an ID simply has no row.
fn owner_id(value: &Value) -> Result<Option<u32>> {
    // bool is an int in Python, but is not an owner ID request here. IDs the client read
    // from an int64 DBRow cell come back as Python longs.
    let id = match value {
        Value::Int(_) | Value::Long(_) => crate::bulk_service::integer(value)?,
        _ => bail!("owner ID must be an integer"),
    };
    Ok(u32::try_from(id)
        .ok()
        .filter(|id| (1..=i32::MAX as u32).contains(id)))
}
fn lookup_request(
    request: &ServiceRequest,
    strings: &[Vec<u8>],
) -> Result<(LookupKind, BTreeSet<u32>)> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs), Some(Value::Dict(v)) if v.is_empty()),
            "owner methods take no keywords"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        bail!("invalid owner arguments")
    };
    ensure!(args.len() == 1, "owner lookup takes one argument");
    let value = graph.nodes.get(args[0]).context("missing owner argument")?;
    let (lookup, multi) = match method {
        b"GetOwnersEx" => (LookupKind::Owner, false),
        b"GetMultiOwnersEx" => (LookupKind::Owner, true),
        b"GetCorpTickerNamesEx" => (LookupKind::CorporationTicker, false),
        b"GetMultiCorpTickerNamesEx" => (LookupKind::CorporationTicker, true),
        b"GetAllianceShortNamesEx" => (LookupKind::AllianceShortName, false),
        b"GetMultiAllianceShortNamesEx" => (LookupKind::AllianceShortName, true),
        _ => bail!("unsupported owner lookup method"),
    };
    if !multi {
        return Ok((lookup, owner_id(value)?.into_iter().collect()));
    }
    let (Value::List(ids) | Value::Tuple(ids)) = value else {
        bail!("owner batch must be a finite sequence")
    };
    ensure!(ids.len() <= MAX_OWNER_LOOKUP, "owner batch exceeds bounds");
    let mut requested = BTreeSet::new();
    for id in ids {
        if let Some(owner) = owner_id(graph.nodes.get(*id).context("missing owner batch value")?)? {
            requested.insert(owner);
        }
    }
    Ok((lookup, requested))
}

#[cfg(test)]
fn requested_ids(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<BTreeSet<u32>> {
    lookup_request(request, strings).map(|(_, ids)| ids)
}

fn merge_owners(
    requested: &BTreeSet<u32>,
    static_owners: &BTreeMap<u32, Owner>,
    public: Vec<PublicCharacterOwner>,
    generation: u64,
    manifest: &str,
    type_for: impl Fn(u32) -> Result<u32>,
) -> Result<Vec<Owner>> {
    let mut owners = requested
        .iter()
        .filter_map(|id| static_owners.get(id).map(|row| (*id, row.clone())))
        .collect::<BTreeMap<_, _>>();
    for row in public {
        ensure!(
            requested.contains(&row.character_id) && !owners.contains_key(&row.character_id),
            "unrequested or colliding public owner identity"
        );
        ensure!(
            row.catalog_generation == generation
                && sha256_matches_hex(&row.catalog_manifest_sha256, manifest),
            "public owner publication mismatch"
        );
        ensure!(
            !row.name.is_empty()
                && !row.name.contains('\0')
                && row.name.len() <= 1024
                && row.gender_id <= 1,
            "invalid public owner identity"
        );
        let type_id = type_for(row.bloodline_id)?;
        ensure!(
            type_id > 0 && type_id <= i16::MAX as u32,
            "owner character type exceeds I2"
        );
        owners.insert(
            row.character_id,
            Owner {
                id: row.character_id,
                name: row.name,
                type_id,
                gender: Some(row.gender_id),
                name_id: None,
            },
        );
    }
    Ok(owners.into_values().collect())
}

fn prepare_static(
    baseline: &BulkBaseline,
    types: &CharacterTypeCatalog,
) -> Result<BTreeMap<u32, Owner>> {
    let proof = baseline.proof()?;
    let mut owners = BTreeMap::new();
    let mut bytes = 0usize;
    // Target cfg.LoadEveOwners: factions, NPC corporations, NPC characters.
    // The fixed political type IDs are target const.typeFaction/typeCorporation.
    for (source, id_name, name_name, name_id_name, fixed_type) in [
        (
            3_200_015,
            "factionID",
            "factionName",
            "factionNameID",
            Some(30),
        ),
        (
            2_800_006,
            "corporationID",
            "corporationName",
            "corporationNameID",
            Some(2),
        ),
        (
            3_200_016,
            "characterID",
            "characterName",
            "characterNameID",
            None,
        ),
    ] {
        let rows = proof.load_verified_source(source, 64 * 1024 * 1024)?;
        ensure!(
            rows.source().rows > 0 && rows.source().rows <= MAX_STATIC_OWNERS,
            "static owner row budget"
        );
        let column = |name: &str| -> Result<usize> {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, col)| col.name == name)
                .collect::<Vec<_>>();
            ensure!(found.len() == 1, "missing or ambiguous static owner column");
            Ok(found[0].0)
        };
        let (id_index, name_index, name_id_index) =
            (column(id_name)?, column(name_name)?, column(name_id_name)?);
        let character_columns = if fixed_type.is_none() {
            Some((column("bloodlineID")?, column("gender")?))
        } else {
            None
        };
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = positive_cell(row.cells[id_index])?;
            let NormalizedCell::Text(raw_name) = row.cells[name_index] else {
                bail!("invalid static owner name")
            };
            let name = std::str::from_utf8(raw_name)?.to_owned();
            ensure!(
                !name.is_empty() && !name.contains('\0') && name.len() <= 1024,
                "invalid static owner name bounds"
            );
            let name_id = match row.cells[name_id_index] {
                NormalizedCell::Null => None,
                NormalizedCell::Integer(value) => Some(i32::try_from(value)?),
                _ => bail!("invalid static owner localization ID"),
            };
            let (type_id, gender) = match character_columns {
                Some((bloodline, gender)) => {
                    let gender = match row.cells[gender] {
                        NormalizedCell::Integer(gender @ 0..=1) => gender as u8,
                        _ => bail!("invalid static owner gender"),
                    };
                    (
                        types.type_for_bloodline(positive_cell(row.cells[bloodline])?)?,
                        Some(gender),
                    )
                }
                None => (fixed_type.context("static owner type missing")?, None),
            };
            ensure!(
                type_id > 0 && type_id <= i16::MAX as u32,
                "invalid static owner type"
            );
            bytes = bytes
                .checked_add(name.len() + std::mem::size_of::<Owner>() + 64)
                .context("static owner bytes overflow")?;
            ensure!(
                owners.len() < MAX_STATIC_OWNERS && bytes <= MAX_STATIC_BYTES,
                "aggregate static owner budget"
            );
            ensure!(
                owners
                    .insert(
                        id,
                        Owner {
                            id,
                            name,
                            type_id,
                            gender,
                            name_id
                        }
                    )
                    .is_none(),
                "duplicate static owner identity"
            );
        }
    }
    Ok(owners)
}
fn positive_cell(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        bail!("invalid static owner integer")
    };
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&value),
        "static owner integer exceeds positive I4"
    );
    Ok(value as u32)
}
use crucysian_protocol::push;
fn project(owners: &[Owner], limits: Limits) -> Result<Graph> {
    ensure!(
        owners.len() <= MAX_OWNER_LOOKUP && owners.len() <= limits.container_items,
        "owner reply row budget"
    );
    let nodes = owners
        .len()
        .checked_mul(6)
        .and_then(|n| n.checked_add(8))
        .context("owner graph overflow")?;
    ensure!(nodes <= limits.nodes, "owner reply node budget");
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(nodes),
    };
    let columns = HEADER
        .iter()
        .map(|name| push(&mut graph, Value::Bytes(name.to_vec())))
        .collect();
    let header = push(&mut graph, Value::List(columns));
    let mut rows = Vec::with_capacity(owners.len());
    for owner in owners {
        let row = [
            Value::Int(i64::from(owner.id)),
            Value::Unicode(owner.name.clone()),
            Value::Int(i64::from(owner.type_id)),
            owner
                .gender
                .map_or(Value::None, |v| Value::Int(i64::from(v))),
            owner
                .name_id
                .map_or(Value::None, |v| Value::Int(i64::from(v))),
        ]
        .into_iter()
        .map(|v| push(&mut graph, v))
        .collect();
        rows.push(push(&mut graph, Value::List(row)));
    }
    let rows = push(&mut graph, Value::List(rows));
    graph.root = push(&mut graph, Value::Tuple(vec![header, rows]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::{command, fixture};
    use crucysian_protocol::{decode, rpc::build_service_request_payload};

    fn request(
        method: &str,
        values: Vec<Value>,
        batch: Option<u8>,
        keywords: bool,
    ) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(method.as_bytes().to_vec())],
        };
        let values = values
            .into_iter()
            .map(|v| push(&mut graph, v))
            .collect::<Vec<_>>();
        let arguments = if let Some(kind) = batch {
            let value = match kind {
                0 => Value::List(values),
                1 => Value::Tuple(values),
                _ => Value::Dict(vec![]),
            };
            vec![push(&mut graph, value)]
        } else {
            values
        };
        let args = push(&mut graph, Value::Tuple(arguments));
        let kwargs = if keywords {
            let key = push(&mut graph, Value::Bytes(b"unexpected".to_vec()));
            let value = push(&mut graph, Value::Int(1));
            Some(push(&mut graph, Value::Dict(vec![(key, value)])))
        } else {
            None
        };
        let payload =
            build_service_request_payload(&graph, 0, args, kwargs, &[], Limits::default())?;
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
    fn exact_owner_arguments_are_bounded_positive_ids_and_not_truth_values() -> Result<()> {
        assert_eq!(
            requested_ids(
                &request("GetOwnersEx", vec![Value::Int(90_000_000)], None, false)?,
                &[]
            )?,
            BTreeSet::from([90_000_000])
        );
        for batch in [0, 1] {
            assert_eq!(
                requested_ids(
                    &request(
                        "GetMultiOwnersEx",
                        vec![Value::Int(91), Value::Int(90), Value::Int(90)],
                        Some(batch),
                        false
                    )?,
                    &[]
                )?,
                BTreeSet::from([90, 91])
            );
        }
        // An ID that names no owner (0 for an unset assignee, or one past the I4 range) is
        // simply not looked up, as the client primes whatever a result holds.
        for unowned in [0, i64::from(i32::MAX) + 1] {
            assert!(
                requested_ids(&request("GetOwnersEx", vec![Value::Int(unowned)], None, false)?, &[])?
                    .is_empty()
            );
        }
        for query in [
            request("GetOwnersEx", vec![Value::Bool(true)], None, false)?,
            request("GetOwnersEx", vec![], None, false)?,
            request("GetOwnersEx", vec![Value::Int(90)], Some(0), false)?,
            request("GetMultiOwnersEx", vec![Value::Int(90)], None, false)?,
            request("GetMultiOwnersEx", vec![], Some(3), false)?,
            request(
                "GetMultiOwnersEx",
                vec![Value::Int(90); MAX_OWNER_LOOKUP + 1],
                Some(0),
                false,
            )?,
            request("GetOwnersEx", vec![Value::Int(90)], None, true)?,
            request("GetUnknownOwners", vec![Value::Int(90)], None, false)?,
        ] {
            assert!(requested_ids(&query, &[]).is_err());
        }
        assert!(
            requested_ids(&request("GetMultiOwnersEx", vec![], Some(0), false)?, &[])?.is_empty()
        );
        Ok(())
    }
    #[test]
    fn target_recordset_tuple_contains_actual_public_facts_and_preserves_unknowns_and_budgets()
    -> Result<()> {
        let fixture = fixture()?;
        let other = fixture
            .storage
            .lookup_or_create_development_account("second-public-owner".into())?
            .id;
        let mut creation = command(other, "Second Public Pilot", Arc::clone(&fixture.manifest));
        creation.bloodline_id = 2;
        creation.gender_id = 1;
        let other = fixture
            .storage
            .create_character_transaction(creation)?
            .character_id;
        let requested = BTreeSet::from([
            1_000_001,
            fixture.character as u32,
            other as u32,
            97_999_999,
        ]);
        let static_owners = BTreeMap::from([(
            1_000_001,
            Owner {
                id: 1_000_001,
                name: "Synthetic NPC Corporation".into(),
                type_id: 2,
                gender: None,
                name_id: Some(123),
            },
        )]);
        let public =
            fixture
                .storage
                .public_character_owners(vec![fixture.character, other, 97_999_999])?;
        let type_for = |id| match id {
            1 => Ok(1376),
            2 => Ok(1375),
            _ => bail!("unknown bloodline"),
        };
        let owners = merge_owners(
            &requested,
            &static_owners,
            public.clone(),
            1,
            &"ab".repeat(32),
            type_for,
        )?;
        assert_eq!(owners.len(), 3, "only absent IDs are omitted");
        let graph = project(&owners, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(tuple) = &graph.nodes[graph.root] else {
            bail!("owner tuple required")
        };
        let Value::List(header) = &graph.nodes[tuple[0]] else {
            bail!("owner header list required")
        };
        assert_eq!(
            header
                .iter()
                .map(|id| resolve_bytes(&graph, *id, &[]))
                .collect::<crucysian_protocol::Result<Vec<_>>>()?,
            HEADER
        );
        let Value::List(rows) = &graph.nodes[tuple[1]] else {
            bail!("owner rows list required")
        };
        let row_values = rows
            .iter()
            .map(|&id| {
                let Value::List(fields) = &graph.nodes[id] else {
                    panic!("owner row list required")
                };
                fields
                    .iter()
                    .map(|&id| graph.nodes[id].clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            row_values[0],
            vec![
                Value::Int(1_000_001),
                Value::Unicode("Synthetic NPC Corporation".into()),
                Value::Int(2),
                Value::None,
                Value::Int(123)
            ]
        );
        assert_eq!(
            row_values[1],
            vec![
                Value::Int(fixture.character as i64),
                Value::Unicode("Stored Pilot".into()),
                Value::Int(1376),
                Value::Int(0),
                Value::None
            ]
        );
        assert_eq!(
            row_values[2],
            vec![
                Value::Int(other as i64),
                Value::Unicode("Second Public Pilot".into()),
                Value::Int(1375),
                Value::Int(1),
                Value::None
            ]
        );
        assert!(
            merge_owners(
                &requested,
                &static_owners,
                public.clone(),
                2,
                &"ab".repeat(32),
                type_for
            )
            .is_err()
        );
        assert!(
            merge_owners(
                &requested,
                &static_owners,
                public.clone(),
                1,
                &"cd".repeat(32),
                type_for
            )
            .is_err()
        );
        assert!(
            merge_owners(
                &BTreeSet::new(),
                &static_owners,
                public.clone(),
                1,
                &"ab".repeat(32),
                type_for
            )
            .is_err()
        );
        assert!(
            merge_owners(
                &requested,
                &static_owners,
                public,
                1,
                &"ab".repeat(32),
                |_| bail!("missing verified bloodline")
            )
            .is_err()
        );
        assert!(
            project(
                &owners,
                Limits {
                    nodes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            project(
                &owners,
                Limits {
                    bytes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        fixture.storage.shutdown()?;
        Ok(())
    }
}
