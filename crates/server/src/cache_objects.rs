//! Source-derived cached-object primitives, not a startup service implementation.
//!
//! The target client's cached-object classes define these state tuples. Their
//! Python 2 legacy-instance wire compatibility remains provisional; no class is
//! imported or executed. Callers supply real IDs, versions and publication
//! identity. Preparing bytes performs blocking work and belongs off the tick.
use crucysian_protocol::{
    Error, Graph, Limits, NodeId, Result, Value, decode, resolve_bytes, unpack_macho,
};
use std::{collections::HashMap, sync::Arc};

/// Identity of the already-verified static publication selected by the caller.
/// The hash is an identity supplied by the authority, not verified by this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationIdentity {
    pub generation: u64,
    pub source_sha256: [u8; 32],
}

/// A service registry is not a SQLite static-data publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryIdentity {
    pub epoch: u64,
    pub sha256: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheIdentity {
    Static(PublicationIdentity),
    ServiceRegistry(RegistryIdentity),
}
impl CacheIdentity {
    fn valid(self) -> bool {
        match self {
            Self::Static(value) => value.generation != 0,
            Self::ServiceRegistry(value) => value.epoch != 0,
        }
    }
    pub fn static_publication(self) -> Option<PublicationIdentity> {
        match self {
            Self::Static(value) => Some(value),
            Self::ServiceRegistry(_) => None,
        }
    }
}

/// An immutable validated Blue marshal stream and its decoded inert graph.
/// `stored_bytes` are exactly those used to calculate the version CRC.
#[derive(Debug, Clone)]
pub struct PreparedCache {
    identity: CacheIdentity,
    stored_bytes: Arc<[u8]>,
    decoded: Arc<Graph>,
    decoded_heap_bytes: usize,
    compressed: bool,
    crc: u16,
}

// Charge the arena and every owned variable-length allocation. Allocator
// bookkeeping and OS working set are implementation-dependent; entry and
// node count limits bound that separate overhead.
pub(crate) fn graph_heap_bytes(graph: &Graph) -> Result<usize> {
    fn add(total: &mut usize, count: usize, width: usize) -> Result<()> {
        let bytes = count
            .checked_mul(width)
            .ok_or(Error::Limit("decoded heap bytes"))?;
        *total = total
            .checked_add(bytes)
            .ok_or(Error::Limit("decoded heap bytes"))?;
        Ok(())
    }
    let mut total = std::mem::size_of::<Graph>() + 2 * std::mem::size_of::<usize>();
    add(
        &mut total,
        graph.nodes.capacity(),
        std::mem::size_of::<Value>(),
    )?;
    for value in &graph.nodes {
        match value {
            Value::Bytes(v) | Value::Long(v) | Value::Global(v) | Value::Stream(v) => {
                add(&mut total, v.capacity(), 1)?
            }
            Value::Unicode(v) => add(&mut total, v.capacity(), 1)?,
            Value::UnicodeUnits(v) => add(&mut total, v.capacity(), std::mem::size_of::<u16>())?,
            Value::Tuple(v) | Value::List(v) => {
                add(&mut total, v.capacity(), std::mem::size_of::<NodeId>())?
            }
            Value::Dict(v) => add(
                &mut total,
                v.capacity(),
                std::mem::size_of::<(NodeId, NodeId)>(),
            )?,
            Value::Reduce { list, dict, .. } | Value::NewObj { list, dict, .. } => {
                add(&mut total, list.capacity(), std::mem::size_of::<NodeId>())?;
                add(
                    &mut total,
                    dict.capacity(),
                    std::mem::size_of::<(NodeId, NodeId)>(),
                )?;
            }
            Value::DbRow {
                packed, objects, ..
            } => {
                add(&mut total, packed.capacity(), 1)?;
                add(
                    &mut total,
                    objects.capacity(),
                    std::mem::size_of::<NodeId>(),
                )?;
            }
            Value::None
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::StringTable(_)
            | Value::Instance { .. }
            | Value::Callback { .. } => {}
        }
    }
    Ok(total)
}

