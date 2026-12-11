//! Bounded `objectCaching.GetCachableObject` for explicitly prepared shared entries.
//!
//! Install a snapshot after constructing the service registry: the snapshot
//! retains no registry or handler reference and therefore cannot form an Arc cycle.
use crate::{
    blocking_work::BlockingWork,
    cache_objects::{
        CacheIdentity, CacheIndex, CacheIndexLimits, CacheResponse, PreparedCache,
        PublicationIdentity, RegistryIdentity, graph_heap_bytes,
    },
    login::LoginSession,
    service_registry::{HandlerFuture, PreparedServiceInfo, ServiceHandler},
};
use anyhow::{Result, anyhow, ensure};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest,
};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    None,
    Integer(i64),
    Ascii(Vec<u8>),
    Tuple(Vec<Key>),
}

/// A supported Python-2 hashable ID, independent of a graph's node numbering.
/// Non-ASCII strings and other hashable Python types are deliberately unsupported.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectId(Key);

fn integer(v: &Value) -> Result<i64> {
    match v {
        Value::Int(v) => Ok(*v),
        Value::Bool(v) => Ok(i64::from(*v)),
        Value::Long(bytes) if !bytes.is_empty() => {
            let negative = bytes.last().is_some_and(|b| b & 0x80 != 0);
            let pad = if negative { 0xff } else { 0 };
            ensure!(
                bytes.len() <= 8 || bytes[8..].iter().all(|b| *b == pad),
                "cache integer out of range"
            );
            let mut data = [pad; 8];
            let n = bytes.len().min(8);
            data[..n].copy_from_slice(&bytes[..n]);
            let value = i64::from_le_bytes(data);
            ensure!(
                (value < 0) == negative || value == 0 && !negative,
                "cache integer out of range"
            );
            Ok(value)
        }
        _ => Err(anyhow!("unsupported cache integer")),
    }
}

fn node(g: &Graph, id: NodeId) -> Result<&Value> {
    g.nodes
        .get(id)
        .ok_or_else(|| anyhow!("invalid cache graph node"))
}
impl ObjectId {
    pub fn from_graph(g: &Graph, id: NodeId, table: &[Vec<u8>], limits: Limits) -> Result<Self> {
        let limits = Limits {
            bytes: limits.bytes.min(8 * 1024 * 1024),
            nodes: limits.nodes.min(100_000),
            depth: limits.depth.min(128),
            container_items: limits.container_items.min(100_000),
            shared: limits.shared,
        };
        fn visit(
            g: &Graph,
            id: NodeId,
            table: &[Vec<u8>],
            limits: Limits,
            depth: usize,
            budget: &mut usize,
            bytes: &mut usize,
        ) -> Result<Key> {
            ensure!(
                depth <= limits.depth && *budget > 0,
                "cache ID exceeds limits"
            );
            *budget -= 1;
            Ok(match node(g, id)? {
                Value::None => Key::None,
                v @ (Value::Int(_) | Value::Long(_) | Value::Bool(_)) => Key::Integer(integer(v)?),
                Value::Bytes(_) | Value::StringTable(_) => {
                    let s = resolve_bytes(g, id, table)?;
                    ensure!(
                        s.len() <= *bytes && s.is_ascii(),
                        "unsupported cache ID string"
                    );
                    *bytes -= s.len();
                    Key::Ascii(s.to_vec())
                }
                Value::Unicode(s) => {
                    ensure!(
                        s.len() <= *bytes && s.is_ascii(),
                        "unsupported cache ID string"
                    );
                    *bytes -= s.len();
                    Key::Ascii(s.as_bytes().to_vec())
                }
                Value::Tuple(items) => {
                    ensure!(
                        items.len() <= limits.container_items && items.len() <= *budget,
                        "cache ID exceeds limits"
                    );
                    let mut result = Vec::with_capacity(items.len());
                    for &item in items {
                        result.push(visit(g, item, table, limits, depth + 1, budget, bytes)?);
                    }
                    Key::Tuple(result)
                }
                _ => return Err(anyhow!("unsupported cache ID type")),
            })
        }
        let mut budget = limits.nodes;
        let mut bytes = limits.bytes;
        Ok(Self(visit(
            g,
            id,
            table,
            limits,
            0,
            &mut budget,
            &mut bytes,
        )?))
    }
    fn stable_bytes(&self, max: usize) -> Result<Vec<u8>> {
        fn add(key: &Key, out: &mut Vec<u8>, max: usize) -> Result<()> {
            ensure!(out.len() < max, "cache key exceeds limit");
            match key {
                Key::None => out.push(0),
                Key::Integer(n) => {
                    out.push(1);
                    out.extend_from_slice(&n.to_le_bytes());
                }
                Key::Ascii(s) => {
                    ensure!(
                        s.len()
                            .checked_add(9)
                            .and_then(|n| out.len().checked_add(n))
                            .is_some_and(|n| n <= max),
                        "cache key exceeds limit"
                    );
                    out.push(2);
                    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
                    out.extend_from_slice(s);
                }
                Key::Tuple(v) => {
                    out.push(3);
                    out.extend_from_slice(&(v.len() as u64).to_le_bytes());
                    for k in v {
                        add(k, out, max)?;
                    }
                }
            }
            ensure!(out.len() <= max, "cache key exceeds limit");
            Ok(())
        }
        let mut out = Vec::new();
        add(&self.0, &mut out, max)?;
        Ok(out)
    }
    fn append(&self, graph: &mut Graph) -> NodeId {
        fn put(key: &Key, graph: &mut Graph) -> NodeId {
            let value = match key {
                Key::None => Value::None,
                Key::Integer(v) => Value::Int(*v),
                Key::Ascii(v) => Value::Bytes(v.clone()),
                Key::Tuple(v) => Value::Tuple(v.iter().map(|k| put(k, graph)).collect()),
            };
            let id = graph.nodes.len();
            graph.nodes.push(value);
            id
        }
        put(&self.0, graph)
    }
}

