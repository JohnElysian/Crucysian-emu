//! Selected-character standings and an explicitly scoped period-observed
//! faction catalog. This is not a captured complete NPC server matrix.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, pack_dbrow_literals, rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    standings::{MAX_PERSONAL_STANDINGS, StandingRequest},
};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs::File, io::Read, path::Path, sync::Arc};

pub const STANDING_METHODS: &[&str] = &["GetNPCNPCStandings", "GetCharStandings"];
pub const PERIOD_ARTIFACT_SHA256: &str =
    "6d8008e5fe872ba6cf87733f098b1d16fef515b50eb627de64b12aab2a5301ff";
const MATRIX_SHA256: &str = "8eb11d7c18502153870abc1b23f1f6e3aa11dd24d636f582d630ef7aa35107e6";
const TARGET_CONSTANTS_SHA256: &str =
    "a917eaf715167586788f6bb3cd0452d0e92055d53cf086f8e702b62aefa05dd1";
const ARCHIVE_URL: &str =
    "https://web.archive.org/web/20111230013924id_/http://eve-wiki.net/index.php?title=Standings";
const MAX_ARTIFACT_BYTES: usize = 64 * 1024;

/// Deliberate composition choice, never inferred from an arbitrary JSON file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodObservedPolicy {
    ReviewedV1,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NpcStanding {
    pub from_id: u32,
    pub to_id: u32,
    pub standing: f64,
}
pub struct NpcDiplomacyReceipt {
    pub policy: PeriodObservedPolicy,
    pub artifact_sha256: &'static str,
    pub matrix_sha256: &'static str,
    pub source_url: &'static str,
    pub wiki_revision: u32,
    pub attribution: &'static str,
    pub license_notice_url: &'static str,
    pub faction_count: usize,
    pub numeric_relations: usize,
    pub unspecified_cells: usize,
    pub includes_corporation_or_agent_relations: bool,
}
pub struct GlobalNpcDiplomacyCatalog {
    entries: Box<[NpcStanding]>,
    receipt: NpcDiplomacyReceipt,
}
impl GlobalNpcDiplomacyCatalog {
    /// Blocking one-time preparation. No HTTP, file reads or JSON parsing occur
    /// in a station RPC. Only the exact reviewed private factual artifact fits.
    pub fn prepare(path: &Path, policy: PeriodObservedPolicy) -> Result<Self> {
        let file = File::open(path).context("open explicit period diplomacy artifact")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_ARTIFACT_BYTES as u64,
            "invalid diplomacy artifact file"
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_ARTIFACT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_ARTIFACT_BYTES,
            "diplomacy artifact exceeds bound"
        );
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        ensure!(
            sha256_matches_hex(&digest, PERIOD_ARTIFACT_SHA256),
            "period diplomacy artifact hash mismatch"
        );
        Self::from_reviewed_bytes(&bytes, policy)
    }
    fn from_reviewed_bytes(bytes: &[u8], policy: PeriodObservedPolicy) -> Result<Self> {
        let value: Json = serde_json::from_slice(bytes)?;
        ensure!(
            value["schema_version"].as_u64() == Some(1)
                && value["source"]["wiki_revision"].as_u64() == Some(45503)
                && value["source"]["pinned_archive_url"].as_str() == Some(ARCHIVE_URL)
                && value["source"]["canonical_names_cells_sha256"].as_str() == Some(MATRIX_SHA256)
                && value["target_constants"]["sha256"].as_str() == Some(TARGET_CONSTANTS_SHA256),
            "unreviewed period diplomacy provenance"
        );
        let factions = value["factions"]
            .as_array()
            .context("missing period factions")?;
        let rows = value["row_column_values"]
            .as_array()
            .context("missing period matrix")?;
        ensure!(
            factions.len() == 20 && rows.len() == 20,
            "invalid period matrix dimensions"
        );
        let mut names = Vec::with_capacity(20);
        let mut ids = Vec::with_capacity(20);
        for faction in factions {
            names.push(
                faction["source_label"]
                    .as_str()
                    .context("missing period faction label")?,
            );
            ids.push(u32::try_from(
                faction["target_faction_id"]
                    .as_u64()
                    .context("missing target faction ID")?,
            )?);
        }
        ensure!(
            ids.iter().copied().collect::<BTreeSet<_>>() == (500001..=500020).collect(),
            "period faction identities differ from reviewed target constants"
        );
        let canonical = format!(
            "{{\"names\":{},\"cells\":{}}}",
            serde_json::to_string(&names)?,
            serde_json::to_string(rows)?
        );
        let digest: [u8; 32] = Sha256::digest(canonical.as_bytes()).into();
        ensure!(
            sha256_matches_hex(&digest, MATRIX_SHA256),
            "period matrix facts changed"
        );
        let mut entries = Vec::with_capacity(312);
        let mut blanks = 0;
        for (from, row) in rows.iter().enumerate() {
            let cells = row.as_array().context("invalid period matrix row")?;
            ensure!(cells.len() == 20, "invalid period matrix row width");
            for (to, cell) in cells.iter().enumerate() {
                if cell.is_null() {
                    blanks += 1;
                    continue;
                }
                let standing = cell
                    .as_str()
                    .context("period standing must retain decimal text")?
                    .parse::<f64>()?;
                ensure!(
                    standing.is_finite() && (-10.0..=10.0).contains(&standing),
                    "invalid period standing"
                );
                ensure!(
                    from != to || standing == 10.0,
                    "period self standing changed"
                );
                entries.push(NpcStanding {
                    from_id: ids[from],
                    to_id: ids[to],
                    standing,
                });
            }
        }
        ensure!(
            entries.len() == 312 && blanks == 88,
            "period matrix completeness changed"
        );
        entries.sort_unstable_by_key(|s| (s.from_id, s.to_id));
        Ok(Self {
            entries: entries.into_boxed_slice(),
            receipt: NpcDiplomacyReceipt {
                policy,
                artifact_sha256: PERIOD_ARTIFACT_SHA256,
                matrix_sha256: MATRIX_SHA256,
                source_url: ARCHIVE_URL,
                wiki_revision: 45503,
                attribution: "EVEWiki contributors, revision 45503; Internet Archive period captures",
                license_notice_url: "https://web.archive.org/web/20111230010643id_/http://eve-wiki.net/index.php?title=EVEWiki:Copyrights",
                faction_count: 20,
                numeric_relations: 312,
                unspecified_cells: 88,
                includes_corporation_or_agent_relations: false,
            },
        })
    }
    pub fn entries(&self) -> &[NpcStanding] {
        &self.entries
    }
    pub fn receipt(&self) -> &NpcDiplomacyReceipt {
        &self.receipt
    }
}

