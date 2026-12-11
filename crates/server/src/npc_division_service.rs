//! Explicitly reviewed four-division bridge. The target localization
//! is authoritative for presentation; the missing period division table is not
//! represented as recovered historical data.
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
use crucysian_storage::Storage;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path, sync::Arc};

pub const NPC_DIVISION_METHODS: &[&str] = &["GetNPCDivisions"];
pub const DIVISION_ARTIFACT_SHA256: &str =
    "c37d6326f56d5705ceec122e1c224d194a35375d61e464964a5ba140378c3a0d";
const MODERN_ARCHIVE_SHA256: &str =
    "f7ff70c52ee98b81d9934e2eb13956f9fdfdae77590b4dc2fc4f19fddd8357cd";
const MODERN_MEMBER_SHA256: &str =
    "2392456015abb1853fbf2812aa3c1c6078a400e72a8cb133a420165efb3c8b9f";
const TARGET_CONSTANTS_SHA256: &str =
    "a917eaf715167586788f6bb3cd0452d0e92055d53cf086f8e702b62aefa05dd1";
const TARGET_LOCALIZATION_SHA256: &str =
    "3a9bbaaf71288516d4de761d3a9810022b6d061ec9320e84df92fe67e373ef8e";
const OFFICIAL_URL: &str = "https://developers.eveonline.com/static-data/tranquility/eve-online-static-data-3487903-jsonl.zip";
const MAX_ARTIFACT_BYTES: usize = 32 * 1024;
const REVIEWED_ROWS: [NpcDivision; 4] = [
    NpcDivision {
        division_id: 18,
        division_name_id: 60109,
        leader_type_id: 60085,
    },
    NpcDivision {
        division_id: 22,
        division_name_id: 60113,
        leader_type_id: 60089,
    },
    NpcDivision {
        division_id: 23,
        division_name_id: 60114,
        leader_type_id: 60090,
    },
    NpcDivision {
        division_id: 24,
        division_name_id: 60115,
        leader_type_id: 60091,
    },
];