/// Python 2 `binascii.crc_hqx` compatible CRC-CCITT, using the low 16 bits of
/// the caller's integer seed. The target seed is `macho.version + 170472`.
pub fn crc_hqx(bytes: &[u8], seed: u32) -> u16 {
    let mut crc = seed as u16;
    for &byte in bytes {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

impl PreparedCache {
    pub fn identity(&self) -> CacheIdentity {
        self.identity
    }
    pub fn publication(&self) -> Option<PublicationIdentity> {
        self.identity.static_publication()
    }
    pub fn stored_bytes(&self) -> Arc<[u8]> {
        Arc::clone(&self.stored_bytes)
    }
    pub fn graph(&self) -> &Graph {
        &self.decoded
    }
    pub fn decoded_heap_bytes(&self) -> usize {
        self.decoded_heap_bytes
    }
    pub fn compressed(&self) -> bool {
        self.compressed
    }
    pub fn crc(&self) -> u16 {
        self.crc
    }
    /// Validate supplied bytes once. Compression is explicit: this method never
    /// decides whether to compress or invents a cache version or object ID.
    pub fn prepare(
        publication: PublicationIdentity,
        stored_bytes: Arc<[u8]>,
        compressed: bool,
        limits: Limits,
    ) -> Result<Self> {
        Self::prepare_for(
            CacheIdentity::Static(publication),
            stored_bytes,
            compressed,
            limits,
        )
    }
    pub fn prepare_for(
        identity: CacheIdentity,
        stored_bytes: Arc<[u8]>,
        compressed: bool,
        limits: Limits,
    ) -> Result<Self> {
        if !identity.valid() {
            return Err(Error::Invalid("invalid cache identity"));
        }
        if stored_bytes.len() > limits.bytes {
            return Err(Error::Limit("cache bytes"));
        }
        let is_raw = matches!(stored_bytes.first(), Some(0x7d | 0x7e));
        if compressed == is_raw {
            return Err(Error::Invalid(
                "cache compression flag does not match bytes",
            ));
        }
        let raw = unpack_macho(&stored_bytes, limits.bytes)?;
        let decoded = decode(&raw, limits)?;
        let decoded_heap_bytes = graph_heap_bytes(&decoded)?;
        let decoded = Arc::new(decoded);
        let crc = crc_hqx(&stored_bytes, 320 + 170472);
        Ok(Self {
            identity,
            stored_bytes,
            decoded,
            decoded_heap_bytes,
            compressed,
            crc,
        })
    }
}

/// Immutable, bounded identity-local lookup. The caller supplies a stable
/// bounded key with equality matching its real object-ID semantics; graph-local
/// node indices must not be used as cross-graph identities. Decoded arena and
/// owned collection capacities are charged separately from stored bytes.
/// Preparing entries before index construction can itself use memory; callers
/// must enforce budgets during preparation as well. This type does not define
/// or guess a target object-ID encoding.
#[derive(Debug)]
pub struct CacheIndex {
    identity: CacheIdentity,
    entries: HashMap<Box<[u8]>, PreparedCache>,
}
/// Independent aggregate caps. `decoded_bytes` charges owned graph arena and
/// variable-length allocation capacities, not operating-system RSS.
#[derive(Debug, Clone, Copy)]
pub struct CacheIndexLimits {
    pub entries: usize,
    pub key_bytes: usize,
    pub stored_bytes: usize,
    pub graph_nodes: usize,
    pub decoded_bytes: usize,
}
impl CacheIndex {
    pub fn identity(&self) -> CacheIdentity {
        self.identity
    }
    pub fn publication(&self) -> Option<PublicationIdentity> {
        self.identity.static_publication()
    }
    pub fn new(
        publication: PublicationIdentity,
        items: impl IntoIterator<Item = (Vec<u8>, PreparedCache)>,
        max_entries: usize,
        max_key_bytes: usize,
        max_stored_bytes: usize,
        max_graph_nodes: usize,
    ) -> Result<Self> {
        Self::new_for(
            CacheIdentity::Static(publication),
            items,
            max_entries,
            max_key_bytes,
            max_stored_bytes,
            max_graph_nodes,
        )
    }
    pub fn new_for(
        identity: CacheIdentity,
        items: impl IntoIterator<Item = (Vec<u8>, PreparedCache)>,
        max_entries: usize,
        max_key_bytes: usize,
        max_stored_bytes: usize,
        max_graph_nodes: usize,
    ) -> Result<Self> {
        // Backward-compatible callers receive a finite conservative default;
        // callers with a measured workload should supply an explicit budget.
        let decoded_bytes = max_stored_bytes
            .checked_mul(16)
            .and_then(|v| {
                max_graph_nodes
                    .checked_mul(256)
                    .and_then(|n| v.checked_add(n))
            })
            .and_then(|v| max_entries.checked_mul(256).and_then(|n| v.checked_add(n)))
            .ok_or(Error::Limit("decoded heap bytes"))?;
        Self::new_for_with_limits(
            identity,
            items,
            CacheIndexLimits {
                entries: max_entries,
                key_bytes: max_key_bytes,
                stored_bytes: max_stored_bytes,
                graph_nodes: max_graph_nodes,
                decoded_bytes,
            },
        )
    }
    pub fn new_for_with_limits(
        identity: CacheIdentity,
        items: impl IntoIterator<Item = (Vec<u8>, PreparedCache)>,
        limits: CacheIndexLimits,
    ) -> Result<Self> {
        if !identity.valid() {
            return Err(Error::Invalid("invalid cache identity"));
        }
        let mut entries = HashMap::new();
        let mut bytes = 0usize;
        let mut nodes = 0usize;
        let mut decoded_bytes = 0usize;
        for (key, cache) in items {
            if cache.identity != identity {
                return Err(Error::Invalid("mixed cache identities"));
            }
            if entries.len() >= limits.entries {
                return Err(Error::Limit("cache entries"));
            }
            if key.len() > limits.key_bytes {
                return Err(Error::Limit("cache key bytes"));
            }
            bytes = bytes
                .checked_add(cache.stored_bytes.len())
                .ok_or(Error::Limit("cache bytes"))?;
            nodes = nodes
                .checked_add(cache.decoded.nodes.len())
                .ok_or(Error::Limit("cache graph nodes"))?;
            decoded_bytes = decoded_bytes
                .checked_add(cache.decoded_heap_bytes)
                .ok_or(Error::Limit("decoded heap bytes"))?;
            if bytes > limits.stored_bytes {
                return Err(Error::Limit("cache bytes"));
            }
            if nodes > limits.graph_nodes {
                return Err(Error::Limit("cache graph nodes"));
            }
            if decoded_bytes > limits.decoded_bytes {
                return Err(Error::Limit("decoded heap bytes"));
            }
            if entries.insert(key.into_boxed_slice(), cache).is_some() {
                return Err(Error::Invalid("duplicate cache key"));
            }
        }
        Ok(Self { identity, entries })
    }
    pub fn get(&self, key: &[u8]) -> Option<&PreparedCache> {
        self.entries.get(key)
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Fourth field is absent for a shared reference, present (and false) otherwise.
/// Present fields are node IDs in the caller's graph; the object ID and version
/// remain opaque and are never converted or narrowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheReference {
    pub object_id: NodeId,
    pub node_id: NodeId,
    pub version: NodeId,
    pub nonshared: Option<NodeId>,
}

/// Seven exact state fields of `objectCaching.CachedObject`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheResponse {
    pub version: NodeId,
    pub object: NodeId,
    pub node_id: NodeId,
    pub shared: NodeId,
    pub pickle: NodeId,
    pub compressed: NodeId,
    pub object_id: NodeId,
}

fn value(graph: &Graph, id: NodeId) -> Result<&Value> {
    graph
        .nodes
        .get(id)
        .ok_or(Error::Invalid("invalid cache graph node"))
}
fn state<'a>(
    graph: &'a Graph,
    id: NodeId,
    table: &'a [Vec<u8>],
    expected: &[u8],
) -> Result<&'a [NodeId]> {
    let Value::Instance { class, state } = value(graph, id)? else {
        return Err(Error::Invalid("expected cache instance"));
    };
    if resolve_bytes(graph, *class, table)? != expected {
        return Err(Error::Invalid("unknown cache class"));
    }
    match value(graph, *state)? {
        Value::Tuple(items) => Ok(items),
        _ => Err(Error::Invalid("cache state is not tuple")),
    }
}
fn version(graph: &Graph, id: NodeId) -> Result<()> {
    match value(graph, id)? {
        Value::Tuple(items) if items.len() == 2 => {
            for &item in items {
                value(graph, item)?;
            }
            Ok(())
        }
        _ => Err(Error::Invalid("cache version is not a pair")),
    }
}
fn flag(graph: &Graph, id: NodeId) -> Result<bool> {
    match value(graph, id)? {
        Value::Bool(b) => Ok(*b),
        Value::Int(0) | Value::None => Ok(false),
        Value::Int(1) => Ok(true),
        _ => Err(Error::Invalid("unsupported cache boolean")),
    }
}
fn validate_node_id(graph: &Graph, id: NodeId) -> Result<()> {
    match value(graph, id)? {
        Value::None | Value::Int(_) | Value::Long(_) => Ok(()),
        _ => Err(Error::Invalid("invalid cache node ID")),
    }
}

