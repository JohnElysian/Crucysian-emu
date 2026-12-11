//! Actual certificate ownership reads and a reviewed, target-matching original
//! CCP API label catalog. Qualification is not automatic certificate ownership.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals, rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    certificate_mutations::{CertificatePrerequisites, CertificateRules},
    character_certificates::CertificateGrant,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

pub const CERTIFICATE_METHODS: &[&str] = &[
    "GetMyCertificates",
    "GetCertificatesByCharacter",
    "GetCertificateCategories",
    "GetCertificateClasses",
    "GetAllShipCertificateRecommendations",
];
pub const CERTIFICATE_CATALOG_SHA256: &str =
    "73308251b7b297058a346b98e19c1c66b3dc0a9c91408e678911463620d69121";
const SOURCE_CERTIFICATES: &str =
    "971b3b9d9c8ef99d562d105120cf8db49a42b7fc53e53be17e2e641a30a38489";
const SOURCE_RELATIONSHIPS: &str =
    "1667aeca2b97c6c8e36a11767f58e1194d9e5a45e4292d76b1cce64d990d2312";
const API_SHA256: &str = "0d51026a8f3f67a34c3bb83e47074426e399a7cca7467e8e0e2ff8224dd4b528";
const API_URL: &str = "https://web.archive.org/web/20101208205840id_/http://api.eve-online.com:80/eve/CertificateTree.xml.aspx";
#[derive(Clone, Copy, Debug)]
pub enum CertificateCatalogPolicy {
    ReviewedTargetMatching2010ApiV1,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Category {
    category_id: u32,
    message_id: u32,
    api_name: String,
    target_text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Class {
    class_id: u32,
    message_id: u32,
    api_name: String,
    target_text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecommendationSource {
    url: String,
    sha256: String,
    decoded_sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema_version: u8,
    policy: String,
    target_build: u32,
    api_url: String,
    api_sha256: String,
    api_current_time: String,
    target_certificates_sha256: String,
    target_relationships_sha256: String,
    localization_main_sha256: String,
    localization_english_sha256: String,
    claims_target_server_capture: bool,
    categories: Vec<Category>,
    classes: Vec<Class>,
    certificate_associations: Vec<[u32; 4]>,
    recommendation_policy: String,
    recommendation_sources: Vec<RecommendationSource>,
    recommendation_rows: Vec<[u32; 4]>,
}
pub struct CertificateCatalog {
    baseline: Arc<BulkBaseline>,
    certificate_ids: BTreeSet<u32>,
    categories: Arc<Graph>,
    classes: Arc<Graph>,
    recommendations: Arc<Graph>,
    rules: Arc<CertificateRules>,
}
impl CertificateCatalog {
    /// Blocking cold preparation; no network or catalog discovery in an RPC.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        path: &Path,
        _policy: CertificateCatalogPolicy,
        limits: Limits,
    ) -> Result<Self> {
        let file = File::open(path).context("open reviewed certificate catalog")?;
        ensure!(
            file.metadata()?.is_file() && file.metadata()?.len() <= 128 * 1024,
            "certificate artifact size/type"
        );
        let mut bytes = Vec::new();
        file.take(128 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 128 * 1024, "certificate artifact bound");
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        ensure!(
            sha256_matches_hex(&hash, CERTIFICATE_CATALOG_SHA256),
            "certificate artifact digest mismatch"
        );
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        ensure!(
            receipt.schema_version == 2
                && receipt.policy
                    == "reviewed_target_matching_2010_ccp_certificate_api_with_crucible_recommendations_v2"
                && receipt.target_build == 360229
                && receipt.api_url == API_URL
                && receipt.api_sha256 == API_SHA256
                && receipt.api_current_time == "2010-12-08 20:58:38"
                && !receipt.claims_target_server_capture
                && receipt.target_certificates_sha256 == SOURCE_CERTIFICATES
                && receipt.target_relationships_sha256 == SOURCE_RELATIONSHIPS
                && receipt.localization_main_sha256
                    == "cd4589fa9d839bc4c329dc47aceb83b77a8d38c4d5c5e3679d20de65a60e8686"
                && receipt.localization_english_sha256
                    == "5f8dc241b00ddd6bc2b711d0490d4ecc791db71b107cb1a50567803e4deea5f6",
            "unreviewed certificate catalog provenance"
        );
        ensure!(
            receipt.categories.len() == 12
                && receipt.classes.len() == 114
                && receipt.certificate_associations.len() == 356
                && receipt.recommendation_policy == "crucible_sde_11_15_16_equal_target_join_v1"
                && receipt.recommendation_rows.len() == 555
                && receipt.recommendation_sources.len() == 3,
            "certificate catalog scope"
        );
        let expected_sources = [
            (
                "https://www.fuzzwork.co.uk/dump/old/Crucible/cru11/crtrecommendations.xls.bz2",
                "465c4b8cac9cab5ba569a213a35a3958112a2f7b0204cd45e39ebabdd4684339",
                "84217d7cc1dedbacb32e194cc474f398db786add50ea6cecc8fb3af5672b8759",
            ),
            (
                "https://www.fuzzwork.co.uk/dump/old/Crucible/cru15/crtRecommendations.sql.bz2",
                "acc66a187210f2ad1f961e3bd1542de264023970a03444dbfddf5c283fa130ff",
                "2ef2a6a68ff95c4c043965f0f6a0fd6ddc0cda576fc45b508bdee5cb15bdec8a",
            ),
            (
                "https://www.fuzzwork.co.uk/dump/old/Crucible/cru16/crtRecommendations.sql.bz2",
                "1e8876e4cca111f827b2694944d379b2259eddf97c1305284b9c41df0578f806",
                "f7b20c97c8c330318ee6bf4bfbfa96f03f92754547ef36c4008a547948036eac",
            ),
        ];
        ensure!(
            receipt
                .recommendation_sources
                .iter()
                .zip(expected_sources)
                .all(|(actual, (url, sha, decoded))| actual.url == url
                    && actual.sha256 == sha
                    && actual.decoded_sha256 == decoded),
            "unreviewed recommendation provenance"
        );
        let proof = baseline.proof()?;
        ensure!(
            proof
                .source_receipts()
                .any(|r| r.id == 5100004 && r.sha256 == SOURCE_RELATIONSHIPS),
            "certificate relationship source mismatch"
        );
        let rows = proof.load_verified_source(5100001, 8 * 1024 * 1024)?;
        ensure!(
            rows.source().sha256 == SOURCE_CERTIFICATES && rows.source().rows == 356,
            "certificate target source mismatch"
        );
        let mut columns = Vec::new();
        for name in ["certificateID", "categoryID", "classID", "grade"] {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name == name)
                .collect::<Vec<_>>();
            ensure!(found.len() == 1, "certificate source descriptor");
            columns.push(found[0].0);
        }
        let mut actual = BTreeMap::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let mut entry = [0u32; 4];
            for (index, column) in columns.iter().enumerate() {
                let NormalizedCell::Integer(value) = row.cells[*column] else {
                    bail!("certificate source integer missing")
                };
                entry[index] = u32::try_from(value)?;
                ensure!(entry[index] > 0, "certificate source identity");
            }
            ensure!(
                (1..=5).contains(&entry[3]) && actual.insert(entry[0], entry).is_none(),
                "certificate source grade/duplicate"
            );
        }
        let mut observed = BTreeMap::new();
        for entry in receipt.certificate_associations {
            ensure!(
                observed.insert(entry[0], entry).is_none(),
                "duplicate certificate API association"
            );
        }
        ensure!(
            observed == actual,
            "original API associations disagree with target"
        );
        let relations = proof.load_verified_source(5100004, 8 * 1024 * 1024)?;
        ensure!(
            relations.source().sha256 == SOURCE_RELATIONSHIPS && relations.source().rows == 1292,
            "certificate relationship source mismatch"
        );
        let column = |name: &str| {
            relations
                .columns()
                .iter()
                .position(|c| c.name == name)
                .context("certificate relationship column")
        };
        let (parent, skill, level, child) = (
            column("parentID")?,
            column("parentTypeID")?,
            column("parentLevel")?,
            column("childID")?,
        );
        let mut prerequisites = actual
            .keys()
            .map(|&id| (id, CertificatePrerequisites::default()))
            .collect::<BTreeMap<_, _>>();
        for row in relations.normalized_rows()? {
            let row = row?;
            let value = |index| -> Result<i64> {
                let NormalizedCell::Integer(value) = row.cells[index] else {
                    bail!("certificate relationship scalar")
                };
                Ok(value)
            };
            let child = u32::try_from(value(child)?)?;
            let parent = value(parent)?;
            let skill = value(skill)?;
            let level = u8::try_from(value(level)?)?;
            ensure!((1..=5).contains(&level), "certificate prerequisite level");
            let req = prerequisites
                .get_mut(&child)
                .context("unknown certificate relationship child")?;
            if parent > 0 {
                let parent = u32::try_from(parent)?;
                ensure!(
                    actual.contains_key(&parent) && skill <= 0,
                    "invalid parent certificate"
                );
                req.certificates.push(parent);
            } else {
                let skill = u32::try_from(skill)?;
                ensure!(skill > 0, "invalid parent skill");
                req.skills.push((skill, level));
            }
        }
        for req in prerequisites.values_mut() {
            req.certificates.sort_unstable();
            req.certificates.dedup();
            req.skills.sort_unstable();
            req.skills.dedup();
        }
        let encoded = baseline.manifest_sha256();
        ensure!(
            encoded.len() == 64 && encoded.is_ascii(),
            "certificate manifest encoding"
        );
        let mut manifest = [0u8; 32];
        for (i, byte) in manifest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&encoded[i * 2..i * 2 + 2], 16)?;
        }
        let rules = Arc::new(CertificateRules {
            generation: baseline.generation(),
            manifest,
            certificates: prerequisites,
        });
        let category_ids = actual.values().map(|r| r[1]).collect::<BTreeSet<_>>();
        let class_ids = actual.values().map(|r| r[2]).collect::<BTreeSet<_>>();
        let mut categories = BTreeMap::new();
        let mut classes = BTreeMap::new();
        for row in receipt.categories {
            let alias =
                row.category_id == 5 && row.api_name == "Defence" && row.target_text == "Defense";
            ensure!(
                (7..=19).contains(&row.message_id)
                    && (alias || row.api_name == row.target_text)
                    && categories.insert(row.category_id, row.message_id).is_none(),
                "certificate category association"
            );
        }
        for row in receipt.classes {
            ensure!(
                (59287..=59425).contains(&row.message_id)
                    && row.api_name == row.target_text
                    && classes.insert(row.class_id, row.message_id).is_none(),
                "certificate class association"
            );
        }
        ensure!(
            categories.keys().copied().collect::<BTreeSet<_>>() == category_ids
                && classes.keys().copied().collect::<BTreeSet<_>>() == class_ids,
            "certificate label coverage"
        );
        let categories = Arc::new(label_graph(
            &categories,
            b"categoryID",
            b"categoryNameID",
            limits,
        )?);
        let classes = Arc::new(label_graph(&classes, b"classID", b"classNameID", limits)?);
        let types = InventoryTypeCatalog::prepare(Arc::clone(&baseline))?;
        let mut recommendation_ids = BTreeSet::new();
        let mut pairs = BTreeSet::new();
        let mut ships = BTreeSet::new();
        let mut certificates = BTreeSet::new();
        for &[id, ship, certificate, level] in &receipt.recommendation_rows {
            ensure!(
                id > 0
                    && id <= i32::MAX as u32
                    && ship > 0
                    && certificate > 0
                    && level == 0
                    && actual.contains_key(&certificate)
                    && types.classify(u64::from(ship))?.category_id == 6
                    && recommendation_ids.insert(id)
                    && pairs.insert((ship, certificate)),
                "invalid ship certificate recommendation"
            );
            ships.insert(ship);
            certificates.insert(certificate);
        }
        ensure!(
            ships.len() == 166 && certificates.len() == 84,
            "recommendation catalog coverage changed"
        );
        let recommendations =
            Arc::new(recommendations_graph(&receipt.recommendation_rows, limits)?);
        Ok(Self {
            baseline,
            certificate_ids: actual.keys().copied().collect(),
            categories,
            classes,
            recommendations,
            rules,
        })
    }
    pub fn certificate_count(&self) -> usize {
        self.certificate_ids.len()
    }
    pub(crate) fn mutation_rules(&self) -> Arc<CertificateRules> {
        Arc::clone(&self.rules)
    }
}
pub struct CertificateService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<CertificateCatalog>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl CertificateService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<CertificateCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings)
                && catalog.baseline.proof()?.uses_storage(&storage),
            "certificate service authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            catalog,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for CertificateService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("certificate ownership read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "certificate account authority mismatch"
            );
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                bail!("certificate argument tuple")
            };
            if let Some(n) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(n),Some(Value::Dict(v))if v.is_empty()),
                    "certificate methods take no keywords"
                );
            }
            match method {
                b"GetCertificateCategories" => {
                    ensure!(args.is_empty(), "certificate categories arity");
                    return Ok(ServiceReply::graph(Arc::clone(&self.catalog.categories)));
                }
                b"GetCertificateClasses" => {
                    ensure!(args.is_empty(), "certificate classes arity");
                    return Ok(ServiceReply::graph(Arc::clone(&self.catalog.classes)));
                }
                b"GetAllShipCertificateRecommendations" => {
                    ensure!(args.is_empty(), "certificate recommendations arity");
                    return Ok(ServiceReply::graph(Arc::clone(
                        &self.catalog.recommendations,
                    )));
                }
                _ => {}
            }
            let public = match method {
                b"GetMyCertificates" => {
                    ensure!(args.is_empty(), "owned certificates arity");
                    None
                }
                b"GetCertificatesByCharacter" => {
                    ensure!(args.len() == 1, "public certificates arity");
                    let value = crate::bulk_service::integer(
                        g.nodes.get(args[0]).context("certificate character node")?,
                    )?;
                    ensure!(
                        (1..=i64::from(i32::MAX)).contains(&value),
                        "certificate character I4 bound"
                    );
                    Some(value as u64)
                }
                _ => bail!("unsupported certificate method"),
            };
            let selected = session
                .selected_character()?
                .context("certificate ownership requires selected character")?;
            let (storage, expected, catalog, limits) = (
                self.storage.clone(),
                Arc::clone(&selected),
                Arc::clone(&self.catalog),
                self.limits,
            );
            let (graph, selected_guard, target_guard) = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.character_certificates_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        public,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "certificate selected context changed"
                    );
                    let generation = catalog.baseline.generation();
                    let manifest = catalog.baseline.manifest_sha256();
                    ensure!(
                        snapshot.target_profile.catalog_generation == generation
                            && sha256_matches_hex(
                                &snapshot.target_profile.catalog_manifest_sha256,
                                manifest
                            ),
                        "certificate target publication mismatch"
                    );
                    ensure!(
                        snapshot
                            .certificates
                            .iter()
                            .all(|r| catalog.certificate_ids.contains(&r.certificate_id)),
                        "unknown certificate ownership ID"
                    );
                    let graph = Arc::new(grants_graph(&snapshot.certificates, limits)?);
                    let target_guard =
                        if snapshot.target_profile.character_id != snapshot.profile.character_id {
                            let target = &snapshot.target_profile;
                            let (current, guard) = storage.reserve_character_publication(
                                target.account_id,
                                target.character_id,
                            )?;
                            if !same_inventory_context(target, &current)
                                || target.data_revision != current.data_revision
                            {
                                return Err(crucysian_storage::Error::PublicationBusy.into());
                            }
                            Some(guard)
                        } else {
                            None
                        };
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    if !same_inventory_context(&expected, &current)
                        || snapshot.profile.data_revision != current.data_revision
                    {
                        return Err(crucysian_storage::Error::PublicationBusy.into());
                    }
                    Ok((graph, guard, target_guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|p| Arc::ptr_eq(&p, &selected)),
                "certificate selected control revoked"
            );
            let mut reply = ServiceReply::graph(graph);
            reply._hold = Some(Arc::new((selected_guard, target_guard)));
            Ok(reply)
        })
    }
}
use crucysian_protocol::push;
fn keyval(g: &mut Graph, fields: &[(&[u8], i64)]) -> NodeId {
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    let mut pairs = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let key = push(g, Value::Bytes(name.to_vec()));
        let value = push(g, Value::Int(*value));
        pairs.push((key, value));
    }
    let state = push(g, Value::Dict(pairs));
    push(g, Value::Instance { class, state })
}
fn label_graph(
    labels: &BTreeMap<u32, u32>,
    id_field: &[u8],
    name_field: &[u8],
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut pairs = Vec::with_capacity(labels.len());
    for (&id, &message) in labels {
        let key = push(&mut g, Value::Int(i64::from(id)));
        let value = keyval(
            &mut g,
            &[(id_field, i64::from(id)), (name_field, i64::from(message))],
        );
        pairs.push((key, value));
    }
    g.root = push(&mut g, Value::Dict(pairs));
    encode_legacy(&g, limits)?;
    Ok(g)
}
/// Target consumers call CRowset.Filter on the two ID fields. Descriptor
/// widths are a read-side policy; the recommendation facts are sourced data.
fn recommendations_graph(rows: &[[u32; 4]], limits: Limits) -> Result<Graph> {
    ensure!(
        rows.len() <= limits.container_items && rows.len() + 24 <= limits.nodes,
        "recommendation wire budget"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::with_capacity(rows.len() + 24),
    };
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = Vec::with_capacity(4);
    for name in [
        b"recommendationID".as_slice(),
        b"shipTypeID",
        b"certificateID",
        b"recommendationLevel",
    ] {
        let name = push(&mut g, Value::Bytes(name.to_vec()));
        let kind = push(&mut g, Value::Int(3));
        columns.push(push(&mut g, Value::Tuple(vec![name, kind])));
    }
    let columns = push(&mut g, Value::Tuple(columns));
    let args = push(&mut g, Value::Tuple(vec![columns]));
    let ctor = push(&mut g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut g,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut g, Value::Tuple(vec![class]));
    let header = push(&mut g, Value::Bytes(b"header".to_vec()));
    let header = push(&mut g, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut g, Value::Tuple(vec![class, header]));
    let mut encoded = Vec::with_capacity(rows.len());
    for values in rows {
        let mut raw = [0u8; 17];
        for (index, value) in values.iter().enumerate() {
            raw[index * 4..index * 4 + 4].copy_from_slice(&i32::try_from(*value)?.to_le_bytes());
        }
        encoded.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects: vec![],
            },
        ));
    }
    g.root = push(
        &mut g,
        Value::NewObj {
            data,
            list: encoded,
            dict: vec![],
        },
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}
fn grants_graph(grants: &[CertificateGrant], limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut rows = Vec::with_capacity(grants.len());
    for grant in grants {
        rows.push(keyval(
            &mut g,
            &[
                (b"certificateID", i64::from(grant.certificate_id)),
                (b"grantDate", i64::try_from(grant.grant_filetime)?),
                (b"visibilityFlags", i64::from(grant.visibility_flags)),
            ],
        ));
    }
    g.root = push(&mut g, Value::List(rows));
    encode_legacy(&g, limits)?;
    Ok(g)
}

