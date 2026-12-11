//! Explicit period profession associations joined to the shared target agent
//! authority. The private factual receipt is pinned; no NPC catalog is embedded.
use crate::{agent_service::AgentCatalog, bulk_service::BulkBaseline};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals};
use crucysian_storage::Storage;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

pub const CAREER_RECEIPT_SHA256: &str =
    "7f6d0228ddf6c4c2b5a7de6db7337494cf1777d0219b45b7cb4be7abcfef4973";
const ASSOCIATIONS_SHA256: &str =
    "fa9b6b1c4a951585f0494812c62fef3b0a74587ad778c84565fe634f98f00622";
const PERIOD_FACTS_SHA256: &str =
    "db6e532d6fc98dec16aadd5f2ae96bf0764e1c7b9f081facea4ab76387278d8f";
const MAX_RECEIPT: usize = 64 * 1024;
const SOURCES: [(u64, &str); 3] = [
    (
        1_400_011,
        "56c5898a06d2371fa7c597ceb8f1eeadb5628bf6a93f2b5a3f93fd9651463dde",
    ),
    (
        2_800_006,
        "ca18ea19e6ed79cadf89b1c02e4a2cec83ff36da263121416500d44af12a5e83",
    ),
    (
        3_200_016,
        "e620c854c4e03b32792a560fa0a8b0e57d3ebfc1782e1ec871efb30c9bf948bf",
    ),
];
const CAPTURES: [(&str, &str); 3] = [
    (
        "https://web.archive.org/web/20111111043534id_/http://wiki.eveonline.com:80/en/wiki/Career_Agents",
        "9c52d53c393f653d8b4c2b3d7e42a703f0cc9d0b78f1d3f7545a3c3c6c55d39c",
    ),
    (
        "https://web.archive.org/web/20111211233248id_/http://wiki.eveonline.com/en/wiki/Career_Agents",
        "8d3ae4f0bc3ea2a2d007427e224bf7feb3e852f9f4208230865d9a7fe55fe968",
    ),
    (
        "https://web.archive.org/web/20120611142615id_/http://wiki.eveonline.com/en/wiki/Career_Agents",
        "b9151a699c83040fe62edfd2720f4ef639830aa54d71ed186f5d2cf442e7f2bb",
    ),
];