/// Host-supplied content and its real cache timestamp. Only shared entries are
/// supported; nonshared target entries have one-shot consumption semantics.
pub struct StaticObject {
    pub object_id: ObjectId,
    pub wallclock: i64,
    pub cache: PreparedCache,
}
struct Entry {
    time: i64,
    crc: i64,
    response: Arc<Graph>,
}
struct Snapshot {
    service_info: crate::service_registry::ServiceInfoStamp,
    entries: HashMap<ObjectId, Entry>,
}
// Charges retained response graphs and semantic IDs, in addition to the
// separate PreparedCache validation budget. Allocator metadata and hash-table
// implementation overhead are bounded by entry count but are not RSS.
#[derive(Default)]
struct SnapshotUsage {
    entries: usize,
    keys: usize,
    payloads: usize,
    nodes: usize,
    heap: usize,
}
impl SnapshotUsage {
    fn charge(
        &mut self,
        id: &ObjectId,
        graph: &Graph,
        payload: usize,
        limit: CacheIndexLimits,
    ) -> Result<()> {
        fn add(total: &mut usize, count: usize, width: usize) -> Result<()> {
            *total = total
                .checked_add(
                    count
                        .checked_mul(width)
                        .ok_or_else(|| anyhow!("cache budget overflow"))?,
                )
                .ok_or_else(|| anyhow!("cache budget overflow"))?;
            Ok(())
        }
        fn key_heap(key: &Key, total: &mut usize) -> Result<()> {
            match key {
                Key::Ascii(bytes) => add(total, bytes.capacity(), 1)?,
                Key::Tuple(items) => {
                    add(total, items.capacity(), std::mem::size_of::<Key>())?;
                    for item in items {
                        key_heap(item, total)?;
                    }
                }
                Key::None | Key::Integer(_) => {}
            }
            Ok(())
        }
        let key_bytes = id.stable_bytes(limit.key_bytes)?.len();
        add(&mut self.entries, 1, 1)?;
        add(&mut self.keys, key_bytes, 1)?;
        add(&mut self.payloads, payload, 1)?;
        add(&mut self.nodes, graph.nodes.len(), 1)?;
        // Include the Arc allocation, arena capacity, hash entry payload and
        // every variable-length allocation of our response-only graph shapes.
        add(&mut self.heap, 1, graph_heap_bytes(graph)?)?;
        // Four slots plus control bytes per entry cover small-table rounding;
        // allocator metadata and implementation-dependent RSS are separate.
        add(
            &mut self.heap,
            4,
            std::mem::size_of::<(ObjectId, Entry)>() + 16,
        )?;
        key_heap(&id.0, &mut self.heap)?;
        ensure!(
            self.entries <= limit.entries
                && self.keys <= limit.key_bytes
                && self.payloads <= limit.stored_bytes
                && self.nodes <= limit.graph_nodes
                && self.heap <= limit.decoded_bytes,
            "cache snapshot exceeds limits"
        );
        Ok(())
    }
}
#[derive(Clone)]
pub struct ObjectCacheService {
    node_id: i64,
    table: Arc<[Vec<u8>]>,
    limits: Limits,
    snapshot: Arc<OnceLock<Snapshot>>,
    work: BlockingWork,
}