#[cfg(test)]
mod recommendation_tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, resolve_bytes};

    #[test]
    fn recommendations_are_filterable_dbrows_with_real_source_fields() -> Result<()> {
        let source = [[4, 642, 86, 0], [5, 22452, 16, 0]];
        let limits = Limits::default();
        let graph = decode(
            &encode_legacy(&recommendations_graph(&source, limits)?, limits)?,
            limits,
        )?;
        let Value::NewObj { data, list, .. } = &graph.nodes[graph.root] else {
            bail!("recommendations must be a CRowset")
        };
        let Value::Tuple(outer) = &graph.nodes[*data] else {
            bail!("invalid rowset constructor")
        };
        let Value::Tuple(class) = &graph.nodes[outer[0]] else {
            bail!("invalid rowset class")
        };
        assert!(matches!(&graph.nodes[class[0]], Value::Global(name) if name==b"dbutil.CRowset"));
        assert_eq!(list.len(), 2);
        let (columns, row) = dbrow_cells(&graph, list[0])?;
        let names = columns
            .iter()
            .map(|c| Ok((resolve_bytes(&graph, c.name, &[])?, c.db_type)))
            .collect::<crucysian_protocol::Result<Vec<_>>>()?;
        assert_eq!(
            names,
            vec![
                (b"recommendationID".as_slice(), 3),
                (b"shipTypeID", 3),
                (b"certificateID", 3),
                (b"recommendationLevel", 3)
            ]
        );
        assert_eq!(
            row,
            vec![
                DbCell::Signed(4),
                DbCell::Signed(642),
                DbCell::Signed(86),
                DbCell::Signed(0)
            ]
        );
        let (_, second) = dbrow_cells(&graph, list[1])?;
        assert_eq!(second[1], DbCell::Signed(22452));
        assert!(
            recommendations_graph(
                &source,
                Limits {
                    nodes: 10,
                    ..limits
                }
            )
            .is_err()
        );
        Ok(())
    }
}