/// A deliberate composition choice, never inferred from the artifact's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewedDivisionBridge {
    ReviewedV1,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NpcDivision {
    pub division_id: u32,
    pub division_name_id: u32,
    pub leader_type_id: u32,
}
pub struct NpcDivisionReceipt {
    pub policy: ReviewedDivisionBridge,
    pub artifact_sha256: &'static str,
    pub official_source_url: &'static str,
    pub official_source_build: u32,
    pub official_member_sha256: &'static str,
    pub target_constants_sha256: &'static str,
    pub target_localization_sha256: &'static str,
    pub division_count: usize,
    pub claims_captured_period_table: bool,
}
pub struct NpcDivisionCatalog {
    entries: [NpcDivision; 4],
    receipt: NpcDivisionReceipt,
}
impl NpcDivisionCatalog {
    /// Blocking preparation of the exact reviewed private factual artifact.
    /// No resource, file or network access is performed by the station RPC.
    pub fn prepare(path: &Path, policy: ReviewedDivisionBridge) -> Result<Self> {
        let file = File::open(path).context("open explicit NPC division artifact")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_ARTIFACT_BYTES as u64,
            "invalid NPC division artifact file"
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_ARTIFACT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_ARTIFACT_BYTES,
            "NPC division artifact exceeds bound"
        );
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        ensure!(
            sha256_matches_hex(&digest, DIVISION_ARTIFACT_SHA256),
            "NPC division artifact hash mismatch"
        );
        Self::from_reviewed_bytes(&bytes, policy)
    }
    fn from_reviewed_bytes(bytes: &[u8], policy: ReviewedDivisionBridge) -> Result<Self> {
        let value: Json = serde_json::from_slice(bytes)?;
        ensure!(
            value["schema_version"].as_u64() == Some(1)
                && value["policy"].as_str()
                    == Some("reviewed_cross_version_npc_divisions_bridge_v1")
                && value["target_build"].as_u64() == Some(360229)
                && value["scope"]["includes_other_divisions"].as_bool() == Some(false)
                && value["scope"]["claims_captured_period_table"].as_bool() == Some(false)
                && value["modern_source"]["build"].as_u64() == Some(3487903)
                && value["modern_source"]["official_url"].as_str() == Some(OFFICIAL_URL)
                && value["modern_source"]["archive_sha256"].as_str() == Some(MODERN_ARCHIVE_SHA256)
                && value["modern_source"]["member"].as_str()
                    == Some("npcCorporationDivisions.jsonl")
                && value["modern_source"]["member_sha256"].as_str() == Some(MODERN_MEMBER_SHA256)
                && value["target_constants"]["sha256"].as_str() == Some(TARGET_CONSTANTS_SHA256)
                && value["target_constants"]["absent_table_cache_id"].as_u64() == Some(2809997)
                && value["target_localization"]["archive_sha256"].as_str()
                    == Some(TARGET_LOCALIZATION_SHA256),
            "unreviewed NPC division bridge provenance"
        );
        let rows = value["rows"]
            .as_array()
            .context("missing NPC division rows")?;
        ensure!(
            rows.len() == REVIEWED_ROWS.len(),
            "NPC division bridge scope changed"
        );
        for (row, expected) in rows.iter().zip(REVIEWED_ROWS) {
            ensure!(
                row["division_id"].as_u64() == Some(u64::from(expected.division_id))
                    && row["division_name_id"].as_u64()
                        == Some(u64::from(expected.division_name_id))
                    && row["leader_type_id"].as_u64() == Some(u64::from(expected.leader_type_id))
                    && row["modern_factual_row"]["_key"].as_u64()
                        == Some(u64::from(expected.division_id)),
                "NPC division bridge association changed"
            );
            for language in ["en-us", "de", "ja", "ru"] {
                for field in ["division", "leader"] {
                    ensure!(
                        row["target_text_by_language"][language][field]
                            .as_str()
                            .is_some_and(|s| !s.is_empty()),
                        "missing target NPC division localization evidence"
                    );
                }
            }
            ensure!(
                row["target_text_by_language"]["en-us"]["division"]
                    == row["modern_factual_row"]["name"]["en"]
                    && row["target_text_by_language"]["en-us"]["leader"]
                        == row["modern_factual_row"]["leaderTypeName"]["en"],
                "NPC division wording does not match the reviewed bridge"
            );
        }
        Ok(Self {
            entries: REVIEWED_ROWS,
            receipt: NpcDivisionReceipt {
                policy,
                artifact_sha256: DIVISION_ARTIFACT_SHA256,
                official_source_url: OFFICIAL_URL,
                official_source_build: 3487903,
                official_member_sha256: MODERN_MEMBER_SHA256,
                target_constants_sha256: TARGET_CONSTANTS_SHA256,
                target_localization_sha256: TARGET_LOCALIZATION_SHA256,
                division_count: REVIEWED_ROWS.len(),
                claims_captured_period_table: false,
            },
        })
    }
    pub fn entries(&self) -> &[NpcDivision] {
        &self.entries
    }
    pub fn receipt(&self) -> &NpcDivisionReceipt {
        &self.receipt
    }
}

pub struct NpcDivisionService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<NpcDivisionCatalog>,
    reply: Arc<Graph>,
    strings: Arc<[Vec<u8>]>,
}
impl NpcDivisionService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<NpcDivisionCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "NPC division marshal string table mismatch"
        );
        let reply = Arc::new(rowset(catalog.entries(), limits)?);
        Ok(Self {
            storage,
            work,
            catalog,
            reply,
            strings,
        })
    }
    pub fn division_receipt(&self) -> &NpcDivisionReceipt {
        self.catalog.receipt()
    }
}
impl ServiceHandler for NpcDivisionService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("NPC division reads require selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "NPC division session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("NPC divisions require a selected character")?;
            let graph = request.graph();
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                    == b"GetNPCDivisions"
                    && matches!(graph.nodes.get(request.args()), Some(Value::Tuple(a)) if a.is_empty()),
                "invalid NPC division request"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs), Some(Value::Dict(a)) if a.is_empty()),
                    "NPC division read takes no keywords"
                );
            }
            let storage = self.storage.clone();
            let expected = Arc::clone(&selected);
            let guard = self
                .work
                .submit(move || -> Result<_> {
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current),
                        "NPC division selected context changed"
                    );
                    Ok(guard)
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "NPC division selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(Arc::clone(&self.reply), guard))
        })
    }
}

