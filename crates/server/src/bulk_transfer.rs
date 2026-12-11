//! Bounded full-file transfer for one verified static publication.
//! Chunk sizes and expiry are local policy, not claims about historical servers.
use crate::{
    blocking_work::BlockingWork,
    bulk_publication::VerifiedBulkPublication,
    bulk_service::{BulkBaseline, ascii, integer, node},
    login::LoginSession,
    service_registry::{ReplyCommit, ServiceReply},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use crucysian_cache::native_bulk::NativeRowset;
use crucysian_protocol::{Limits, Value, rpc::ServiceRequest};
use rsa::rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// All bounds are project policy. The decode budget covers decoder-requested
/// capacities; the bounded source input, allocator overhead and SQLite's own
/// short-lived comparison buffers are additional transient memory.
#[derive(Clone, Copy)]
pub struct TransferLimits {
    pub decode_bytes: usize,
    pub cached_sources: usize,
    pub active_sets: usize,
    pub waiters: usize,
    pub expiry: Duration,
    pub fragment: Limits,
}
impl TransferLimits {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.decode_bytes > 0
                && self.cached_sources > 0
                && self.active_sets > 0
                && self.waiters > 0
                && !self.expiry.is_zero()
                && self.fragment.bytes >= 4096
                && self.fragment.nodes >= 64
                && self.fragment.depth > 0
                && self.fragment.container_items > 0
                && self.fragment.shared >= 32,
            "invalid full-file transfer limits"
        );
        Ok(())
    }
}
#[derive(Clone)]
struct Plan {
    id: u64,
    rows: usize,
    per_chunk: usize,
    chunks: usize,
}
struct CachedSource {
    rowset: NativeRowset,
    _reservation: OwnedSemaphorePermit,
    _claim: Arc<TransferClaim>,
    _baseline: Arc<BulkBaseline>,
}
type Loaded = std::result::Result<Arc<CachedSource>, Arc<str>>;
enum CacheValue {
    Loading(watch::Sender<Option<Loaded>>),
    Ready(Arc<CachedSource>),
    Pinned(Weak<CachedSource>),
}
struct Transfer {
    id: u64,
    plan: Vec<Plan>,
    chunks: usize,
    next: usize,
    pending: bool,
    expires: Instant,
}
struct TransferState {
    sets: HashMap<u64, Transfer>,
}

