//! A single explicitly selected server bulk baseline, not revision history.
//!
//! The baseline ties an observed installed version file to the verified static
//! authority and original source hashes. Its guard prevents static replacement
//! without holding a long-lived SQLite read transaction. Source files must be
//! quiescent during preparation; hashes are rechecked before accepting them.
//! The target's MD5 covers only the sorted ID list, not client file contents.
//! Full-file transfer is opt-in and uses the same proof; no changed-row history
//! or native startup success is implied.
use crate::{
    blocking_work::BlockingWork,
    bulk_publication::VerifiedBulkPublication,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, decode, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::static_lease::StaticPublicationGuard;
use md5::Md5;
use sha2::{Digest, Sha256};
use std::sync::{Arc, atomic::AtomicBool};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineSource {
    pub id: u64,
    pub sha256: String,
    pub rows: u64,
    pub bytes: u64,
}
/// Construction requires the original complete source-to-authority proof.
/// This is a project-selected baseline, not a historical server version.
pub struct BulkBaseline {
    guard: StaticPublicationGuard,
    change_id: i64,
    branch: i64,
    version_sha256: String,
    sources: Box<[BaselineSource]>,
    id_md5: String,
    version_reply: Arc<Graph>,
    ids_reply: Arc<Graph>,
    ok_reply: Arc<Graph>,
    hash_mismatch_reply: Arc<Graph>,
    proof: Option<Arc<VerifiedBulkPublication>>,
    pub(crate) transfer_claim: Arc<AtomicBool>,
}
impl BulkBaseline {
    /// Retain the exact authority proof needed to prepare full-file transfer.
    pub fn prepare_owned(proof: Arc<VerifiedBulkPublication>) -> Result<Self> {
        let mut baseline = Self::prepare(&proof)?;
        baseline.proof = Some(proof);
        Ok(baseline)
    }
    /// Blocking preparation; call on the shared bounded worker pool. The
    /// caller must keep source files quiescent while the server uses this data.
    pub fn prepare(proof: &VerifiedBulkPublication) -> Result<Self> {
        let guard = proof.lease_publication()?;
        let snapshot = proof.open_transfer_lease()?;
        snapshot.verify_source_files()?;
        let bytes = proof.read_installed_version()?;
        let (change_id, branch) = decode_version(&bytes)?;
        ensure!(
            proof.read_installed_version()? == bytes,
            "installed bulk version changed during preparation"
        );
        let version_sha256 = base16ct::lower::encode_string(&Sha256::digest(&bytes));
        let mut sources = proof
            .source_receipts()
            .map(|s| BaselineSource {
                id: s.id,
                sha256: s.sha256.to_owned(),
                rows: s.rows,
                bytes: s.bytes,
            })
            .collect::<Vec<_>>();
        sources.sort_unstable_by_key(|s| s.id);
        ensure!(
            sources.len() == 83
                && sources.iter().all(|s| s.id > 0 && s.id <= i32::MAX as u64)
                && sources.windows(2).all(|w| w[0].id != w[1].id),
            "invalid verified bulk source set"
        );
        let ids = sources.iter().map(|s| s.id).collect::<Vec<_>>();
        let id_md5 = id_list_md5(&ids)?;
        let mut id_nodes = ids
            .iter()
            .map(|id| Value::Int(*id as i64))
            .collect::<Vec<_>>();
        let root = id_nodes.len();
        id_nodes.push(Value::List((0..root).collect()));
        let ids_reply = Arc::new(Graph {
            root,
            nodes: id_nodes,
        });
        let version_reply = Arc::new(Graph {
            root: 2,
            nodes: vec![
                Value::Int(change_id),
                Value::Int(branch),
                Value::Tuple(vec![0, 1]),
            ],
        });
        // Explicit local policy: no unsubmitted BSD changes are represented.
        let ok_reply = Arc::new(Graph {
            root: 4,
            nodes: vec![
                Value::Bytes(b"type".to_vec()),
                Value::Int(0),
                Value::Bytes(b"allowUnsubmitted".to_vec()),
                Value::Bool(false),
                Value::Dict(vec![(0, 1), (2, 3)]),
            ],
        });
        let mut mismatch = (*ids_reply).clone();
        let ids = mismatch.root;
        let start = mismatch.nodes.len();
        mismatch.nodes.extend([
            Value::Bytes(b"type".to_vec()),
            Value::Int(2),
            Value::Bytes(b"allowUnsubmitted".to_vec()),
            Value::Bool(false),
            Value::Bytes(b"data".to_vec()),
            Value::Dict(vec![
                (start, start + 1),
                (start + 2, start + 3),
                (start + 4, ids),
            ]),
        ]);
        mismatch.root = start + 5;
        let hash_mismatch_reply = Arc::new(mismatch);
        drop(snapshot);
        Ok(Self {
            guard,
            change_id,
            branch,
            version_sha256,
            sources: sources.into_boxed_slice(),
            id_md5,
            version_reply,
            ids_reply,
            ok_reply,
            hash_mismatch_reply,
            proof: None,
            transfer_claim: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn generation(&self) -> u64 {
        self.guard.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.guard.manifest_sha256()
    }
    pub fn version_sha256(&self) -> &str {
        &self.version_sha256
    }
    pub fn change_id(&self) -> i64 {
        self.change_id
    }
    pub fn branch(&self) -> i64 {
        self.branch
    }
    pub fn sources(&self) -> &[BaselineSource] {
        &self.sources
    }
    pub fn id_list_md5(&self) -> &str {
        &self.id_md5
    }
    pub(crate) fn proof(&self) -> Result<Arc<VerifiedBulkPublication>> {
        self.proof
            .as_ref()
            .cloned()
            .context("baseline does not retain its original proof")
    }
    /// A reviewed catalog binds to the client bulk sources it was derived from
    /// (`target.sources`: bulk ID and SHA-256), never to one database's
    /// publication record. Every universe built from the same client verifies
    /// the same sources, while its generation and manifest also record importer
    /// details and the installed blue.dll, so they differ between universes.
    pub(crate) fn ensure_reviewed_sources(
        &self,
        sources: &serde_json::Value,
        what: &str,
    ) -> Result<()> {
        let sources = sources
            .as_array()
            .filter(|sources| !sources.is_empty())
            .with_context(|| format!("{what} target sources missing"))?;
        let proof = self.proof()?;
        for source in sources {
            let id = source["id"]
                .as_u64()
                .with_context(|| format!("{what} target source ID missing"))?;
            let sha256 = source["sha256"]
                .as_str()
                .with_context(|| format!("{what} target source hash missing"))?;
            ensure!(
                proof
                    .source_receipts()
                    .any(|verified| verified.id == id && verified.sha256 == sha256),
                "{what} source {id} differs from this universe's client data"
            );
        }
        Ok(())
    }
}

fn id_list_md5(ids: &[u64]) -> Result<String> {
    ensure!(
        ids.len() <= 83
            && ids.iter().all(|&v| v > 0 && v <= i32::MAX as u64)
            && ids.windows(2).all(|w| w[0] < w[1]),
        "invalid sorted bulk IDs"
    );
    let text = format!(
        "[{}]",
        ids.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(base16ct::lower::encode_string(&Md5::digest(
        text.as_bytes(),
    )))
}
pub(crate) fn integer(value: &Value) -> Result<i64> {
    match value {
        Value::Int(n) => Ok(*n),
        // A zero-length little-endian two's-complement integer is zero.
        Value::Long(bytes) if bytes.is_empty() => Ok(0),
        Value::Long(bytes) => {
            let negative = bytes.last().is_some_and(|v| v & 0x80 != 0);
            let fill = if negative { 0xff } else { 0 };
            ensure!(
                bytes.len() <= 8 || bytes[8..].iter().all(|b| *b == fill),
                "integer outside supported range"
            );
            let mut buf = [fill; 8];
            let n = bytes.len().min(8);
            buf[..n].copy_from_slice(&bytes[..n]);
            let n = i64::from_le_bytes(buf);
            ensure!((n < 0) == negative, "integer outside supported range");
            Ok(n)
        }
        _ => bail!("expected integer"),
    }
}
pub(crate) fn node(graph: &Graph, id: NodeId) -> Result<&Value> {
    graph.nodes.get(id).context("invalid graph node")
}
pub(crate) fn ascii<'a>(graph: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    let v = match node(graph, id)? {
        Value::Unicode(s) => s.as_bytes(),
        Value::Bytes(_) | Value::StringTable(_) => resolve_bytes(graph, id, table)?,
        _ => bail!("expected text"),
    };
    ensure!(v.is_ascii() && v.len() <= 128, "unsupported text");
    Ok(v)
}
fn decode_version(bytes: &[u8]) -> Result<(i64, i64)> {
    let graph = decode(
        bytes,
        Limits {
            bytes: 65536,
            nodes: 128,
            depth: 8,
            container_items: 32,
            shared: 32,
        },
    )?;
    let Value::Dict(entries) = node(&graph, graph.root)? else {
        bail!("bulk version is not a dictionary")
    };
    let mut change = None;
    let mut branch = None;
    for &(key, value) in entries {
        match ascii(&graph, key, &[])? {
            b"changeID" if change.is_none() => change = Some(integer(node(&graph, value)?)?),
            b"branch" if branch.is_none() => branch = Some(integer(node(&graph, value)?)?),
            _ => bail!("unknown or duplicate bulk version field"),
        }
    }
    let (change, branch) = (
        change.context("bulk changeID missing")?,
        branch.context("bulk branch missing")?,
    );
    ensure!(change >= 0 && branch >= 0, "invalid bulk version values");
    Ok((change, branch))
}

pub struct BulkService {
    baseline: Arc<BulkBaseline>,
    table: Arc<[Vec<u8>]>,
    work: BlockingWork,
    transfers: Option<Arc<crate::bulk_transfer::BulkTransfers>>,
}
impl BulkService {
    pub(crate) fn baseline(&self) -> &Arc<BulkBaseline> {
        &self.baseline
    }
    pub(crate) fn transfers(&self) -> Option<&Arc<crate::bulk_transfer::BulkTransfers>> {
        self.transfers.as_ref()
    }
    pub fn new(
        baseline: Arc<BulkBaseline>,
        table: Arc<[Vec<u8>]>,
        work: BlockingWork,
    ) -> Result<Self> {
        ensure!(
            table.len() == 195 && table.iter().all(|s| !s.is_empty() && s.len() <= 256),
            "invalid target string table"
        );
        Ok(Self {
            baseline,
            table,
            work,
            transfers: None,
        })
    }
    pub fn with_transfers(
        mut self,
        transfers: Arc<crate::bulk_transfer::BulkTransfers>,
    ) -> Result<Self> {
        ensure!(
            Arc::ptr_eq(&self.baseline, transfers.baseline()),
            "transfer baseline differs"
        );
        self.transfers = Some(transfers);
        Ok(self)
    }
    /// Register the full method set as one unit. Hosts enabling transfer
    /// fallback must install this complete registration, not a subset.
    pub fn registration(
        self: Arc<Self>,
        route: Option<String>,
        roles: crucysian_domain::roles::RoleMask,
        implementation_revision: [u8; 32],
    ) -> crate::service_registry::ServiceRegistration {
        let mut names = vec!["GetVersion", "GetAllBulkIDs", "UpdateBulk"];
        if self.transfers.is_some() {
            names.extend(["GetFullFiles", "GetFullFilesChunk"]);
        }
        crate::service_registry::ServiceRegistration {
            name: "bulkMgr".into(),
            route,
            methods: names
                .into_iter()
                .map(|name| crate::service_registry::MethodRegistration {
                    name: name.into(),
                    roles,
                    implementation_revision,
                    handler: self.clone(),
                })
                .collect(),
        }
    }
    fn handle(
        baseline: &BulkBaseline,
        table: &[Vec<u8>],
        request: &ServiceRequest,
        transfers_enabled: bool,
    ) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = ascii(graph, request.method(), table)?;
        let Value::Tuple(args) = node(graph, request.args())? else {
            bail!("invalid bulk arguments")
        };
        if let Some(id) = request.kwargs() {
            ensure!(
                matches!(node(graph,id)?,Value::Dict(v) if v.is_empty()),
                "unsupported bulk keywords"
            );
        }
        match method {
            b"GetVersion" if args.is_empty() => Ok(Arc::clone(&baseline.version_reply)),
            b"GetAllBulkIDs" if args.is_empty() => Ok(Arc::clone(&baseline.ids_reply)),
            b"UpdateBulk" if args.len() == 3 => {
                let change = integer(node(graph, args[0])?)?;
                let hash = if matches!(node(graph, args[1])?, Value::None) {
                    None
                } else {
                    Some(ascii(graph, args[1], table)?)
                };
                let branch = integer(node(graph, args[2])?)?;
                ensure!(change >= 0 && branch >= 0, "invalid bulk version");
                if transfers_enabled && (branch != baseline.branch || change != baseline.change_id)
                {
                    let status = if branch != baseline.branch {
                        1
                    } else if change > baseline.change_id {
                        3
                    } else {
                        5
                    };
                    return Ok(Arc::new(Graph {
                        root: 6,
                        nodes: vec![
                            Value::Bytes(b"type".to_vec()),
                            Value::Int(status),
                            Value::Bytes(b"allowUnsubmitted".to_vec()),
                            Value::Bool(false),
                            Value::Bytes(b"version".to_vec()),
                            Value::Int(baseline.change_id),
                            Value::Dict(vec![(0, 1), (2, 3), (4, 5)]),
                        ],
                    }));
                }
                if transfers_enabled && change == baseline.change_id && branch == baseline.branch {
                    // The target retries with None after reconciling the ID set.
                    // This explicitly skips its ID hash check; it cannot attest
                    // to the client's files or remove installed system extras.
                    return Ok(Arc::clone(
                        if hash.is_none() || hash == Some(baseline.id_md5.as_bytes()) {
                            &baseline.ok_reply
                        } else {
                            &baseline.hash_mismatch_reply
                        },
                    ));
                }
                ensure!(
                    change == baseline.change_id
                        && branch == baseline.branch
                        && hash == Some(baseline.id_md5.as_bytes()),
                    "bulk state is not the represented baseline; transfer unavailable"
                );
                Ok(Arc::clone(&baseline.ok_reply))
            }
            _ => bail!("unsupported bulk method or arguments"),
        }
    }
}
impl ServiceHandler for BulkService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let baseline = Arc::clone(&self.baseline);
            let table = Arc::clone(&self.table);
            let request = request.clone();
            let transfers_enabled = self.transfers.is_some();
            self.work
                .submit(move || Self::handle(&baseline, &table, &request, transfers_enabled))?
                .await?
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> crate::service_registry::ReplyFuture<'a> {
        Box::pin(async move {
            let method = ascii(request.graph(), request.method(), &self.table)?;
            if matches!(method, b"GetFullFiles" | b"GetFullFilesChunk") {
                let transfers = self
                    .transfers
                    .as_ref()
                    .context("full-file transfer unavailable")?;
                transfers.call(session, request, &self.table).await
            } else {
                Ok(crate::service_registry::ServiceReply::graph(
                    self.call(session, request).await?,
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "publish")]
    use crate::bulk_publication::tests::fixture;
    use crucysian_protocol::encode_legacy;
    #[cfg(feature = "publish")]
    use crucysian_protocol::rpc::build_service_request_payload;

    #[cfg(feature = "publish")]
    fn request(method: &str, values: Vec<Value>) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(method.as_bytes().to_vec())],
        };
        let mut args = Vec::new();
        for value in values {
            args.push(graph.nodes.len());
            graph.nodes.push(value);
        }
        let args_id = graph.nodes.len();
        graph.nodes.push(Value::Tuple(args));
        let overlay =
            build_service_request_payload(&graph, 0, args_id, None, &[], Limits::default())?;
        graph.nodes.extend(overlay.nodes);
        graph.root = overlay.root;
        Ok(ServiceRequest::decode(
            &graph,
            graph.root,
            &[],
            Limits::default(),
        )?)
    }
    #[test]
    fn id_hash_matches_independent_python_list_format_vectors() {
        assert_eq!(
            id_list_md5(&[]).unwrap(),
            "d751713988987e9331980363e24189ce"
        );
        assert_eq!(
            id_list_md5(&[1, 2, 3]).unwrap(),
            "49a5a960c5714c2e29dd1a7e7b950741"
        );
        assert_eq!(
            id_list_md5(&[5, 10, 100]).unwrap(),
            "7a7f9e1e60ae1fe8404f344a70866f55"
        );
        assert!(id_list_md5(&[3, 2]).is_err());
        assert!(id_list_md5(&[1, 1]).is_err());
        assert!(id_list_md5(&[i32::MAX as u64 + 1]).is_err());
    }
    #[test]
    fn version_decoder_rejects_unknown_duplicate_and_locked_records() -> Result<()> {
        let make = |entries: Vec<(usize, usize)>| Graph {
            root: 6,
            nodes: vec![
                Value::Bytes(b"changeID".to_vec()),
                Value::Int(42),
                Value::Bytes(b"branch".to_vec()),
                Value::Int(3),
                Value::Bytes(b"fullFileLock".to_vec()),
                Value::Bool(false),
                Value::Dict(entries),
            ],
        };
        let good = encode_legacy(&make(vec![(0, 1), (2, 3)]), Limits::default())?;
        assert_eq!(decode_version(&good)?, (42, 3));
        for pairs in [
            vec![(0, 1)],
            vec![(0, 1), (0, 1), (2, 3)],
            vec![(0, 1), (2, 3), (4, 5)],
        ] {
            assert!(decode_version(&encode_legacy(&make(pairs), Limits::default())?).is_err());
        }
        Ok(())
    }
    #[cfg(feature = "publish")]
    #[test]
    fn baseline_is_pinned_to_real_receipts_and_only_matching_status_is_supported() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, client, bundle, _, proof) = fixture(dir.path())?;
        let baseline = Arc::new(BulkBaseline::prepare(&proof)?);
        assert_eq!(baseline.generation(), 1);
        assert_eq!((baseline.change_id(), baseline.branch()), (42, 3));
        assert_eq!(baseline.sources().len(), 83);
        assert_eq!(baseline.manifest_sha256(), proof.manifest_sha256());
        assert_eq!(
            baseline.version_sha256(),
            base16ct::lower::encode_string(&Sha256::digest(proof.read_installed_version()?))
        );
        assert!(matches!(
            db.publish_static_database(&client, &bundle, 1, 2),
            Err(crucysian_storage::Error::Conflict(
                "static publication is leased"
            ))
        ));
        db.create_wallet(91, false)?;
        db.flush()?;
        let table: Vec<Vec<u8>> = (0..195)
            .map(|i| format!("entry-{i}").into_bytes())
            .collect();
        let version =
            BulkService::handle(&baseline, &table, &request("GetVersion", vec![])?, false)?;
        assert!(matches!(&version.nodes[version.root],Value::Tuple(v) if v.len()==2));
        let ids =
            BulkService::handle(&baseline, &table, &request("GetAllBulkIDs", vec![])?, false)?;
        assert!(matches!(&ids.nodes[ids.root],Value::List(v) if v.len()==83));
        let args = || {
            vec![
                Value::Int(42),
                Value::Bytes(baseline.id_md5.as_bytes().to_vec()),
                Value::Int(3),
            ]
        };
        let first = BulkService::handle(&baseline, &table, &request("UpdateBulk", args())?, false)?;
        let again = BulkService::handle(&baseline, &table, &request("UpdateBulk", args())?, false)?;
        assert!(Arc::ptr_eq(&first, &again));
        let Value::Dict(fields) = &first.nodes[first.root] else {
            panic!("status dictionary")
        };
        assert_eq!(first.nodes[fields[0].1], Value::Int(0));
        assert_eq!(first.nodes[fields[1].1], Value::Bool(false));
        for values in [
            vec![
                Value::Int(41),
                Value::Bytes(baseline.id_md5.as_bytes().to_vec()),
                Value::Int(3),
            ],
            vec![
                Value::Int(43),
                Value::Bytes(baseline.id_md5.as_bytes().to_vec()),
                Value::Int(3),
            ],
            vec![
                Value::Int(42),
                Value::Bytes(baseline.id_md5.as_bytes().to_vec()),
                Value::Int(4),
            ],
            vec![
                Value::Int(42),
                Value::Bytes(b"wrong".to_vec()),
                Value::Int(3),
            ],
            vec![Value::Int(42), Value::None, Value::Int(3)],
        ] {
            assert!(
                BulkService::handle(&baseline, &table, &request("UpdateBulk", values)?, false)
                    .is_err()
            );
        }
        for (change, branch, expected) in [(42, 4, 1), (43, 3, 3), (41, 3, 5)] {
            let values = vec![Value::Int(change), Value::None, Value::Int(branch)];
            let result =
                BulkService::handle(&baseline, &table, &request("UpdateBulk", values)?, true)?;
            let Value::Dict(fields) = &result.nodes[result.root] else {
                panic!("fallback status")
            };
            assert_eq!(result.nodes[fields[0].1], Value::Int(expected));
            assert_eq!(result.nodes[fields[1].1], Value::Bool(false));
            assert_eq!(result.nodes[fields[2].1], Value::Int(42));
        }
        let skipped = BulkService::handle(
            &baseline,
            &table,
            &request(
                "UpdateBulk",
                vec![Value::Int(42), Value::None, Value::Int(3)],
            )?,
            true,
        )?;
        assert!(Arc::ptr_eq(&skipped, &baseline.ok_reply));
        let mismatch = BulkService::handle(
            &baseline,
            &table,
            &request(
                "UpdateBulk",
                vec![
                    Value::Int(42),
                    Value::Bytes(b"wrong".to_vec()),
                    Value::Int(3),
                ],
            )?,
            true,
        )?;
        assert!(Arc::ptr_eq(&mismatch, &baseline.hash_mismatch_reply));
        let wire = decode(
            &encode_legacy(&mismatch, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(fields) = &wire.nodes[wire.root] else {
            panic!("mismatch dictionary")
        };
        assert_eq!(wire.nodes[fields[0].1], Value::Int(2));
        assert_eq!(wire.nodes[fields[1].1], Value::Bool(false));
        let Value::List(ids) = &wire.nodes[fields[2].1] else {
            panic!("mutable server ID list")
        };
        let ids = ids
            .iter()
            .map(|&id| integer(&wire.nodes[id]))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            ids,
            baseline
                .sources()
                .iter()
                .map(|source| source.id as i64)
                .collect::<Vec<_>>()
        );
        drop(first);
        drop(again);
        drop(version);
        drop(ids);
        drop(baseline);
        drop(proof);
        assert_eq!(
            db.publish_static_database(&client, &bundle, 1, 2)?
                .generation,
            2
        );
        db.shutdown()?;
        Ok(())
    }
    #[cfg(feature = "publish")]
    #[test]
    fn changed_source_or_oversized_version_cannot_become_a_baseline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, client, _, _, proof) = fixture(dir.path())?;
        let id = proof.source_receipts().next().unwrap().id;
        std::fs::write(client.join(format!("bulkdata/{id}.cache2")), b"changed")?;
        assert!(BulkBaseline::prepare(&proof).is_err());
        std::fs::write(client.join("bulkdata/version"), vec![0; 65537])?;
        assert!(proof.read_installed_version().is_err());
        drop(proof);
        db.shutdown()?;
        Ok(())
    }

    #[cfg(feature = "publish")]
    #[tokio::test]
    #[ignore = "decodes the installed client's bulk data: minutes in a debug build"]
    async fn authenticated_bulk_handler_reconciles_ids_with_real_source_rows() -> Result<()> {
        use crate::{
            account_service::{AccountLimits, AccountPolicy, AccountService},
            bulk_transfer::{BulkTransfers, TransferLimits},
            gps::{AccountRequest, PasswordEvidence},
            login::{LoginHost, LoginRegistry},
            transport::HandshakeHost,
        };
        use zeroize::Zeroizing;
        let dir = tempfile::tempdir()?;
        let (db, client, _, _, proof) = fixture(dir.path())?;
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof))?);
        let work = BlockingWork::new(1)?;
        let transfers = BulkTransfers::prepare(
            Arc::clone(&baseline),
            work.clone(),
            TransferLimits {
                decode_bytes: 4 * 1024 * 1024,
                cached_sources: 1,
                active_sets: 2,
                waiters: 2,
                expiry: std::time::Duration::from_secs(30),
                fragment: Limits::default(),
            },
        )?;
        let peer = "127.0.0.1:26000".parse()?;
        let accounts = AccountService::new(
            db.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 2,
            },
        )?;
        let table: Vec<Vec<u8>> = (0..195)
            .map(|i| format!("entry-{i}").into_bytes())
            .collect();
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(1, 1)?,
            Arc::new(table.clone()),
            None,
        );
        let auth = host
            .authenticate(
                peer,
                AccountRequest {
                    username: "pilot".into(),
                    was_unicode: true,
                    raw_username: None,
                    password: PasswordEvidence::Plaintext(Zeroizing::new("pass".into())),
                    language: "EN".into(),
                    affiliate_id: 0,
                },
            )
            .await?
            .unwrap();
        let handler = BulkService::new(Arc::clone(&baseline), table.into(), work)?
            .with_transfers(transfers)?;
        let version = handler
            .call(&auth.session, &request("GetVersion", vec![])?)
            .await?;
        assert!(Arc::ptr_eq(&version, &baseline.version_reply));
        let status = handler
            .call(
                &auth.session,
                &request(
                    "UpdateBulk",
                    vec![
                        Value::Int(42),
                        Value::Bytes(baseline.id_md5.as_bytes().to_vec()),
                        Value::Int(3),
                    ],
                )?,
            )
            .await?;
        assert!(Arc::ptr_eq(&status, &baseline.ok_reply));
        let server_ids = baseline.sources().iter().map(|v| v.id).collect::<Vec<_>>();
        let missing = server_ids[0];
        let extra = i32::MAX as u64;
        let mut client_ids = server_ids[1..].to_vec();
        client_ids.push(extra);
        let mismatch = handler
            .call(
                &auth.session,
                &request(
                    "UpdateBulk",
                    vec![
                        Value::Int(42),
                        Value::Bytes(id_list_md5(&client_ids)?.into_bytes()),
                        Value::Int(3),
                    ],
                )?,
            )
            .await?;
        let mismatch = decode(
            &encode_legacy(&mismatch, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(fields) = &mismatch.nodes[mismatch.root] else {
            panic!("mismatch mapping")
        };
        let field = |name: &[u8]| {
            fields
                .iter()
                .find_map(|&(key, value)| {
                    (resolve_bytes(&mismatch, key, &[]).ok() == Some(name)).then_some(value)
                })
                .unwrap()
        };
        assert_eq!(mismatch.nodes[field(b"type")], Value::Int(2));
        assert_eq!(
            mismatch.nodes[field(b"allowUnsubmitted")],
            Value::Bool(false)
        );
        let Value::List(ids) = &mismatch.nodes[field(b"data")] else {
            panic!("server IDs")
        };
        let advertised = ids
            .iter()
            .map(|&id| integer(&mismatch.nodes[id]).map(|v| v as u64))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(advertised, server_ids);
        let to_get = advertised
            .iter()
            .filter(|id| !client_ids.contains(id))
            .copied()
            .collect::<Vec<_>>();
        let to_delete = client_ids
            .iter()
            .filter(|id| !advertised.contains(id))
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(to_get, vec![missing]);
        assert_eq!(to_delete, vec![extra]);
        let selected_request = |id: u64| -> Result<ServiceRequest> {
            let mut graph = Graph {
                root: 0,
                nodes: vec![
                    Value::Bytes(b"GetFullFiles".to_vec()),
                    Value::Int(id as i64),
                    Value::List(vec![1]),
                    Value::Tuple(vec![2]),
                ],
            };
            let payload =
                build_service_request_payload(&graph, 0, 3, None, &[], Limits::default())?;
            graph.nodes.extend(payload.nodes);
            Ok(ServiceRequest::decode(
                &graph,
                payload.root,
                &[],
                Limits::default(),
            )?)
        };
        assert!(
            handler
                .call_reply(&auth.session, &selected_request(extra)?)
                .await
                .is_err()
        );
        let mut reply = handler
            .call_reply(&auth.session, &selected_request(to_get[0])?)
            .await?;
        let crate::service_registry::ReplyBody::Overlay { base, extra, root } = &reply.body else {
            panic!("real transfer overlay")
        };
        let transfer = decode(
            &crucysian_protocol::encode_legacy_overlay(
                base.graph(),
                extra,
                *root,
                Limits::default(),
            )?,
            Limits::default(),
        )?;
        let Value::Tuple(parts) = &transfer.nodes[transfer.root] else {
            panic!("full-file result")
        };
        assert_eq!(parts.len(), 5);
        assert_eq!(transfer.nodes[parts[2]], Value::Int(1));
        assert_eq!(transfer.nodes[parts[4]], Value::Bool(false));
        let Value::List(ends) = &transfer.nodes[parts[1]] else {
            panic!("completion list")
        };
        assert_eq!(ends.len(), 1);
        assert_eq!(integer(&transfer.nodes[ends[0]])?, missing as i64);
        let Value::Dict(changed) = &transfer.nodes[parts[0]] else {
            panic!("source fragments")
        };
        assert_eq!(changed.len(), 1);
        assert_eq!(integer(&transfer.nodes[changed[0].0])?, missing as i64);
        let Value::NewObj {
            list: actual_rows, ..
        } = &transfer.nodes[changed[0].1]
        else {
            panic!("native rowset")
        };
        let original = decode(
            &std::fs::read(client.join(format!("bulkdata/{missing}.cache2")))?,
            Limits::default(),
        )?;
        let Value::NewObj {
            list: expected_rows,
            ..
        } = &original.nodes[original.root]
        else {
            panic!("original rowset")
        };
        assert_eq!((actual_rows.len(), expected_rows.len()), (1, 1));
        let (actual_schema, actual_cells) =
            crucysian_protocol::dbrow_cells(&transfer, actual_rows[0])?;
        let (expected_schema, expected_cells) =
            crucysian_protocol::dbrow_cells(&original, expected_rows[0])?;
        assert_eq!(actual_cells, expected_cells);
        assert_eq!(actual_schema.len(), expected_schema.len());
        for (actual, expected) in actual_schema.iter().zip(&expected_schema) {
            assert_eq!(actual.db_type, expected.db_type);
            assert_eq!(
                resolve_bytes(&transfer, actual.name, &[])?,
                resolve_bytes(&original, expected.name, &[])?
            );
        }
        reply.commit.take().unwrap().commit();
        drop(reply);
        // Mirror the client's writable-only removal in memory. Installed
        // system extras are deliberately not certified by this synthetic case.
        client_ids.retain(|id| !to_delete.contains(id));
        client_ids.extend(to_get);
        client_ids.sort_unstable();
        assert_eq!(client_ids, server_ids);
        let retry = handler
            .call(
                &auth.session,
                &request(
                    "UpdateBulk",
                    vec![Value::Int(42), Value::None, Value::Int(3)],
                )?,
            )
            .await?;
        assert!(Arc::ptr_eq(&retry, &baseline.ok_reply));
        drop(status);
        drop(version);
        drop(handler);
        drop(auth);
        drop(host);
        drop(baseline);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || db.shutdown()).await??;
        Ok(())
    }

    #[test]
    #[ignore = "requires the locally installed client and private receipt"]
    fn installed_version_and_id_digest_match_private_receipt() -> Result<()> {
        use crucysian_domain::compatibility::EXPECTED_CACHE_FILENAMES;
        let client = std::env::var_os("CRUCYSIAN_TEST_CLIENT").context("missing client path")?;
        let bytes = std::fs::read(std::path::Path::new(&client).join("bulkdata/version"))?;
        ensure!(bytes.len() <= 65536, "version file exceeds test limit");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_slice(&std::fs::read(
            root.join("_local/research/bulk-sync-evidence.json"),
        )?)?;
        let expected = &receipt["snapshot"]["installed_system_bulk_version"];
        assert_eq!(
            base16ct::lower::encode_string(&Sha256::digest(&bytes)),
            expected["sha256"].as_str().unwrap()
        );
        assert_eq!(
            decode_version(&bytes)?,
            (
                expected["changeID"].as_i64().unwrap(),
                expected["branch"].as_i64().unwrap()
            )
        );
        let mut ids = EXPECTED_CACHE_FILENAMES
            .iter()
            .map(|name| name.trim_end_matches(".cache2").parse::<u64>())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.sort_unstable();
        assert_eq!(
            id_list_md5(&ids)?,
            receipt["snapshot"]["id_list_md5"].as_str().unwrap()
        );
        Ok(())
    }
}