use crucysian_protocol::push;
fn rowset(rows: &[NpcDivision], limits: Limits) -> Result<Graph> {
    ensure!(rows == REVIEWED_ROWS, "NPC division response scope changed");
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut fields = Vec::with_capacity(5);
    // The final two WSTR columns must exist: 00310.py:94-96 assigns both after
    // localization. Neither localized English nor a readonly sys.Row is sent.
    for (name, kind) in [
        (b"divisionID".as_slice(), 3),
        (b"divisionNameID".as_slice(), 3),
        (b"leaderTypeID".as_slice(), 3),
        (b"divisionName".as_slice(), 130),
        (b"leaderType".as_slice(), 130),
    ] {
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
    let none = push(&mut g, Value::None);
    let mut list = Vec::with_capacity(rows.len());
    for row in rows {
        let mut raw = [0u8; 13];
        raw[..4].copy_from_slice(&row.division_id.to_le_bytes());
        raw[4..8].copy_from_slice(&row.division_name_id.to_le_bytes());
        raw[8..12].copy_from_slice(&row.leader_type_id.to_le_bytes());
        raw[12] = (1 << 3) | (1 << 4);
        let packed = pack_dbrow_literals(&raw, 64)?;
        list.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![none, none],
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
    fn localized_mutable_columns_and_exact_four_divisions_survive_wire() -> Result<()> {
        let graph = rowset(&REVIEWED_ROWS, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            panic!("CRowset")
        };
        assert_eq!(list.len(), 4);
        for (&id, expected) in list.iter().zip(REVIEWED_ROWS) {
            let (columns, cells) = dbrow_cells(&graph, id)?;
            assert_eq!(
                columns
                    .iter()
                    .map(|c| resolve_bytes(&graph, c.name, &[]).unwrap())
                    .collect::<Vec<_>>(),
                vec![
                    b"divisionID".as_slice(),
                    b"divisionNameID",
                    b"leaderTypeID",
                    b"divisionName",
                    b"leaderType"
                ]
            );
            assert_eq!(
                cells,
                vec![
                    DbCell::Signed(i64::from(expected.division_id)),
                    DbCell::Signed(i64::from(expected.division_name_id)),
                    DbCell::Signed(i64::from(expected.leader_type_id)),
                    DbCell::Null,
                    DbCell::Null
                ]
            );
        }
        assert!(rowset(&REVIEWED_ROWS[..3], Limits::default()).is_err());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("unreviewed.json");
        std::fs::write(&path, b"{}")?;
        assert!(
            NpcDivisionCatalog::prepare(&path, ReviewedDivisionBridge::ReviewedV1).is_err()
        );
        std::fs::write(&path, vec![0; MAX_ARTIFACT_BYTES + 1])?;
        assert!(
            NpcDivisionCatalog::prepare(&path, ReviewedDivisionBridge::ReviewedV1).is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires explicit private reviewed NPC division artifact path"]
    fn private_bridge_artifact_prepares_exact_target_rows() -> Result<()> {
        let path = std::env::var_os("CRUCYSIAN_NPC_DIVISION_RECEIPT")
            .context("set CRUCYSIAN_NPC_DIVISION_RECEIPT")?;
        let catalog = NpcDivisionCatalog::prepare(
            Path::new(&path),
            ReviewedDivisionBridge::ReviewedV1,
        )?;
        assert_eq!(catalog.entries(), REVIEWED_ROWS);
        assert!(!catalog.receipt().claims_captured_period_table);
        let mut value: Json = serde_json::from_slice(&std::fs::read(path)?)?;
        value["rows"][1]["division_name_id"] = Json::from(60098);
        assert!(
            NpcDivisionCatalog::from_reviewed_bytes(
                &serde_json::to_vec(&value)?,
                ReviewedDivisionBridge::ReviewedV1
            )
            .is_err()
        );
        Ok(())
    }
}