pub struct StandingService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<GlobalNpcDiplomacyCatalog>,
    global_graph: Arc<Graph>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl StandingService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<GlobalNpcDiplomacyCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "standing marshal string table mismatch"
        );
        let graph = rowset(
            catalog
                .entries
                .iter()
                .map(|s| (s.from_id, Some(s.to_id), s.standing)),
            true,
            limits,
        )?;
        Ok(Self {
            storage,
            work,
            catalog,
            global_graph: Arc::new(graph),
            strings,
            limits,
        })
    }
    pub fn diplomacy_receipt(&self) -> &NpcDiplomacyReceipt {
        self.catalog.receipt()
    }
}
impl ServiceHandler for StandingService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("standing reads require selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "standing session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("standings require a selected character")?;
            let graph = request.graph();
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(a)) if a.is_empty()),
                "standing read takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(a)) if a.is_empty()),
                    "standing read takes no keywords"
                );
            }
            let global = match crate::bulk_service::ascii(graph, request.method(), &self.strings)? {
                b"GetNPCNPCStandings" => true,
                b"GetCharStandings" => false,
                _ => bail!("unsupported standing service method"),
            };
            let storage = self.storage.clone();
            let expected = Arc::clone(&selected);
            let prepared = Arc::clone(&self.global_graph);
            let limits = self.limits;
            let (graph, guard) = self
                .work
                .submit(move || -> Result<_> {
                    if global {
                        let (current, guard) = storage.reserve_character_publication(
                            expected.account_id,
                            expected.character_id,
                        )?;
                        ensure!(
                            same_inventory_context(&expected, &current),
                            "standing selected context changed"
                        );
                        return Ok((prepared, guard));
                    }
                    let snapshot = storage.character_standings_snapshot(StandingRequest {
                        account_id: expected.account_id,
                        character_id: expected.character_id,
                        expected_context_revision: expected.context_revision,
                    })?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "personal standing selected context changed"
                    );
                    let graph = rowset(
                        snapshot
                            .entries
                            .iter()
                            .map(|s| (s.from_id, None, s.standing)),
                        false,
                        limits,
                    )?;
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "personal standings changed before publication"
                    );
                    Ok((Arc::new(graph), guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "standing selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}

use crucysian_protocol::push;
/// DBTYPE_I4=3 and the target's DBTYPE_R5=5 (01209.py:43–46).
/// Width-sorted physical bytes put the standing f64 before the integer IDs.
fn rowset(
    rows: impl IntoIterator<Item = (u32, Option<u32>, f64)>,
    global: bool,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let columns = if global {
        vec![
            (b"fromID".as_slice(), 3),
            (b"toID".as_slice(), 3),
            (b"standing".as_slice(), 5),
        ]
    } else {
        vec![(b"fromID".as_slice(), 3), (b"standing".as_slice(), 5)]
    };
    let mut fields = Vec::with_capacity(columns.len());
    for (name, kind) in columns {
        let name = push(&mut g, Value::Bytes(name.to_vec()));
        let kind = push(&mut g, Value::Int(kind));
        fields.push(push(&mut g, Value::Tuple(vec![name, kind])));
    }
    let fields = push(&mut g, Value::Tuple(fields));
    let args = push(&mut g, Value::Tuple(vec![fields]));
    let data = push(&mut g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut g,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut g, Value::Tuple(vec![class]));
    let header = push(&mut g, Value::Bytes(b"header".to_vec()));
    let state = push(&mut g, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut g, Value::Tuple(vec![class, state]));
    let mut list = Vec::new();
    for (from, to, standing) in rows {
        ensure!(
            list.len() < MAX_PERSONAL_STANDINGS
                && from > 0
                && from <= i32::MAX as u32
                && standing.is_finite()
                && to.is_some() == global,
            "invalid standing row"
        );
        let mut raw = [0u8; 17];
        raw[..8].copy_from_slice(&standing.to_le_bytes());
        raw[8..12].copy_from_slice(&from.to_le_bytes());
        let length = if let Some(to) = to {
            ensure!(
                to > 0 && to <= i32::MAX as u32,
                "invalid standing recipient"
            );
            raw[12..16].copy_from_slice(&to.to_le_bytes());
            17
        } else {
            13
        };
        let packed = pack_dbrow_literals(&raw[..length], 64)?;
        list.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![],
            },
        ));
    }
    g.root = push(
        &mut g,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, resolve_bytes};
    #[test]
    fn global_and_personal_rowsets_preserve_filter_index_fields_and_real_values() -> Result<()> {
        let global = rowset(
            [(500003, Some(500001), 5.0), (500001, Some(500003), 7.0)],
            true,
            Limits::default(),
        )?;
        let global = decode(
            &encode_legacy(&global, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, .. } = &global.nodes[global.root] else {
            panic!("CRowset")
        };
        let (cols, cells) = dbrow_cells(&global, list[0])?;
        assert_eq!(
            cols.iter()
                .map(|c| resolve_bytes(&global, c.name, &[]).unwrap())
                .collect::<Vec<_>>(),
            vec![
                b"fromID".as_slice(),
                b"toID".as_slice(),
                b"standing".as_slice()
            ]
        );
        assert_eq!(
            cells,
            vec![
                DbCell::Signed(500003),
                DbCell::Signed(500001),
                DbCell::Float64(5.0)
            ]
        );
        assert_eq!(
            dbrow_cells(&global, list[1])?.1,
            vec![
                DbCell::Signed(500001),
                DbCell::Signed(500003),
                DbCell::Float64(7.0)
            ]
        );
        let personal = rowset([(1_000_125, None, 3.25)], false, Limits::default())?;
        let personal = decode(
            &encode_legacy(&personal, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, .. } = &personal.nodes[personal.root] else {
            panic!("CRowset")
        };
        assert_eq!(
            dbrow_cells(&personal, list[0])?.1,
            vec![DbCell::Signed(1_000_125), DbCell::Float64(3.25)]
        );
        assert!(rowset([(500003, None, f64::NAN)], false, Limits::default()).is_err());
        assert!(rowset([(500003, None, 5.0)], true, Limits::default()).is_err());
        let dir = tempfile::tempdir()?;
        let altered = dir.path().join("wrong.json");
        std::fs::write(&altered, b"{}")?;
        assert!(
            GlobalNpcDiplomacyCatalog::prepare(&altered, PeriodObservedPolicy::ReviewedV1).is_err()
        );
        Ok(())
    }
    #[test]
    #[ignore = "requires exact locally reviewed period factual artifact"]
    fn private_reviewed_period_catalog_preflight() -> Result<()> {
        let path = std::env::var_os("CRUCYSIAN_PERIOD_DIPLOMACY_ARTIFACT")
            .context("explicit private artifact required")?;
        let catalog =
            GlobalNpcDiplomacyCatalog::prepare(Path::new(&path), PeriodObservedPolicy::ReviewedV1)?;
        assert_eq!(catalog.entries.len(), 312);
        assert_eq!(catalog.receipt.unspecified_cells, 88);
        assert_eq!(
            catalog
                .entries
                .iter()
                .find(|e| e.from_id == 500003 && e.to_id == 500001)
                .unwrap()
                .standing,
            5.0
        );
        assert_eq!(
            catalog
                .entries
                .iter()
                .find(|e| e.from_id == 500001 && e.to_id == 500003)
                .unwrap()
                .standing,
            7.0
        );
        assert!(
            !catalog
                .entries
                .iter()
                .any(|e| e.from_id == 500016 && e.to_id == 500003)
        );
        assert!(!catalog.receipt.includes_corporation_or_agent_relations);
        Ok(())
    }
}