impl ObjectCacheService {
    pub(crate) fn matches_service_info(&self, info: &PreparedServiceInfo) -> bool {
        self.snapshot
            .get()
            .is_some_and(|snapshot| snapshot.service_info == info.stamp())
    }
    pub fn new(
        node_id: i64,
        table: Arc<[Vec<u8>]>,
        limits: Limits,
        work: BlockingWork,
    ) -> Result<Self> {
        ensure!(node_id > 0, "invalid cache node");
        Ok(Self {
            node_id,
            table,
            limits,
            snapshot: Arc::new(OnceLock::new()),
            work,
        })
    }

    /// Install once after registry preparation and before exposing the listener.
    /// Budgets cover the combined retained service-info and static response
    /// graphs. `key_bytes` is an aggregate cap here. Static decoded preparation
    /// is separately charged by CacheIndex; caller-owned preparations, temporary
    /// graph/encoder allocations and allocator overhead are outside this budget.
    pub fn install(
        &self,
        info: &PreparedServiceInfo,
        registry: RegistryIdentity,
        static_items: Option<(PublicationIdentity, Vec<StaticObject>)>,
        budgets: CacheIndexLimits,
    ) -> Result<()> {
        ensure!(
            info.identity() == registry,
            "service registry identity mismatch"
        );
        ensure!(budgets.entries > 0, "cache entries exceed limit");
        ensure!(
            info.cache().stored_bytes().len() <= budgets.stored_bytes,
            "cache payload exceeds budget"
        );
        let response = info.response(self.limits)?;
        let envelope = CacheResponse::view(&response, response.root, &self.table)?;
        ensure!(
            integer(node(&response, envelope.node_id)?)? == self.node_id,
            "service cache node mismatch"
        );
        let id = ObjectId::from_graph(&response, envelope.object_id, &self.table, self.limits)?;
        let (time, crc) = version(&response, envelope.version)?;
        let mut usage = SnapshotUsage::default();
        usage.charge(&id, &response, info.cache().stored_bytes().len(), budgets)?;
        let mut entries = HashMap::new();
        entries.insert(
            id,
            Entry {
                time,
                crc,
                response: Arc::new(response),
            },
        );
        if let Some((publication, objects)) = static_items {
            ensure!(
                objects.len() < budgets.entries,
                "cache entries exceed limit"
            );
            let mut indexed = Vec::with_capacity(objects.len());
            for object in &objects {
                ensure!(
                    object.wallclock > 0
                        && object.cache.identity() == CacheIdentity::Static(publication),
                    "invalid static cache identity or timestamp"
                );
                let key = object.object_id.stable_bytes(budgets.key_bytes)?;
                indexed.push((key, object.cache.clone()));
            }
            CacheIndex::new_for_with_limits(CacheIdentity::Static(publication), indexed, budgets)?;
            for object in objects {
                let graph = make_response(
                    &object.object_id,
                    self.node_id,
                    object.wallclock,
                    &object.cache,
                    self.limits,
                )?;
                ensure!(
                    !entries.contains_key(&object.object_id),
                    "duplicate cache ID"
                );
                usage.charge(
                    &object.object_id,
                    &graph,
                    object.cache.stored_bytes().len(),
                    budgets,
                )?;
                let entry = Entry {
                    time: object.wallclock,
                    crc: i64::from(object.cache.crc()),
                    response: Arc::new(graph),
                };
                ensure!(
                    entries.insert(object.object_id, entry).is_none(),
                    "duplicate cache ID"
                );
            }
        }
        self.snapshot
            .set(Snapshot {
                service_info: info.stamp(),
                entries,
            })
            .map_err(|_| anyhow!("cache snapshot already installed"))
    }