pub struct BulkTransfers {
    baseline: Arc<BulkBaseline>,
    proof: Arc<VerifiedBulkPublication>,
    plan: Vec<Plan>,
    limits: TransferLimits,
    work: BlockingWork,
    slots: Arc<Semaphore>,
    waiters: Arc<Semaphore>,
    cache: Arc<Mutex<HashMap<u64, CacheValue>>>,
    state: Arc<Mutex<TransferState>>,
    _claim: Arc<TransferClaim>,
    next_identity: AtomicU64,
    identity_secret: [u8; 32],
}
impl BulkTransfers {
    /// Blocking preflight. Prepare on the shared bounded worker before exposing
    /// the service. Each source is checked against a short SQLite snapshot and
    /// every candidate chunk is encoded, so the first reply can truthfully give
    /// the total chunk count. No SQLite transaction is retained by the service.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        work: BlockingWork,
        limits: TransferLimits,
    ) -> Result<Arc<Self>> {
        limits.validate()?;
        ensure!(
            !baseline.transfer_claim.swap(true, Ordering::AcqRel),
            "full-file transfer manager already exists for baseline"
        );
        let claim = Arc::new(TransferClaim(Arc::clone(&baseline.transfer_claim)));
        let proof = baseline.proof()?;
        let mut identity_secret = [0u8; 32];
        OsRng
            .try_fill_bytes(&mut identity_secret)
            .map_err(|_| anyhow!("transfer identity entropy failed"))?;
        let mut plan = Vec::with_capacity(baseline.sources().len());
        // Reserve room for the enclosing changes dictionary and RPC tuple.
        // The outer Macho frame is separately checked by the dispatcher.
        let mut rowset_budget = limits.fragment;
        rowset_budget.bytes -= 1024;
        rowset_budget.nodes -= 32;
        rowset_budget.shared -= 32;
        for source in baseline.sources() {
            let rowset = proof.load_verified_source(source.id, limits.decode_bytes)?;
            let rows = usize::try_from(source.rows)?;
            let mut per_chunk = 4096usize.min(limits.fragment.container_items).max(1);
            loop {
                let chunks = if rows == 0 {
                    1
                } else {
                    rows.div_ceil(per_chunk)
                };
                let mut fits = true;
                for index in 0..chunks {
                    let start = index * per_chunk;
                    let end = start.saturating_add(per_chunk).min(rows);
                    if rowset
                        .fragment(start..end, per_chunk)?
                        .encode(rowset_budget)
                        .is_err()
                    {
                        fits = false;
                        break;
                    }
                }
                if fits {
                    plan.push(Plan {
                        id: source.id,
                        rows,
                        per_chunk,
                        chunks,
                    });
                    break;
                }
                ensure!(
                    per_chunk > 1,
                    "bulk {} contains a row exceeding the fragment budget",
                    source.id
                );
                per_chunk /= 2;
            }
        }
        Ok(Arc::new(Self {
            baseline,
            proof,
            plan,
            limits,
            work,
            slots: Arc::new(Semaphore::new(limits.cached_sources)),
            waiters: Arc::new(Semaphore::new(limits.waiters)),
            cache: Arc::new(Mutex::new(HashMap::new())),
            state: Arc::new(Mutex::new(TransferState {
                sets: HashMap::new(),
            })),
            _claim: claim,
            next_identity: AtomicU64::new(1),
            identity_secret,
        }))
    }
    pub(crate) fn baseline(&self) -> &Arc<BulkBaseline> {
        &self.baseline
    }

    async fn source(&self, id: u64) -> Result<Arc<CachedSource>> {
        enum Step {
            Ready(Arc<CachedSource>),
            Wait(watch::Receiver<Option<Loaded>>),
            Load(watch::Sender<Option<Loaded>>, Option<OwnedSemaphorePermit>),
        }
        let step = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| anyhow!("source cache poisoned"))?;
            let existing = match cache.get(&id) {
                Some(CacheValue::Ready(rowset)) => Some(Step::Ready(Arc::clone(rowset))),
                Some(CacheValue::Pinned(rowset)) => rowset.upgrade().map(Step::Ready),
                Some(CacheValue::Loading(sender)) => Some(Step::Wait(sender.subscribe())),
                None => None,
            };
            match existing {
                Some(step) => step,
                None => {
                    cache.remove(&id);
                    let mut permit = Arc::clone(&self.slots).try_acquire_owned();
                    if permit.is_err() {
                        let evict = cache.iter().find_map(|(&key, value)| match value {
                            CacheValue::Ready(_) => Some(key),
                            _ => None,
                        });
                        if let Some(key) = evict {
                            if let Some(CacheValue::Ready(rowset)) = cache.remove(&key) {
                                cache.insert(key, CacheValue::Pinned(Arc::downgrade(&rowset)));
                            }
                            permit = Arc::clone(&self.slots).try_acquire_owned();
                        }
                    }
                    let (sender, _) = watch::channel(None);
                    cache.insert(id, CacheValue::Loading(sender.clone()));
                    Step::Load(sender, permit.ok())
                }
            }
        };
        match step {
            Step::Ready(value) => Ok(value),
            Step::Wait(mut receiver) => {
                let _waiter = Arc::clone(&self.waiters)
                    .try_acquire_owned()
                    .map_err(|_| anyhow!("too many source waiters"))?;
                loop {
                    if let Some(result) = receiver.borrow().clone() {
                        return result.map_err(|e| anyhow!("{e}"));
                    }
                    tokio::time::timeout(self.limits.expiry, receiver.changed())
                        .await
                        .map_err(|_| anyhow!("source preparation deadline"))??;
                }
            }
            Step::Load(sender, permit) => {
                let mut receiver = sender.subscribe();
                let cache = Arc::clone(&self.cache);
                let proof = Arc::clone(&self.proof);
                let claim = Arc::clone(&self._claim);
                let baseline = Arc::clone(&self.baseline);
                let budget = self.limits.decode_bytes;
                let work = self.work.clone();
                let deadline = Instant::now() + self.limits.expiry;
                let slots = Arc::clone(&self.slots);
                tokio::spawn(async move {
                    let mut loading = LoadingGuard {
                        cache: Arc::clone(&cache),
                        id,
                        sender: sender.clone(),
                        done: false,
                    };
                    let permit = match permit {
                        Some(permit) => Ok(permit),
                        None => tokio::time::timeout_at(
                            deadline.into(),
                            Arc::clone(&slots).acquire_owned(),
                        )
                        .await
                        .map_err(|_| "source capacity deadline")
                        .and_then(|result| result.map_err(|_| "source capacity closed")),
                    };
                    let permit = match permit {
                        Ok(permit) => permit,
                        Err(error) => {
                            if let Ok(mut cache) = cache.lock() {
                                cache.remove(&id);
                            }
                            sender.send_replace(Some(Err(Arc::from(error))));
                            loading.done = true;
                            return;
                        }
                    };
                    let job_inputs = Arc::new(Mutex::new(Some((proof, permit, claim, baseline))));
                    // Only a bounded number of source loads exist. Retry a
                    // saturated common gate asynchronously rather than failing
                    // all callers sharing this source or creating a work queue.
                    let result: Loaded = loop {
                        let inputs = Arc::clone(&job_inputs);
                        let job = work.submit(move || {
                            let (proof, permit, claim, baseline) = inputs
                                .lock()
                                .expect("source inputs")
                                .take()
                                .expect("one source job");
                            (
                                proof.load_verified_source(id, budget),
                                permit,
                                claim,
                                baseline,
                            )
                        });
                        match job {
                            Ok(job) => {
                                break match job.await {
                                    Ok((Ok(rowset), permit, claim, baseline)) => {
                                        Ok(Arc::new(CachedSource {
                                            rowset,
                                            _reservation: permit,
                                            _claim: claim,
                                            _baseline: baseline,
                                        }))
                                    }
                                    Ok((Err(e), _permit, _claim, _baseline)) => {
                                        Err(Arc::from(format!("source verification failed: {e}")))
                                    }
                                    Err(e) => Err(Arc::from(format!("source worker failed: {e}"))),
                                };
                            }
                            Err(crate::blocking_work::BlockingWorkError::Busy)
                                if Instant::now() < deadline =>
                            {
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                            Err(e) => {
                                break Err(Arc::from(format!("source worker unavailable: {e}")));
                            }
                        }
                    };
                    if let Ok(mut cache) = cache.lock() {
                        if let Ok(rowset) = &result {
                            // Do not strand already queued source loads by
                            // retaining the last permit in the resident cache.
                            let waiting = cache.iter().any(|(&key, value)| {
                                key != id && matches!(value, CacheValue::Loading(_))
                            });
                            let entry = if waiting {
                                CacheValue::Pinned(Arc::downgrade(rowset))
                            } else {
                                CacheValue::Ready(Arc::clone(rowset))
                            };
                            cache.insert(id, entry);
                        } else {
                            cache.remove(&id);
                        }
                    }
                    sender.send_replace(Some(result));
                    loading.done = true;
                });
                let _waiter = Arc::clone(&self.waiters)
                    .try_acquire_owned()
                    .map_err(|_| anyhow!("too many source waiters"))?;
                loop {
                    if let Some(result) = receiver.borrow().clone() {
                        return result.map_err(|e| anyhow!("{e}"));
                    }
                    tokio::time::timeout(self.limits.expiry, receiver.changed())
                        .await
                        .map_err(|_| anyhow!("source preparation deadline"))??;
                }
            }
        }
    }

    pub(crate) async fn call(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
        table: &[Vec<u8>],
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        let Value::Tuple(args) = node(graph, request.args())? else {
            bail!("invalid full-file arguments")
        };
        if let Some(id) = request.kwargs() {
            ensure!(
                matches!(node(graph,id)?,Value::Dict(v) if v.is_empty()),
                "unsupported full-file keywords"
            );
        }
        let method = ascii(graph, request.method(), table)?;
        let session_id = session.session_id();
        let new_id = if method == b"GetFullFiles" {
            let nonce = self
                .next_identity
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| anyhow!("transfer identity space exhausted"))?;
            let mut hash = Sha256::new();
            hash.update(self.identity_secret);
            hash.update(session_id.to_le_bytes());
            hash.update(nonce.to_le_bytes());
            let digest = hash.finalize();
            Some((u64::from_le_bytes(digest[..8].try_into().unwrap()) & i64::MAX as u64).max(1))
        } else {
            None
        };
        let (index, id, total, plan, commit) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow!("transfer state poisoned"))?;
            let now = Instant::now();
            state.sets.retain(|_, value| value.expires > now);
            if method == b"GetFullFiles" {
                ensure!(
                    args.len() == 1 && !state.sets.contains_key(&session_id),
                    "invalid or active full-file request"
                );
                ensure!(
                    state.sets.len() < self.limits.active_sets,
                    "too many full-file transfers"
                );
                let selected: Vec<Plan> = match node(graph, args[0])? {
                    Value::None => self.plan.clone(),
                    Value::List(ids) if !ids.is_empty() && ids.len() <= self.plan.len() => {
                        let mut selected = Vec::with_capacity(ids.len());
                        for &id in ids {
                            let number = u64::try_from(integer(node(graph, id)?)?)?;
                            ensure!(
                                !selected.iter().any(|p: &Plan| p.id == number),
                                "duplicate bulk ID"
                            );
                            selected.push(
                                self.plan
                                    .iter()
                                    .find(|p| p.id == number)
                                    .context("unknown bulk ID")?
                                    .clone(),
                            );
                        }
                        selected
                    }
                    _ => bail!("invalid requested bulk IDs"),
                };
                let chunks = selected
                    .iter()
                    .try_fold(0usize, |n, p| n.checked_add(p.chunks))
                    .context("too many chunks")?;
                ensure!(
                    chunks > 0 && chunks <= i32::MAX as usize,
                    "invalid chunk count"
                );
                let id = new_id.context("missing transfer identity")?;
                ensure!(
                    !state.sets.values().any(|s| s.id == id),
                    "transfer identity collision"
                );
                state.sets.insert(
                    session_id,
                    Transfer {
                        id,
                        plan: selected,
                        chunks,
                        next: 0,
                        pending: false,
                        expires: now + self.limits.expiry,
                    },
                );
            } else {
                ensure!(
                    method == b"GetFullFilesChunk" && args.len() == 2,
                    "invalid full-file method"
                );
                let id = u64::try_from(integer(node(graph, args[0])?)?)?;
                let index = usize::try_from(integer(node(graph, args[1])?)?)?;
                let set = state
                    .sets
                    .get(&session_id)
                    .context("unknown full-file transfer")?;
                ensure!(
                    set.id == id && index == set.next && index > 0,
                    "invalid chunk identity or sequence"
                );
            }
            let set = state
                .sets
                .get_mut(&session_id)
                .context("missing full-file transfer")?;
            ensure!(
                !set.pending && set.next < set.chunks,
                "full-file transfer already in progress"
            );
            let index = set.next;
            let mut offset = index;
            let plan = set
                .plan
                .iter()
                .find(|p| {
                    if offset < p.chunks {
                        true
                    } else {
                        offset -= p.chunks;
                        false
                    }
                })
                .context("invalid chunk plan")?
                .clone();
            set.pending = true;
            let token = Commit {
                state: Arc::clone(&self.state),
                session_id,
                id: set.id,
                index,
                expiry: self.limits.expiry,
                committed: false,
            };
            (offset, set.id, set.chunks, plan, token)
        };
        let source = self.source(plan.id).await?;
        let start = index * plan.per_chunk;
        let end = start.saturating_add(plan.per_chunk).min(plan.rows);
        let fragment = source.rowset.fragment(start..end, plan.per_chunk)?;
        let (base, mut extra, rowset) = fragment.into_overlay();
        let base_len = base.graph().nodes.len();
        let mut add = |value| {
            let id = base_len + extra.len();
            extra.push(value);
            id
        };
        let bulk_id = add(Value::Int(plan.id as i64));
        let changed = add(Value::Dict(vec![(bulk_id, rowset)]));
        let ends = add(Value::List(if end == plan.rows {
            vec![bulk_id]
        } else {
            vec![]
        }));
        let root = if commit.index == 0 {
            let count = add(Value::Int(total as i64));
            let set_id = add(Value::Int(id as i64));
            let allow = add(Value::Bool(false));
            add(Value::Tuple(vec![changed, ends, count, set_id, allow]))
        } else {
            add(Value::Tuple(vec![changed, ends]))
        };
        let hold: Arc<dyn Send + Sync> = source;
        Ok(ServiceReply::overlay(
            base,
            extra,
            root,
            hold,
            Box::new(commit),
        ))
    }
}
struct TransferClaim(Arc<AtomicBool>);
impl Drop for TransferClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
struct LoadingGuard {
    cache: Arc<Mutex<HashMap<u64, CacheValue>>>,
    id: u64,
    sender: watch::Sender<Option<Loaded>>,
    done: bool,
}
impl Drop for LoadingGuard {
    fn drop(&mut self) {
        if !self.done {
            if let Ok(mut cache) = self.cache.lock() {
                cache.remove(&self.id);
            }
            self.sender
                .send_replace(Some(Err(Arc::from("source preparation canceled"))));
        }
    }
}
struct Commit {
    state: Arc<Mutex<TransferState>>,
    session_id: u64,
    id: u64,
    index: usize,
    expiry: Duration,
    committed: bool,
}
impl ReplyCommit for Commit {
    fn commit(mut self: Box<Self>) {
        if let Ok(mut state) = self.state.lock()
            && let Some(set) = state.sets.get_mut(&self.session_id)
            && set.id == self.id
            && set.next == self.index
            && set.pending
        {
            set.pending = false;
            set.next += 1;
            set.expires = Instant::now() + self.expiry;
            if set.next == set.chunks {
                state.sets.remove(&self.session_id);
            }
        }
        self.committed = true;
    }
}
impl Drop for Commit {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut state) = self.state.lock()
            && state
                .sets
                .get(&self.session_id)
                .is_some_and(|s| s.id == self.id)
        {
            state.sets.remove(&self.session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "publish")]
    use crate::{
        account_service::{AccountLimits, AccountPolicy, AccountService},
        bulk_publication::tests::fixture_with_empty,
        gps::{AccountRequest, PasswordEvidence},
        login::{LoginHost, LoginRegistry},
        service_registry::ReplyBody,
        transport::HandshakeHost,
    };
    #[cfg(feature = "publish")]
    use crucysian_protocol::{
        Graph, decode, encode_legacy_overlay, rpc::build_service_request_payload,
    };
    #[cfg(feature = "publish")]
    use zeroize::Zeroizing;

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
    fn limits() -> TransferLimits {
        TransferLimits {
            decode_bytes: 4 * 1024 * 1024,
            cached_sources: 1,
            active_sets: 4,
            waiters: 8,
            expiry: Duration::from_secs(30),
            fragment: Limits::default(),
        }
    }
    #[cfg(feature = "publish")]
    fn request_one(id: u64) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"GetFullFiles".to_vec()),
                Value::Int(id as i64),
                Value::List(vec![1]),
                Value::Tuple(vec![2]),
            ],
        };
        let overlay = build_service_request_payload(&graph, 0, 3, None, &[], Limits::default())?;
        graph.nodes.extend(overlay.nodes);
        graph.root = overlay.root;
        Ok(ServiceRequest::decode(
            &graph,
            graph.root,
            &[],
            Limits::default(),
        )?)
    }
    #[cfg(feature = "publish")]
    fn wire(reply: &ServiceReply) -> Result<Graph> {
        let ReplyBody::Overlay { base, extra, root } = &reply.body else {
            bail!("expected overlay")
        };
        Ok(decode(
            &encode_legacy_overlay(base.graph(), extra, *root, Limits::default())?,
            Limits::default(),
        )?)
    }
    #[cfg(feature = "publish")]
    fn commit(mut reply: ServiceReply) {
        reply.commit.take().unwrap().commit();
    }

    #[cfg(feature = "publish")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "decodes the installed client's bulk data: minutes in a debug build"]
    async fn verified_chunks_are_owned_sequential_and_commit_after_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, client, _, _, proof) = fixture_with_empty(dir.path())?;
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof))?);
        let work = BlockingWork::new(2)?;
        let transfers = BulkTransfers::prepare(Arc::clone(&baseline), work.clone(), limits())?;
        assert!(BulkTransfers::prepare(Arc::clone(&baseline), work, limits()).is_err());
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
        let table: Arc<Vec<Vec<u8>>> = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(2, 1)?,
            Arc::clone(&table),
            None,
        );
        let service = Arc::new(
            crate::bulk_service::BulkService::new(
                Arc::clone(&baseline),
                table.as_ref().clone().into(),
                BlockingWork::new(1)?,
            )?
            .with_transfers(Arc::clone(&transfers))?,
        );
        let registration = service.registration(None, crucysian_domain::roles::ROLE_LOGIN, [7; 32]);
        assert_eq!(
            registration
                .methods
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "GetVersion",
                "GetAllBulkIDs",
                "UpdateBulk",
                "GetFullFiles",
                "GetFullFilesChunk"
            ]
        );
        drop(registration);
        let login = host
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
        let other = host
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
        let ids = [
            transfers.plan[0].id,
            transfers.plan[1].id,
            transfers.plan[2].id,
        ];
        let changed_path = client.join(format!("bulkdata/{}.cache2", ids[0]));
        let original = std::fs::read(&changed_path)?;
        std::fs::write(&changed_path, b"changed source")?;
        assert!(transfers.source(ids[0]).await.is_err());
        std::fs::write(changed_path, original)?;
        // The fixture contains one row per source; request the complete set to
        // exercise the first and subsequent wire shapes and ordered cursor.
        let first = transfers
            .call(
                &login.session,
                &request("GetFullFiles", vec![Value::None])?,
                &table,
            )
            .await?;
        let graph = wire(&first)?;
        let Value::Tuple(v) = &graph.nodes[graph.root] else {
            bail!("first chunk shape")
        };
        assert_eq!(v.len(), 5);
        assert_eq!(graph.nodes[v[2]], Value::Int(83));
        let set_id = integer(&graph.nodes[v[3]])?;
        assert!(matches!(&graph.nodes[v[0]], Value::Dict(entries) if entries.len()==1));
        assert!(
            transfers
                .call(
                    &login.session,
                    &request("GetFullFilesChunk", vec![Value::Int(set_id), Value::Int(1)])?,
                    &table
                )
                .await
                .is_err()
        );
        commit(first);
        assert!(
            transfers
                .call(
                    &other.session,
                    &request("GetFullFilesChunk", vec![Value::Int(set_id), Value::Int(1)])?,
                    &table
                )
                .await
                .is_err()
        );
        assert!(
            transfers
                .call(
                    &login.session,
                    &request("GetFullFilesChunk", vec![Value::Int(set_id), Value::Int(2)])?,
                    &table
                )
                .await
                .is_err()
        );
        let second = transfers
            .call(
                &login.session,
                &request("GetFullFilesChunk", vec![Value::Int(set_id), Value::Int(1)])?,
                &table,
            )
            .await?;
        let second_graph = wire(&second)?;
        assert!(matches!(&second_graph.nodes[second_graph.root],Value::Tuple(v) if v.len()==2));
        drop(second); // Failed or canceled write aborts the set, not its cursor.
        assert!(
            transfers
                .call(
                    &login.session,
                    &request("GetFullFilesChunk", vec![Value::Int(set_id), Value::Int(1)])?,
                    &table
                )
                .await
                .is_err()
        );
        let (a, b) = tokio::join!(transfers.source(ids[0]), transfers.source(ids[0]));
        let (a, b) = (a?, b?);
        assert!(Arc::ptr_eq(&a, &b));
        let mut queued = Box::pin(transfers.source(ids[1]));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut queued)
                .await
                .is_err()
        );
        let mut queued_third = Box::pin(transfers.source(ids[2]));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut queued_third)
                .await
                .is_err()
        );
        let same = transfers.source(ids[0]).await?;
        assert!(Arc::ptr_eq(&a, &same));
        drop(same);
        drop(a);
        drop(b);
        assert!(queued.await.is_ok());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), queued_third)
                .await?
                .is_ok()
        );
        let empty_id = transfers.plan.iter().find(|p| p.rows == 0).unwrap().id;
        let empty = transfers
            .call(&login.session, &request_one(empty_id)?, &table)
            .await?;
        let decoded = wire(&empty)?;
        let Value::Tuple(fields) = &decoded.nodes[decoded.root] else {
            bail!("empty response")
        };
        assert_eq!(decoded.nodes[fields[2]], Value::Int(1));
        let Value::Dict(changed) = &decoded.nodes[fields[0]] else {
            bail!("empty changes")
        };
        assert!(
            matches!(&decoded.nodes[changed[0].1], Value::NewObj {list, ..} if list.is_empty())
        );
        assert!(matches!(&decoded.nodes[fields[1]], Value::List(ids) if ids.len() == 1));
        commit(empty);
        drop(other);
        drop(login);
        drop(host);
        drop(transfers);
        drop(baseline);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || db.shutdown()).await??;
        Ok(())
    }

    #[cfg(feature = "publish")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "decodes the installed client's bulk data: minutes in a debug build"]
    async fn one_hundred_sessions_share_one_source_load() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, _, _, _, proof) = fixture_with_empty(dir.path())?;
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof))?);
        let mut bounds = limits();
        bounds.active_sets = 128;
        bounds.waiters = 128;
        let transfers =
            BulkTransfers::prepare(Arc::clone(&baseline), BlockingWork::new(2)?, bounds)?;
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
        let table: Arc<Vec<Vec<u8>>> = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(128, 1)?,
            Arc::clone(&table),
            None,
        );
        let mut sessions = Vec::new();
        for _ in 0..100 {
            sessions.push(
                host.authenticate(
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
                .unwrap()
                .session,
            );
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(100));
        let mut jobs = tokio::task::JoinSet::new();
        for session in sessions {
            let (transfers, table, barrier) = (
                Arc::clone(&transfers),
                Arc::clone(&table),
                Arc::clone(&barrier),
            );
            jobs.spawn(async move {
                let request = request("GetFullFiles", vec![Value::None])?;
                barrier.wait().await;
                let reply = transfers.call(&session, &request, &table).await?;
                let source = Arc::clone(reply._hold.as_ref().unwrap());
                commit(reply);
                Ok::<_, anyhow::Error>(source)
            });
        }
        let mut shared = None;
        while let Some(result) = jobs.join_next().await {
            let source = result??;
            if let Some(existing) = &shared {
                assert!(Arc::ptr_eq(existing, &source));
            } else {
                shared = Some(source);
            }
        }
        assert_eq!(transfers.state.lock().unwrap().sets.len(), 100);
        assert_eq!(transfers.cache.lock().unwrap().len(), 1);
        drop(shared);
        drop(host);
        drop(transfers);
        drop(baseline);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || db.shutdown()).await??;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires the local client and its verified published SQLite authority"]
    async fn installed_dataset_preplan_and_largest_fragment_benchmark() -> Result<()> {
        let client = std::env::var_os("CRUCYSIAN_TEST_CLIENT").context("missing client path")?;
        let database = std::env::var_os("CRUCYSIAN_TEST_DB").context("missing database path")?;
        let db = crucysian_storage::Storage::open(database, 2)?;
        let started = Instant::now();
        let profile = crate::bulk_publication::test_client_profile(&db)?;
        let proof = Arc::new(crate::bulk_publication::verify_native_bulk(
            &db,
            std::path::Path::new(&client),
            Arc::clone(&profile),
        )?);
        let verification_ms = started.elapsed().as_millis();
        let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
        let mut bounds = limits();
        bounds.decode_bytes = 256 * 1024 * 1024;
        bounds.fragment.bytes = 512 * 1024;
        let started = Instant::now();
        let transfers =
            BulkTransfers::prepare(Arc::clone(&baseline), BlockingWork::new(2)?, bounds)?;
        let plan_ms = started.elapsed().as_millis();
        let largest = transfers
            .plan
            .iter()
            .max_by_key(|p| p.rows)
            .unwrap()
            .clone();
        let source = transfers.source(largest.id).await?;
        let started = Instant::now();
        let fragment = source
            .rowset
            .fragment(0..largest.per_chunk.min(largest.rows), largest.per_chunk)?
            .encode(bounds.fragment)?;
        let fragment_ms = started.elapsed().as_micros();
        println!(
            "verified=83 generation={} manifest={} rows={} largest_id={} largest_rows={} chunks={} fragment_bytes={} verification_ms={} plan_ms={} first_fragment_us={}",
            baseline.generation(),
            baseline.manifest_sha256(),
            transfers.plan.iter().map(|p| p.rows).sum::<usize>(),
            largest.id,
            largest.rows,
            transfers.plan.iter().map(|p| p.chunks).sum::<usize>(),
            fragment.len(),
            verification_ms,
            plan_ms,
            fragment_ms
        );
        drop(fragment);
        drop(source);
        drop(transfers);
        drop(baseline);
        tokio::task::spawn_blocking(move || db.shutdown()).await??;
        Ok(())
    }
}