impl CacheReference {
    pub fn view(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<Self> {
        let v = state(graph, id, table, b"util.CachedObject")?;
        if !(3..=4).contains(&v.len()) {
            return Err(Error::Invalid("invalid cache reference arity"));
        }
        let result = Self {
            object_id: v[0],
            node_id: v[1],
            version: v[2],
            nonshared: v.get(3).copied(),
        };
        result.validate(graph)?;
        Ok(result)
    }
    fn validate(self, graph: &Graph) -> Result<()> {
        value(graph, self.object_id)?;
        validate_node_id(graph, self.node_id)?;
        version(graph, self.version)?;
        if let Some(shared) = self.nonshared
            && flag(graph, shared)?
        {
            return Err(Error::Invalid("shared reference must omit fourth field"));
        }
        Ok(())
    }
    /// Append only the instance envelope; original value node IDs stay unchanged.
    pub fn append(self, graph: &mut Graph, limits: Limits) -> Result<NodeId> {
        self.validate(graph)?;
        let mut items = vec![self.object_id, self.node_id, self.version];
        items.extend(self.nonshared);
        append_instance(graph, b"util.CachedObject", items, limits)
    }
}

impl CacheResponse {
    pub fn view(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<Self> {
        let v = state(graph, id, table, b"objectCaching.CachedObject")?;
        if v.len() != 7 {
            return Err(Error::Invalid("invalid cache response arity"));
        }
        let result = Self {
            version: v[0],
            object: v[1],
            node_id: v[2],
            shared: v[3],
            pickle: v[4],
            compressed: v[5],
            object_id: v[6],
        };
        result.validate(graph)?;
        Ok(result)
    }
    fn validate(self, graph: &Graph) -> Result<()> {
        version(graph, self.version)?;
        validate_node_id(graph, self.node_id)?;
        flag(graph, self.shared)?;
        let compressed = flag(graph, self.compressed)?;
        value(graph, self.object_id)?;
        match (value(graph, self.object)?, value(graph, self.pickle)?) {
            (Value::None, Value::Bytes(_)) => Ok(()),
            (object, Value::None) if !matches!(object, Value::None) && !compressed => Ok(()),
            _ => Err(Error::Invalid("invalid cached-object contents")),
        }
    }
    pub fn append(self, graph: &mut Graph, limits: Limits) -> Result<NodeId> {
        self.validate(graph)?;
        append_instance(
            graph,
            b"objectCaching.CachedObject",
            vec![
                self.version,
                self.object,
                self.node_id,
                self.shared,
                self.pickle,
                self.compressed,
                self.object_id,
            ],
            limits,
        )
    }
}
fn append_instance(
    graph: &mut Graph,
    guid: &[u8],
    state: Vec<NodeId>,
    limits: Limits,
) -> Result<NodeId> {
    if state.len() > limits.container_items {
        return Err(Error::Limit("container items"));
    }
    if guid.len() > limits.bytes {
        return Err(Error::Limit("bytes"));
    }
    if graph
        .nodes
        .len()
        .checked_add(3)
        .is_none_or(|n| n > limits.nodes)
    {
        return Err(Error::Limit("nodes"));
    }
    let class = graph.nodes.len();
    graph.nodes.push(Value::Bytes(guid.to_vec()));
    let state_id = graph.nodes.len();
    graph.nodes.push(Value::Tuple(state));
    let id = graph.nodes.len();
    graph.nodes.push(Value::Instance {
        class,
        state: state_id,
    });
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_rejects_aggregate_decoded_payloads_and_collection_capacity() -> Result<()> {
        // Independently generated zlib of a 100,000-byte marshal string.
        let hex = "78daedc131010020080030c860228b719ac3a6600c8f6d15cfea7b3236000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f0ad01ab8d3725";
        let compressed: Vec<u8> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| u8::from_str_radix(std::str::from_utf8(v).unwrap(), 16).unwrap())
            .collect();
        let identity = PublicationIdentity {
            generation: 1,
            source_sha256: [3; 32],
        };
        let cache =
            PreparedCache::prepare(identity, Arc::from(compressed), true, Limits::default())?;
        assert!(cache.stored_bytes().len() < 200);
        assert!(cache.decoded_heap_bytes() >= 100_000);
        let one = cache.decoded_heap_bytes();
        let limits = CacheIndexLimits {
            entries: 2,
            key_bytes: 8,
            stored_bytes: 1000,
            graph_nodes: 2,
            decoded_bytes: one,
        };
        assert!(
            CacheIndex::new_for_with_limits(
                CacheIdentity::Static(identity),
                vec![(b"a".to_vec(), cache.clone())],
                limits
            )
            .is_ok()
        );
        assert!(matches!(
            CacheIndex::new_for_with_limits(
                CacheIdentity::Static(identity),
                vec![(b"a".to_vec(), cache.clone()), (b"b".to_vec(), cache)],
                limits
            ),
            Err(Error::Limit("decoded heap bytes"))
        ));
        // Two nodes can still hold a large array of repeated references.
        let graph = Graph {
            root: 1,
            nodes: vec![Value::Bytes(b"x".to_vec()), Value::List(vec![0; 10_000])],
        };
        let bytes = crucysian_protocol::encode_legacy(&graph, Limits::default())?;
        let cache = PreparedCache::prepare(identity, Arc::from(bytes), false, Limits::default())?;
        assert_eq!(cache.graph().nodes.len(), 2);
        assert!(cache.decoded_heap_bytes() >= 10_000 * std::mem::size_of::<NodeId>());
        let limits = CacheIndexLimits {
            entries: 1,
            key_bytes: 8,
            stored_bytes: 1024 * 1024,
            graph_nodes: 2,
            decoded_bytes: 40_000,
        };
        assert!(matches!(
            CacheIndex::new_for_with_limits(
                CacheIdentity::Static(identity),
                vec![(b"a".to_vec(), cache)],
                limits
            ),
            Err(Error::Limit("decoded heap bytes"))
        ));
        Ok(())
    }