/// The period facts and the single identity spelling resolution are deliberate
/// composition policy, never inferred from an arbitrary JSON file or filename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodCareerPolicy {
    ReviewedConobanZhesarTypoV1,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum CareerProfession {
    Industry = 1,
    Business = 2,
    Military = 3,
    Exploration = 4,
    AdvancedMilitary = 5,
}
impl CareerProfession {
    pub fn id(self) -> u8 {
        self as u8
    }
    pub fn directory_key(self) -> &'static [u8] {
        match self {
            Self::Industry => b"industry",
            Self::Business => b"business",
            Self::Military => b"military",
            Self::Exploration => b"exploration",
            Self::AdvancedMilitary => b"advMilitary",
        }
    }
    fn parse(value: u32) -> Result<Self> {
        Ok(match value {
            1 => Self::Industry,
            2 => Self::Business,
            3 => Self::Military,
            4 => Self::Exploration,
            5 => Self::AdvancedMilitary,
            _ => bail!("unknown target career profession"),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CareerAssociation {
    pub agent_id: u32,
    pub profession: CareerProfession,
}
struct Record {
    association: CareerAssociation,
    station: u32,
    system: u32,
    corporation: u32,
    target_name: String,
    name_message: u32,
}
struct Receipt {
    records: Vec<Record>,
}
pub struct CareerAgentCatalog {
    agents: Arc<AgentCatalog>,
    associations: Box<[CareerAssociation]>,
    directory: Arc<Graph>,
    holoscreen: Arc<Graph>,
}
impl CareerAgentCatalog {
    /// Blocking one-time receipt/source verification and graph preparation.
    /// No file, HTTP, source decoding or SQL is performed by directory RPCs.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        agents: Arc<AgentCatalog>,
        path: &Path,
        _: PeriodCareerPolicy,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            agents.matches_baseline(&baseline),
            "career agent baseline mismatch"
        );
        let receipt = read_receipt(path)?;
        // Bound to its reviewed client sources (below), not to the publication
        // record of the universe it was reviewed in.
        let proof = baseline.proof()?;
        for (id, hash) in SOURCES {
            ensure!(
                proof
                    .source_receipts()
                    .any(|source| source.id == id && source.sha256 == hash),
                "career source differs from reviewed target"
            );
        }
        verify_identities(&baseline, &receipt.records)?;
        for record in &receipt.records {
            let actual = agents
                .assignment(record.association.agent_id)
                .context("reviewed career agent is not active")?;
            ensure!(
                actual.station_id == Some(record.station)
                    && actual.corporation_id == record.corporation
                    && actual.agent_type_id == 8
                    && actual.level == 1
                    && agents.solar_system_of(actual.agent_id) == Some(record.system),
                "career assignment differs from retained target"
            );
        }
        let associations = receipt
            .records
            .iter()
            .map(|record| record.association)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let directory = Arc::new(directory_graph(&associations, limits)?);
        let holoscreen = Arc::new(holoscreen_graph(
            &associations,
            |id| {
                let agent = agents
                    .assignment(id)
                    .context("holoscreen career agent missing")?;
                Ok((
                    agent
                        .station_id
                        .context("holoscreen career station missing")?,
                    agents
                        .solar_system_of(id)
                        .context("holoscreen career system missing")?,
                ))
            },
            limits,
        )?);
        Ok(Self {
            agents,
            associations,
            directory,
            holoscreen,
        })
    }
    pub fn associations(&self) -> &[CareerAssociation] {
        &self.associations
    }
    pub fn matches_storage(&self, storage: &Storage) -> Result<bool> {
        self.agents.matches_storage(storage)
    }
    pub fn directory_graph(&self) -> Arc<Graph> {
        Arc::clone(&self.directory)
    }
    /// Root may insert this real integer-keyed profession dictionary into a
    /// complete holoscreen runtime cache. It does not invent epic-arc fields.
    pub fn holoscreen_groups(&self) -> Arc<Graph> {
        Arc::clone(&self.holoscreen)
    }
    pub fn contains(&self, id: u32) -> bool {
        self.associations
            .binary_search_by_key(&id, |row| row.agent_id)
            .is_ok()
    }
    pub(crate) fn tutorial_rows(&self, requested: &[u32], limits: Limits) -> Result<Graph> {
        ensure!(requested.len() <= 4096, "career request exceeds bounds");
        let mut rows = Vec::with_capacity(requested.len().min(60));
        let mut seen = BTreeSet::new();
        for &id in requested {
            ensure!(self.contains(id), "requested career agent is unknown");
            if !seen.insert(id) {
                continue;
            }
            let actual = self
                .agents
                .assignment(id)
                .context("career agent assignment missing")?;
            rows.push(vec![
                i32::try_from(id)?,
                i32::try_from(actual.station_id.context("career station missing")?)?,
            ]);
        }
        rows.sort_unstable_by_key(|row| row[0]);
        let mut graph = Graph {
            root: 0,
            nodes: vec![],
        };
        graph.root = i4_rows(&mut graph, &[b"agentID", b"stationID"], &rows, limits)?;
        encode_legacy(&graph, limits)?;
        Ok(graph)
    }
}
fn read_receipt(path: &Path) -> Result<Receipt> {
    let file = File::open(path).context("open explicit reviewed career receipt")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_RECEIPT as u64,
        "career receipt file bounds"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_RECEIPT + 1) as u64)
        .read_to_end(&mut bytes)?;
    parse_receipt(&bytes)
}
fn parse_receipt(bytes: &[u8]) -> Result<Receipt> {
    ensure!(
        bytes.len() <= MAX_RECEIPT
            && sha256_matches_hex(&Sha256::digest(bytes).into(), CAREER_RECEIPT_SHA256),
        "unreviewed career receipt"
    );
    let value: Json = serde_json::from_slice(bytes)?;
    ensure!(
        value["schema_version"] == 1
            && value["policy"] == "ReviewedPeriodCareerAssociationsV1"
            && value["typo_policy"] == "ReviewedConobanZhesarTypoV1"
            && value["target"]["build"] == 360229
            && value["source"]["wiki_revision"] == 132189
            && value["source"]["canonical_period_facts_sha256"] == PERIOD_FACTS_SHA256
            && value["association_sha256"] == ASSOCIATIONS_SHA256
            && value["source"]["ccp_exact_pairs"] == 23,
        "career provenance differs from reviewed policy"
    );
    let captures = value["source"]["captures"]
        .as_array()
        .context("career capture provenance missing")?;
    ensure!(
        captures.len() == CAPTURES.len()
            && captures
                .iter()
                .zip(CAPTURES)
                .all(|(capture, (url, sha))| capture["url"] == url && capture["sha256"] == sha),
        "career capture provenance changed"
    );
    let sources = value["target"]["sources"]
        .as_array()
        .context("career target source provenance missing")?;
    ensure!(
        sources.len() == SOURCES.len()
            && sources
                .iter()
                .zip(SOURCES)
                .all(|(source, (id, sha))| source["id"] == id && source["sha256"] == sha),
        "career target provenance changed"
    );
    let records = parse_records(
        value["associations"]
            .as_array()
            .context("career associations missing")?,
    )?;
    let canonical = records
        .iter()
        .map(|row| {
            [
                row.association.agent_id,
                u32::from(row.association.profession.id()),
            ]
        })
        .collect::<Vec<_>>();
    ensure!(
        sha256_matches_hex(
            &Sha256::digest(serde_json::to_vec(&canonical)?).into(),
            ASSOCIATIONS_SHA256
        ),
        "career associations changed"
    );
    Ok(Receipt { records })
}
fn positive(value: &Json) -> Result<u32> {
    let id = value.as_u64().context("career ID missing or invalid")?;
    ensure!(
        (1..=i32::MAX as u64).contains(&id),
        "career ID exceeds positive I4"
    );
    Ok(id as u32)
}
fn text(value: &Json) -> Result<&str> {
    let text = value.as_str().context("career identity text missing")?;
    ensure!(
        !text.is_empty() && text.len() <= 256 && !text.contains('\0'),
        "career identity text bounds"
    );
    Ok(text)
}
fn parse_records(rows: &[Json]) -> Result<Vec<Record>> {
    ensure!(
        rows.len() == 60,
        "career catalog must contain reviewed sixty associations"
    );
    let mut records = Vec::with_capacity(60);
    let mut previous = 0;
    let mut counts = [0_u8; 5];
    let mut hubs: BTreeMap<u32, BTreeSet<u8>> = BTreeMap::new();
    let mut alias = 0;
    for row in rows {
        let id = positive(&row["agent_id"])?;
        ensure!(
            id > previous,
            "career agent identities are not unique and ordered"
        );
        previous = id;
        let profession = CareerProfession::parse(positive(&row["profession_id"])?)?;
        let station = positive(&row["station_id"])?;
        let system = positive(&row["solar_system_id"])?;
        let corporation = positive(&row["corporation_id"])?;
        let period_name = text(&row["period_name"])?;
        let target_name = text(&row["target_name"])?;
        let name_message = positive(&row["name_message_id"])?;
        match row["identity_resolution"].as_str() {
            Some("ExactTargetName") => ensure!(
                period_name == target_name,
                "unreviewed career name normalization"
            ),
            Some("ReviewedConobanZhesarTypoV1") => {
                ensure!(
                    id == 3_019_348
                        && profession == CareerProfession::Industry
                        && station == 60_015_020
                        && name_message == 231_894
                        && period_name == "Zhesar Sungeshtot"
                        && target_name == "Zhesar Sungestot"
                        && row["system_name"] == "Conoban"
                        && row["school_name"] == "Hedion University",
                    "reviewed career spelling exception changed"
                );
                alias += 1;
            }
            _ => bail!("unknown career identity resolution"),
        }
        counts[profession.id() as usize - 1] += 1;
        ensure!(
            hubs.entry(station).or_default().insert(profession.id()),
            "duplicate career profession at hub"
        );
        records.push(Record {
            association: CareerAssociation {
                agent_id: id,
                profession,
            },
            station,
            system,
            corporation,
            target_name: target_name.to_owned(),
            name_message,
        });
    }
    ensure!(
        counts == [12; 5]
            && hubs.len() == 12
            && hubs.values().all(|roles| roles.len() == 5)
            && alias == 1,
        "career group/hub scope changed"
    );
    Ok(records)
}
fn verify_identities(baseline: &BulkBaseline, records: &[Record]) -> Result<()> {
    let wanted = records
        .iter()
        .map(|row| (row.association.agent_id, row))
        .collect::<BTreeMap<_, _>>();
    let proof = baseline.proof()?;
    let rows = proof.load_verified_source(3_200_016, 64 * 1024 * 1024)?;
    let mut columns = Vec::new();
    for name in ["characterID", "characterName", "characterNameID"] {
        let found = rows
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, column)| column.name == name)
            .collect::<Vec<_>>();
        ensure!(found.len() == 1, "career identity source descriptor");
        columns.push(found[0].0);
    }
    let mut seen = BTreeSet::new();
    let mut zhesar = 0;
    for row in rows.normalized_rows()? {
        let row = row?;
        let NormalizedCell::Text(name) = row.cells[columns[1]] else {
            bail!("invalid career NPC name source")
        };
        if name.starts_with(b"Zhesar ") {
            zhesar += 1;
        }
        let NormalizedCell::Integer(id) = row.cells[columns[0]] else {
            bail!("invalid career NPC identity source")
        };
        let Some(record) = u32::try_from(id).ok().and_then(|id| wanted.get(&id)) else {
            continue;
        };
        ensure!(
            name == record.target_name.as_bytes()
                && matches!(row.cells[columns[2]], NormalizedCell::Integer(id) if id == i64::from(record.name_message))
                && seen.insert(record.association.agent_id),
            "career NPC identity differs from reviewed target"
        );
    }
    ensure!(
        seen.len() == 60 && zhesar == 1,
        "career identity set differs from reviewed proof"
    );
    Ok(())
}
use crucysian_protocol::push;
fn groups(associations: &[CareerAssociation]) -> BTreeMap<CareerProfession, Vec<u32>> {
    let mut groups = BTreeMap::new();
    for row in associations {
        groups
            .entry(row.profession)
            .or_insert_with(Vec::new)
            .push(row.agent_id);
    }
    groups
}
fn directory_graph(associations: &[CareerAssociation], limits: Limits) -> Result<Graph> {
    let groups = groups(associations);
    ensure!(
        groups.len() == 5 && groups.values().all(|rows| rows.len() == 12),
        "career directory scope incomplete"
    );
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut fields = Vec::new();
    for (profession, agents) in groups {
        let key = push(
            &mut graph,
            Value::Bytes(profession.directory_key().to_vec()),
        );
        let agents = agents
            .into_iter()
            .map(|id| push(&mut graph, Value::Int(i64::from(id))))
            .collect();
        let agents = push(&mut graph, Value::List(agents));
        fields.push((key, agents));
    }
    graph.root = push(&mut graph, Value::Dict(fields));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn holoscreen_graph(
    associations: &[CareerAssociation],
    location: impl Fn(u32) -> Result<(u32, u32)>,
    limits: Limits,
) -> Result<Graph> {
    let groups = groups(associations);
    ensure!(
        groups.len() == 5 && groups.values().all(|rows| rows.len() == 12),
        "career holoscreen scope incomplete"
    );
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut fields = Vec::new();
    for (profession, ids) in groups {
        let key = push(&mut graph, Value::Int(i64::from(profession.id())));
        let mut rows = Vec::new();
        for id in ids {
            let (station, system) = location(id)?;
            rows.push(vec![
                i32::try_from(id)?,
                i32::try_from(station)?,
                i32::try_from(system)?,
            ]);
        }
        let rows = i4_rows(
            &mut graph,
            &[b"agentID", b"stationID", b"solarSystemID"],
            &rows,
            limits,
        )?;
        fields.push((key, rows));
    }
    graph.root = push(&mut graph, Value::Dict(fields));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
pub(crate) fn i4_rows(
    graph: &mut Graph,
    columns: &[&[u8]],
    rows: &[Vec<i32>],
    limits: Limits,
) -> Result<NodeId> {
    ensure!(
        (1..=3).contains(&columns.len())
            && rows.len() <= 60
            && rows.len() <= limits.container_items
            && columns.len() <= limits.container_items
            && graph
                .nodes
                .len()
                .checked_add(rows.len() + 3 * columns.len() + 12)
                .is_some_and(|count| count <= limits.nodes),
        "career rowset graph budget"
    );
    let class = push(graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut fields = Vec::new();
    for name in columns {
        let name = push(graph, Value::Bytes(name.to_vec()));
        let kind = push(graph, Value::Int(3));
        fields.push(push(graph, Value::Tuple(vec![name, kind])));
    }
    let fields = push(graph, Value::Tuple(fields));
    let args = push(graph, Value::Tuple(vec![fields]));
    let ctor = push(graph, Value::Tuple(vec![class, args]));
    let descriptor = push(
        graph,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(graph, Value::Tuple(vec![class]));
    let header = push(graph, Value::Bytes(b"header".to_vec()));
    let header = push(graph, Value::Dict(vec![(header, descriptor)]));
    let data = push(graph, Value::Tuple(vec![class, header]));
    let mut list = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(
            row.len() == columns.len() && row.iter().all(|id| *id > 0),
            "career row values invalid"
        );
        let mut raw = vec![0_u8; 4 * row.len() + 1];
        for (index, value) in row.iter().enumerate() {
            raw[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        list.push(push(
            graph,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects: vec![],
            },
        ));
    }
    Ok(push(
        graph,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, resolve_bytes};
    use serde_json::json;

    fn synthetic_records() -> Vec<Json> {
        let mut rows = Vec::new();
        let mut id = 1;
        for hub in 0..12 {
            for profession in 1..=5 {
                let special = hub == 0 && profession == 1;
                let agent = if special {
                    3_019_348
                } else {
                    let next = id;
                    id += 1;
                    next
                };
                let target = if special {
                    "Zhesar Sungestot".to_owned()
                } else {
                    format!("Synthetic {hub}/{profession}")
                };
                rows.push(json!({"agent_id":agent,"profession_id":profession,
                    "station_id":if special || hub==0 {60_015_020} else {60_000_000+hub},
                    "solar_system_id":30_000_000+hub,"corporation_id":1_000_000+hub,
                    "period_name":if special {"Zhesar Sungeshtot"} else {&target},"target_name":target,
                    "name_message_id":if special {231_894} else {123},
                    "system_name":if special {"Conoban"} else {"Synthetic System"},
                    "school_name":if special {"Hedion University"} else {"Synthetic School"},
                    "identity_resolution":if special {"ReviewedConobanZhesarTypoV1"} else {"ExactTargetName"}}));
            }
        }
        rows.sort_unstable_by_key(|row| row["agent_id"].as_u64());
        rows
    }
    #[test]
    fn reviewed_scope_rejects_partial_groups_ambiguous_names_and_changed_aliases() -> Result<()> {
        let rows = synthetic_records();
        assert_eq!(parse_records(&rows)?.len(), 60);
        for (index, key, value) in [
            (0, "profession_id", json!(6)),
            (0, "agent_id", json!(0)),
            (0, "target_name", json!("Another identity")),
            (59, "name_message_id", json!(123)),
            (59, "station_id", json!(60_000_000)),
            (59, "identity_resolution", json!("ExactTargetName")),
        ] {
            let mut changed = rows.clone();
            changed[index][key] = value;
            assert!(parse_records(&changed).is_err(), "changed {key}");
        }
        assert!(parse_records(&rows[..59]).is_err());
        let mut duplicate = rows.clone();
        duplicate[1] = duplicate[0].clone();
        assert!(parse_records(&duplicate).is_err());
        assert!(parse_receipt(b"{}").is_err());
        assert!(parse_receipt(&vec![0; MAX_RECEIPT + 1]).is_err());
        Ok(())
    }
    #[test]
    fn string_directory_and_numeric_holoscreen_groups_roundtrip_the_same_real_references()
    -> Result<()> {
        let records = parse_records(&synthetic_records())?;
        let associations = records
            .iter()
            .map(|record| record.association)
            .collect::<Vec<_>>();
        let lookup = records
            .iter()
            .map(|record| (record.association.agent_id, (record.station, record.system)))
            .collect::<BTreeMap<_, _>>();
        let directory = directory_graph(&associations, Limits::default())?;
        let directory = decode(
            &encode_legacy(&directory, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(groups) = &directory.nodes[directory.root] else {
            bail!("career dictionary required")
        };
        assert_eq!(groups.len(), 5);
        let mut indexed = BTreeMap::new();
        for &(key, value) in groups {
            let key = resolve_bytes(&directory, key, &[])?.to_vec();
            let Value::List(ids) = &directory.nodes[value] else {
                bail!("career ID list required")
            };
            assert_eq!(ids.len(), 12);
            let ids = ids
                .iter()
                .map(|&id| match directory.nodes[id] {
                    Value::Int(id) => Ok(id),
                    _ => bail!("career ID must be integer"),
                })
                .collect::<Result<Vec<_>>>()?;
            indexed.insert(key, ids);
        }
        let holograph = holoscreen_graph(
            &associations,
            |id| {
                lookup
                    .get(&id)
                    .copied()
                    .context("missing synthetic station")
            },
            Limits::default(),
        )?;
        let holo = decode(
            &encode_legacy(&holograph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(groups) = &holo.nodes[holo.root] else {
            bail!("numeric career dictionary required")
        };
        assert_eq!(groups.len(), 5);
        for &(key, value) in groups {
            let Value::Int(profession) = holo.nodes[key] else {
                bail!("numeric career key required")
            };
            let profession = CareerProfession::parse(u32::try_from(profession)?)?;
            let Value::NewObj { list, .. } = &holo.nodes[value] else {
                bail!("CRowset career group required")
            };
            assert_eq!(list.len(), 12);
            let mut ids = Vec::new();
            for &row in list {
                let (columns, cells) = dbrow_cells(&holo, row)?;
                assert_eq!(
                    columns
                        .iter()
                        .map(|column| resolve_bytes(&holo, column.name, &[]))
                        .collect::<crucysian_protocol::Result<Vec<_>>>()?,
                    [b"agentID".as_slice(), b"stationID", b"solarSystemID"]
                );
                let [
                    DbCell::Signed(id),
                    DbCell::Signed(station),
                    DbCell::Signed(system),
                ] = cells.as_slice()
                else {
                    bail!("typed real career locations required")
                };
                assert_eq!(
                    lookup.get(&u32::try_from(*id)?),
                    Some(&(u32::try_from(*station)?, u32::try_from(*system)?))
                );
                ids.push(*id);
            }
            assert_eq!(
                &ids,
                indexed
                    .get(profession.directory_key())
                    .context("profession key mismatch")?
            );
        }
        assert!(
            holoscreen_graph(
                &associations,
                |_| bail!("actual station missing"),
                Limits::default()
            )
            .is_err()
        );
        assert!(
            directory_graph(
                &associations,
                Limits {
                    bytes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            holoscreen_graph(
                &associations,
                |id| Ok(lookup[&id]),
                Limits {
                    nodes: 10,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    #[ignore = "requires the explicit pinned private period-career factual receipt"]
    fn private_reviewed_career_artifact_parser_and_wire_preflight() -> Result<()> {
        let path = std::env::var_os("CRUCYSIAN_CAREER_AGENT_RECEIPT")
            .context("explicit private career receipt required")?;
        let receipt = read_receipt(Path::new(&path))?;
        let associations = receipt
            .records
            .iter()
            .map(|record| record.association)
            .collect::<Vec<_>>();
        let lookup = receipt
            .records
            .iter()
            .map(|record| (record.association.agent_id, (record.station, record.system)))
            .collect::<BTreeMap<_, _>>();
        let directory = directory_graph(&associations, Limits::default())?;
        let holo = holoscreen_graph(
            &associations,
            |id| lookup.get(&id).copied().context("career station missing"),
            Limits::default(),
        )?;
        let directory_bytes = encode_legacy(&directory, Limits::default())?;
        let holo_bytes = encode_legacy(&holo, Limits::default())?;
        decode(&directory_bytes, Limits::default())?;
        decode(&holo_bytes, Limits::default())?;
        println!(
            "career_associations={} professions=5 hubs=12 reviewed_aliases=1 directory_bytes={} holoscreen_bytes={} receipt_sha256={CAREER_RECEIPT_SHA256}",
            associations.len(),
            directory_bytes.len(),
            holo_bytes.len()
        );
        Ok(())
    }
}