    async fn dispatch(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let service = self.clone();
        let request = request.clone();
        self.work.submit(move || service.handle(&request))?.await?
    }

    fn handle(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        ensure!(
            resolve_bytes(graph, request.method(), &self.table)? == b"GetCachableObject",
            "unsupported cache method"
        );
        if let Some(k) = request.kwargs() {
            ensure!(
                matches!(node(graph, k)?, Value::Dict(v) if v.is_empty()),
                "cache keywords unsupported"
            );
        }
        let Value::Tuple(args) = node(graph, request.args())? else {
            return Err(anyhow!("invalid cache arguments"));
        };
        ensure!(args.len() == 4, "invalid cache argument count");
        ensure!(
            integer(node(graph, args[0])?)? == 1,
            "nonshared cache requests unsupported"
        );
        let id = ObjectId::from_graph(graph, args[1], &self.table, self.limits)?;
        let (requested_time, requested_crc) = version(graph, args[2])?;
        ensure!(
            integer(node(graph, args[3])?)? == self.node_id,
            "cache node mismatch"
        );
        let snapshot = self
            .snapshot
            .get()
            .ok_or_else(|| anyhow!("cache snapshot not installed"))?;
        let entry = snapshot
            .entries
            .get(&id)
            .ok_or_else(|| anyhow!("cache object unavailable"))?;
        ensure!(
            entry.crc == requested_crc || entry.time >= requested_time,
            "requested cache version unavailable"
        );
        Ok(Arc::clone(&entry.response))
    }
}