    // These outputs were independently obtained from Python binascii.crc_hqx.
    #[test]
    fn crc_matches_python_vectors_and_truncates_seed() {
        assert_eq!(crc_hqx(b"", 170792), 0x9b28);
        assert_eq!(crc_hqx(b"123456789", 170792), 0xbc86);
        assert_eq!(crc_hqx(&(0..32).collect::<Vec<u8>>(), 170792), 0xa790);
        assert_eq!(crc_hqx(b"Crucysian", 170792), 0x7096);
        assert_eq!(crc_hqx(b"123456789", 39720), 0xbc86);
    }

    // Independent reader grammar: instance=23, byte string=19, tuple=20,
    // signed byte=6, None=1; not generated by the implementation under test.
    fn bs(s: &[u8]) -> Vec<u8> {
        let mut v = vec![19, s.len() as u8];
        v.extend_from_slice(s);
        v
    }
    fn tup(items: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![20, items.len() as u8];
        for i in items {
            v.extend_from_slice(i);
        }
        v
    }
    fn fixture(guid: &[u8], fields: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0x7d, 1, 23];
        v.extend(bs(guid));
        v.extend(tup(fields));
        v
    }
    fn number(n: u8) -> Vec<u8> {
        vec![6, n]
    }
    fn cache_version() -> Vec<u8> {
        tup(&[number(11), number(12)])
    }
    #[test]
    fn independently_constructed_reference_fixtures_preserve_fields() -> Result<()> {
        for tail in [vec![], vec![number(0)]] {
            let mut fields = vec![bs(b"machoNet.serviceInfo"), number(7), cache_version()];
            fields.extend(tail);
            let graph = decode(&fixture(b"util.CachedObject", &fields), Limits::default())?;
            let reference = CacheReference::view(&graph, graph.root, &[])?;
            assert_eq!(graph.nodes[reference.node_id], Value::Int(7));
            assert_eq!(reference.nonshared.is_some(), fields.len() == 4);
            assert!(matches!(graph.nodes[reference.version], Value::Tuple(_)));
        }
        let graph = decode(
            &fixture(
                b"util.CachedObject",
                &[bs(b"id"), number(7), cache_version(), number(1)],
            ),
            Limits::default(),
        )?;
        assert!(CacheReference::view(&graph, graph.root, &[]).is_err());
        Ok(())
    }
    #[test]
    fn independently_constructed_response_checks_content_and_shape() -> Result<()> {
        let fields = vec![
            cache_version(),
            vec![1],
            number(7),
            number(1),
            bs(&[0x7d, 1, 6, 42]),
            number(0),
            bs(b"id"),
        ];
        let graph = decode(
            &fixture(b"objectCaching.CachedObject", &fields),
            Limits::default(),
        )?;
        let response = CacheResponse::view(&graph, graph.root, &[])?;
        assert_eq!(graph.nodes[response.object], Value::None);
        assert_eq!(
            graph.nodes[response.pickle],
            Value::Bytes(vec![0x7d, 1, 6, 42])
        );
        let wrong = decode(
            &fixture(b"objectCaching.CachedObject", &fields[..6]),
            Limits::default(),
        )?;
        assert!(CacheResponse::view(&wrong, wrong.root, &[]).is_err());
        let mut both = fields;
        both[1] = number(3);
        let malformed = decode(
            &fixture(b"objectCaching.CachedObject", &both),
            Limits::default(),
        )?;
        assert!(CacheResponse::view(&malformed, malformed.root, &[]).is_err());
        Ok(())
    }
    #[test]
    fn prepared_payload_and_index_are_bounded_and_publication_pinned() -> Result<()> {
        let publication = PublicationIdentity {
            generation: 1,
            source_sha256: [7; 32],
        };
        // zlib.compress([0x7d,1,6,42], 1), generated independently in Python.
        let raw: Arc<[u8]> = Arc::from([0x7d, 1, 6, 42]);
        let zlib: Arc<[u8]> = Arc::from([
            0x78, 0x01, 0xab, 0x65, 0x64, 0xd3, 0x02, 0x00, 0x02, 0x31, 0x00, 0xaf,
        ]);
        let a = PreparedCache::prepare(publication, raw.clone(), false, Limits::default())?;
        let b = PreparedCache::prepare(publication, zlib.clone(), true, Limits::default())?;
        assert_eq!(a.crc, 0x94aa);
        assert_eq!(b.crc, 0xaeb6);
        assert_eq!(a.decoded.nodes[a.decoded.root], Value::Int(42));
        assert_eq!(b.decoded.nodes[b.decoded.root], Value::Int(42));
        assert!(PreparedCache::prepare(publication, raw.clone(), true, Limits::default()).is_err());
        assert!(PreparedCache::prepare(publication, zlib, false, Limits::default()).is_err());
        assert!(
            PreparedCache::prepare(
                publication,
                raw,
                false,
                Limits {
                    bytes: 3,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        let index = CacheIndex::new(
            publication,
            vec![(b"a".to_vec(), a.clone()), (b"b".to_vec(), b.clone())],
            2,
            16,
            32,
            2,
        )?;
        assert_eq!(index.get(b"a").unwrap().crc(), 0x94aa);
        assert!(index.get(b"missing").is_none());
        assert!(
            CacheIndex::new(
                publication,
                vec![(b"a".to_vec(), a.clone()), (b"a".to_vec(), a.clone())],
                2,
                16,
                32,
                2
            )
            .is_err()
        );
        assert!(
            CacheIndex::new(publication, vec![(b"a".to_vec(), a.clone())], 1, 16, 3, 1).is_err()
        );
        assert!(
            CacheIndex::new(
                publication,
                vec![(b"oversized".to_vec(), a.clone())],
                1,
                2,
                32,
                1
            )
            .is_err()
        );
        let different = PublicationIdentity {
            generation: 2,
            ..publication
        };
        assert!(CacheIndex::new(different, vec![(b"a".to_vec(), a)], 1, 16, 32, 2).is_err());
        Ok(())
    }
    #[test]
    fn append_keeps_opaque_nodes_and_respects_limits() -> Result<()> {
        let mut g = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Bytes(b"id".to_vec()),
                Value::Int(7),
                Value::Int(10),
                Value::Int(12),
                Value::Tuple(vec![3, 4]),
                Value::Int(0),
            ],
        };
        let reference = CacheReference {
            object_id: 1,
            node_id: 2,
            version: 5,
            nonshared: Some(6),
        };
        let id = reference.append(&mut g, Limits::default())?;
        assert_eq!(CacheReference::view(&g, id, &[])?, reference);
        let before = g.nodes.len();
        assert!(
            reference
                .append(
                    &mut g,
                    Limits {
                        nodes: before + 2,
                        ..Limits::default()
                    }
                )
                .is_err()
        );
        assert_eq!(g.nodes.len(), before);
        Ok(())
    }
}