fn version(g: &Graph, id: NodeId) -> Result<(i64, i64)> {
    let Value::Tuple(v) = node(g, id)? else {
        return Err(anyhow!("invalid cache version"));
    };
    ensure!(v.len() == 2, "invalid cache version");
    Ok((integer(node(g, v[0])?)?, integer(node(g, v[1])?)?))
}
fn make_response(
    id: &ObjectId,
    node_id: i64,
    time: i64,
    cache: &PreparedCache,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let object_id = id.append(&mut g);
    let offset = g.nodes.len();
    let bytes = cache.stored_bytes();
    ensure!(bytes.len() <= limits.bytes, "cache payload exceeds limit");
    g.nodes.extend([
        Value::Int(time),
        Value::Int(i64::from(cache.crc())),
        Value::Tuple(vec![offset, offset + 1]),
        Value::None,
        Value::Int(node_id),
        Value::Bool(true),
        Value::Bytes(bytes.to_vec()),
        Value::Bool(cache.compressed()),
    ]);
    g.root = CacheResponse {
        version: offset + 2,
        object: offset + 3,
        node_id: offset + 4,
        shared: offset + 5,
        pickle: offset + 6,
        compressed: offset + 7,
        object_id,
    }
    .append(&mut g, limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}
impl ServiceHandler for ObjectCacheService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { self.dispatch(request).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_registry::{
        MethodRegistration, RegistryLimits, ServiceRegistration, ServiceRegistry,
    };
    use crucysian_domain::roles::ROLE_PLAYER;
    use crucysian_protocol::rpc::build_service_request_payload;

    fn setup() -> Result<(Arc<ObjectCacheService>, PreparedServiceInfo)> {
        let service = Arc::new(ObjectCacheService::new(
            42,
            Arc::from([]),
            Limits::default(),
            BlockingWork::new(1)?,
        )?);
        let registry = ServiceRegistry::new(
            1,
            vec![ServiceRegistration {
                name: "objectCaching".into(),
                route: None,
                methods: vec![MethodRegistration {
                    name: "GetCachableObject".into(),
                    roles: ROLE_PLAYER,
                    implementation_revision: [1; 32],
                    handler: service.clone(),
                }],
            }],
            RegistryLimits {
                services: 2,
                methods_per_service: 2,
                total_methods: 2,
                identifier_bytes: 64,
                route_bytes: 64,
            },
        )?;
        let info = registry.prepare_service_info(42, 100, Limits::default())?;
        service.install(&info, registry.identity(), None, budgets())?;
        Ok((service, info))
    }
    fn budgets() -> CacheIndexLimits {
        CacheIndexLimits {
            entries: 4,
            key_bytes: 1024,
            stored_bytes: 8192,
            graph_nodes: 1024,
            decoded_bytes: 65536,
        }
    }
    fn request(
        shared: Value,
        id: Value,
        time: i64,
        crc: i64,
        node_id: i64,
    ) -> Result<ServiceRequest> {
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"GetCachableObject".to_vec()),
                shared,
                id,
                Value::Int(time),
                Value::Int(crc),
                Value::Tuple(vec![3, 4]),
                Value::Int(node_id),
                Value::Tuple(vec![1, 2, 5, 6]),
            ],
        };
        let overlay = build_service_request_payload(&base, 0, 7, None, &[], Limits::default())?;
        let mut outer = base;
        outer.nodes.extend(overlay.nodes);
        outer.root = overlay.root;
        Ok(ServiceRequest::decode(
            &outer,
            outer.root,
            &[],
            Limits::default(),
        )?)
    }
    #[test]
    fn service_info_versions_and_misses() -> Result<()> {
        let (service, info) = setup()?;
        let crc = i64::from(info.cache().crc());
        let id = || Value::Bytes(b"machoNet.serviceInfo".to_vec());
        let found = service.handle(&request(Value::Int(1), id(), 101, crc, 42)?)?;
        let again = service.handle(&request(Value::Int(1), id(), 101, crc, 42)?)?;
        assert!(Arc::ptr_eq(&found, &again));
        let v = CacheResponse::view(&found, found.root, &[])?;
        assert_eq!(
            resolve_bytes(&found, v.pickle, &[])?,
            info.cache().stored_bytes().as_ref()
        );
        assert!(
            service
                .handle(&request(Value::Bool(true), id(), 99, crc + 1, 42)?)
                .is_ok()
        );
        assert!(
            service
                .handle(&request(Value::Bool(true), id(), 101, crc + 1, 42)?)
                .is_err()
        );
        assert!(
            service
                .handle(&request(
                    Value::Int(1),
                    Value::Bytes(b"missing".to_vec()),
                    100,
                    crc,
                    42
                )?)
                .is_err()
        );
        assert!(
            service
                .handle(&request(Value::Int(0), id(), 100, crc, 42)?)
                .is_err()
        );
        assert!(
            service
                .handle(&request(Value::Int(1), id(), 100, crc, 43)?)
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn semantic_ids_do_not_depend_on_node_numbers() -> Result<()> {
        let first = Graph {
            root: 2,
            nodes: vec![
                Value::Bytes(b"abc".to_vec()),
                Value::Int(3),
                Value::Tuple(vec![0, 1]),
            ],
        };
        let second = Graph {
            root: 0,
            nodes: vec![
                Value::Tuple(vec![2, 1]),
                Value::Long(vec![3, 0]),
                Value::Unicode("abc".into()),
            ],
        };
        assert_eq!(
            ObjectId::from_graph(&first, first.root, &[], Limits::default())?,
            ObjectId::from_graph(&second, second.root, &[], Limits::default())?
        );
        Ok(())
    }
    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_waits_for_a_busy_gate_and_reuses_prepared_response() -> Result<()> {
        use std::{sync::mpsc, time::Duration};
        use tokio::{sync::oneshot, time::timeout};
        let (service, info) = setup()?;
        let (started, ready) = oneshot::channel();
        let (release, held) = mpsc::channel();
        let main_thread = std::thread::current().id();
        let held_job = service.work.submit(move || {
            let _ = started.send(std::thread::current().id());
            let _ = held.recv();
        })?;
        assert_ne!(timeout(Duration::from_secs(5), ready).await??, main_thread);
        let request = request(
            Value::Int(1),
            Value::Bytes(b"machoNet.serviceInfo".to_vec()),
            100,
            i64::from(info.cache().crc()),
            42,
        )?;
        // A full gate puts the call in line: it waits for the held job, then runs.
        let waiting = service.dispatch(&request);
        tokio::pin!(waiting);
        assert!(timeout(Duration::from_millis(100), &mut waiting).await.is_err());
        release.send(())?;
        timeout(Duration::from_secs(5), held_job).await??;
        let from_worker = timeout(Duration::from_secs(5), waiting).await??;
        let prepared = service.handle(&request)?;
        assert!(Arc::ptr_eq(&from_worker, &prepared));
        Ok(())
    }
    #[test]
    fn service_info_is_charged_to_every_snapshot_budget() -> Result<()> {
        let (_, info) = setup()?;
        let service =
            ObjectCacheService::new(42, Arc::from([]), Limits::default(), BlockingWork::new(1)?)?;
        let mut b = budgets();
        b.entries = 0;
        assert!(service.install(&info, info.identity(), None, b).is_err());
        b = budgets();
        b.key_bytes = 0;
        assert!(service.install(&info, info.identity(), None, b).is_err());
        b = budgets();
        b.stored_bytes = 0;
        assert!(service.install(&info, info.identity(), None, b).is_err());
        b = budgets();
        b.graph_nodes = 0;
        assert!(service.install(&info, info.identity(), None, b).is_err());
        b = budgets();
        b.decoded_bytes = 0;
        assert!(service.install(&info, info.identity(), None, b).is_err());
        service.install(&info, info.identity(), None, budgets())?;
        Ok(())
    }
    #[test]
    fn static_publication_identity_and_duplicate_are_checked_before_install() -> Result<()> {
        let (_, info) = setup()?;
        let service =
            ObjectCacheService::new(42, Arc::from([]), Limits::default(), BlockingWork::new(1)?)?;
        let publication = PublicationIdentity {
            generation: 7,
            source_sha256: [3; 32],
        };
        let id_graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(b"static.data".to_vec())],
        };
        let id = ObjectId::from_graph(&id_graph, 0, &[], Limits::default())?;
        let value = Graph {
            root: 0,
            nodes: vec![Value::Int(77)],
        };
        let bytes = encode_legacy(&value, Limits::default())?;
        let cache =
            PreparedCache::prepare(publication, Arc::from(bytes), false, Limits::default())?;
        let entry = || StaticObject {
            object_id: id.clone(),
            wallclock: 200,
            cache: cache.clone(),
        };
        let mut one_entry = budgets();
        one_entry.entries = 1;
        assert!(
            service
                .install(
                    &info,
                    info.identity(),
                    Some((publication, vec![entry()])),
                    one_entry
                )
                .is_err()
        );
        let mut payload_budget = budgets();
        payload_budget.stored_bytes = info
            .cache()
            .stored_bytes()
            .len()
            .max(cache.stored_bytes().len());
        assert!(
            service
                .install(
                    &info,
                    info.identity(),
                    Some((publication, vec![entry()])),
                    payload_budget
                )
                .is_err()
        );
        let mut key_budget = budgets();
        key_budget.key_bytes = 9 + b"machoNet.serviceInfo".len();
        assert!(
            service
                .install(
                    &info,
                    info.identity(),
                    Some((publication, vec![entry()])),
                    key_budget
                )
                .is_err()
        );
        assert!(
            service
                .install(
                    &info,
                    info.identity(),
                    Some((publication, vec![entry(), entry()])),
                    budgets()
                )
                .is_err()
        );
        let wrong = PublicationIdentity {
            generation: 8,
            source_sha256: [3; 32],
        };
        assert!(
            service
                .install(
                    &info,
                    info.identity(),
                    Some((wrong, vec![entry()])),
                    budgets()
                )
                .is_err()
        );
        service.install(
            &info,
            info.identity(),
            Some((publication, vec![entry()])),
            budgets(),
        )?;
        let response = service.handle(&request(
            Value::Int(1),
            Value::Unicode("static.data".into()),
            200,
            i64::from(cache.crc()),
            42,
        )?)?;
        let view = CacheResponse::view(&response, response.root, &[])?;
        assert_eq!(
            resolve_bytes(&response, view.pickle, &[])?,
            cache.stored_bytes().as_ref()
        );
        assert!(
            service
                .install(&info, info.identity(), None, budgets())
                .is_err()
        );
        Ok(())
    }
}
