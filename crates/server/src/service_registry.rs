//! Immutable service registry and the target-observed serviceInfo cache object.
//!
//! Entries are real handler registrations supplied by the composition root;
//! this module supplies no default services, fake replies, or GetInitVals map.
use crate::{
    cache_objects::{
        CacheIdentity, CacheReference, CacheResponse, PreparedCache, RegistryIdentity,
    },
    login::LoginSession,
};
use anyhow::{Result, ensure};
use crucysian_cache::native_bulk::RowsetBase;
use crucysian_domain::roles::RoleMask;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc, time::Duration};

const SERVICE_INFO_ID: &[u8] = b"machoNet.serviceInfo";
/// Implementations must keep blocking I/O and simulation work off async I/O
/// threads and use their own bounded queues and authoritative session checks.
pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Result<Arc<Graph>>> + Send + 'a>>;
pub type ReplyFuture<'a> = Pin<Box<dyn Future<Output = Result<ServiceReply>> + Send + 'a>>;

/// Committed only after the entire ordered publication has been written. Dropping
/// the token aborts its preparation, including on cancellation.
pub trait ReplyCommit: Send {
    fn commit(self: Box<Self>);
}

/// A reply the client keeps in its own method-call cache: the target's
/// `objectCaching.CachedMethodCallResult` (00880:71), whose state is
/// `(details, blue.marshal.Save(result), [wallclock, adler32])`. A remote service call
/// that returns one is cached by service, method and arguments (00764:253), and later
/// identical calls are answered from that cache without a round trip (00021:547).
/// `version_check` is the details' `versionCheck`, for example "run": reuse for the
/// rest of this client run.
pub(crate) fn cached_method_call_result(
    inner: &Graph,
    version_check: &str,
    limits: Limits,
) -> Result<Graph> {
    let saved = encode_legacy(inner, limits)?;
    let checksum = adler32(&saved);
    let wallclock = i64::try_from(crucysian_domain::clock::filetime_now()?)?;
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(12),
    };
    let mut push = |value: Value| {
        graph.nodes.push(value);
        graph.nodes.len() - 1
    };
    let class = push(Value::Bytes(b"objectCaching.CachedMethodCallResult".to_vec()));
    let key = push(Value::Bytes(b"versionCheck".to_vec()));
    let period = push(Value::Bytes(version_check.as_bytes().to_vec()));
    let details = push(Value::Dict(vec![(key, period)]));
    let result = push(Value::Bytes(saved));
    let time = push(Value::Int(wallclock));
    // Python 2's zlib.adler32 is a signed 32-bit integer.
    let sum = push(Value::Int(i64::from(checksum as i32)));
    let version = push(Value::List(vec![time, sum]));
    let state = push(Value::Tuple(vec![details, result, version]));
    let root = push(Value::Instance { class, state });
    graph.root = root;
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
/// The answer to a cached method call. A client revalidating the copy it holds names that
/// copy's checksum: if the result is unchanged it is told so, otherwise it gets the new
/// result to cache, like the target's own wrapper (00494:444).
pub(crate) fn cached_method_reply(
    held_checksum: Option<i64>,
    inner: &Graph,
    version_check: &str,
    limits: Limits,
) -> Result<ServiceReply> {
    let current = i64::from(adler32(&encode_legacy(inner, limits)?) as i32);
    if held_checksum == Some(current) {
        return Ok(ServiceReply::cache_ok());
    }
    Ok(ServiceReply::graph(Arc::new(cached_method_call_result(
        inner,
        version_check,
        limits,
    )?)))
}
fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1_u32, 0_u32);
    for chunk in bytes.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

pub enum ReplyBody {
    /// A transport notification completes without sending any response frame.
    NoReply,
    Graph(Arc<Graph>),
    /// The same immutable graph and its already validated marshal payload.
    EncodedGraph { graph: Arc<Graph>, encoded: Vec<u8> },
    UserError(crucysian_protocol::exceptions::UserError),
    PublicError(crucysian_protocol::exceptions::PublicError),
    /// The client's cached copy of this call's result is current.
    CacheOk,
    Overlay {
        base: RowsetBase,
        extra: Vec<Value>,
        root: usize,
    },
    /// Item rows already in wire form, copied into the reply on the reply's own worker.
    Rows(crate::item_index::PreparedRows),
    /// Answered later (`ServiceReply::deferred`); never encoded itself.
    Deferred(DeferredReply),
}
/// A reply a handler gives when what it waits for completes: AddTarget answers
/// when the lock completes. The call frees its
/// dispatch permit while it waits; `deadline` bounds the wait.
pub struct DeferredReply {
    pub(crate) reply: Pin<Box<dyn Future<Output = Result<ServiceReply>> + Send>>,
    pub(crate) deadline: Duration,
}

#[derive(Debug)]
pub(crate) struct PreSessionChange {
    pub frame: Vec<u8>,
    pub playback: Duration,
}

pub struct ServiceReply {
    pub(crate) body: ReplyBody,
    pub(crate) session_change: Option<Arc<Graph>>,
    /// An encoded notification consumed in the previous client session version.
    pub(crate) pre_session_change: Option<PreSessionChange>,
    /// Encoded notifications written after `session_change` and before the response,
    /// for state the client reads as soon as the call returns.
    pub(crate) pre_response: Vec<Vec<u8>>,
    pub(crate) commit: Option<Box<dyn ReplyCommit>>,
    // Retains the cache's memory charge through encoding and socket write.
    pub(crate) _hold: Option<Arc<dyn Send + Sync>>,
    pub(crate) object_references: Vec<(String, u64)>,
}
impl ServiceReply {
    pub fn cache_ok() -> Self {
        Self {
            body: ReplyBody::CacheOk,
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    pub fn public_error(error: crucysian_protocol::exceptions::PublicError) -> Self {
        Self {
            body: ReplyBody::PublicError(error),
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    /// A target-defined gameplay rejection, without publishing state or objects.
    pub fn user_error(error: crucysian_protocol::exceptions::UserError) -> Self {
        Self {
            body: ReplyBody::UserError(error),
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    pub(crate) fn notification() -> Self {
        Self {
            body: ReplyBody::NoReply,
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    /// The reply `reply` gives, written when it completes (within `deadline`).
    pub(crate) fn deferred(
        reply: impl Future<Output = Result<ServiceReply>> + Send + 'static,
        deadline: Duration,
    ) -> Self {
        let mut held = Self::notification();
        held.body = ReplyBody::Deferred(DeferredReply { reply: Box::pin(reply), deadline });
        held
    }
    pub fn graph(graph: Arc<Graph>) -> Self {
        Self {
            body: ReplyBody::Graph(graph),
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    /// Keep the exact authority revision fenced through encoding and final write.
    pub fn guarded_graph(graph: Arc<Graph>, guard: impl Send + Sync + 'static) -> Self {
        let mut reply = Self::graph(graph);
        reply._hold = Some(Arc::new(guard));
        reply
    }
    /// Reuse the payload produced by the caller's pre-publication size check.
    /// Both arguments must come from the same encode_legacy invocation.
    pub(crate) fn guarded_encoded_graph(
        graph: Arc<Graph>, encoded: Vec<u8>, guard: impl Send + Sync + 'static,
    ) -> Self {
        let mut reply = Self::guarded_graph(Arc::clone(&graph), guard);
        reply.body = ReplyBody::EncodedGraph { graph, encoded };
        reply
    }
    pub fn overlay(
        base: RowsetBase,
        extra: Vec<Value>,
        root: usize,
        hold: Arc<dyn Send + Sync>,
        commit: Box<dyn ReplyCommit>,
    ) -> Self {
        Self {
            body: ReplyBody::Overlay { base, extra, root },
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: Some(commit),
            _hold: Some(hold),
            object_references: Vec::new(),
        }
    }

    pub fn rows(rows: crate::item_index::PreparedRows) -> Self {
        Self {
            body: ReplyBody::Rows(rows),
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: None,
            _hold: None,
            object_references: Vec::new(),
        }
    }
    /// Rows returned with the moniker bind that asked for them.
    pub fn bound_rows(
        rows: crate::item_index::PreparedRows,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
    ) -> Result<Self> {
        let mut reply = Self::bound(
            Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            }),
            publication,
        )?;
        reply.body = ReplyBody::Rows(rows);
        Ok(reply)
    }

    pub fn bound(
        graph: Arc<Graph>,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
    ) -> Result<Self> {
        let references = publication
            .references()
            .map(|(id, reference)| (id.to_string(), reference))
            .collect::<Vec<_>>();
        ensure!(
            references.len() <= 64,
            "reply object-reference capacity exceeded"
        );
        Ok(Self {
            body: ReplyBody::Graph(graph),
            session_change: None,
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: Some(Box::new(publication)),
            _hold: None,
            object_references: references,
        })
    }

    /// Wrap either graph or bulk rows in a moniker, retaining the domain's
    /// existing fences, ordered events and commit hooks through the socket write.
    pub(crate) fn wrap_bound(
        self,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        self.wrap_bound_inner(publication, strings, limits, false)
    }
    /// Validate and retain the complete bound payload in one encoding pass.
    pub(crate) fn wrap_bound_encoded(
        self,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        self.wrap_bound_inner(publication, strings, limits, true)
    }
    fn wrap_bound_inner(
        mut self,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        keep_encoded: bool,
    ) -> Result<Self> {
        if !matches!(self.body, ReplyBody::Graph(_) | ReplyBody::EncodedGraph { .. } | ReplyBody::Rows(_)) {
            return Ok(self);
        }
        let (object, reference) = publication
            .references()
            .next()
            .ok_or_else(|| anyhow::anyhow!("bound reference absent"))?;
        let object = object.to_string();
        let wrap = |graph: &mut Graph| -> Result<()> {
            let result = graph.root;
            let id = graph.nodes.len();
            graph.nodes.push(Value::Bytes(object.as_bytes().to_vec()));
            let reference_id = graph.nodes.len();
            graph.nodes.push(Value::Int(i64::try_from(reference)?));
            let overlay = crucysian_protocol::object_refs::build_reference(
                graph,
                id,
                None,
                reference_id,
                &strings,
                limits,
                8,
            )?;
            graph.nodes.extend(overlay.nodes);
            graph.root = graph.nodes.len();
            graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
            Ok(())
        };
        let prepared = keep_encoded || matches!(self.body, ReplyBody::EncodedGraph { .. });
        self.body = match std::mem::replace(&mut self.body, ReplyBody::NoReply) {
            ReplyBody::Graph(base) | ReplyBody::EncodedGraph { graph: base, .. } => {
                let mut graph = Arc::try_unwrap(base).unwrap_or_else(|shared| (*shared).clone());
                wrap(&mut graph)?;
                let encoded = encode_legacy(&graph, limits)?;
                if prepared {
                    ReplyBody::EncodedGraph { graph: Arc::new(graph), encoded }
                } else {
                    ReplyBody::Graph(Arc::new(graph))
                }
            }
            ReplyBody::Rows(rows) => {
                let descriptor = crate::inventory_descriptor::InventoryDescriptorService::new(
                    Arc::clone(&strings),
                    limits,
                )?;
                let template = descriptor.wrapped_rowset_template(limits, wrap)?;
                ReplyBody::Rows(crate::item_index::PreparedRows {
                    template: Arc::new(template),
                    rows: rows.rows,
                })
            }
            _ => unreachable!(),
        };
        self.attach_bound(publication)?;
        Ok(self)
    }
    /// Add a moniker without dropping domain fences, ordered events or commit hooks.
    pub(crate) fn attach_bound(
        &mut self,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
    ) -> Result<()> {
        struct Commits(Option<Box<dyn ReplyCommit>>, Box<dyn ReplyCommit>);
        impl ReplyCommit for Commits {
            fn commit(self: Box<Self>) {
                if let Some(first) = self.0 {
                    first.commit();
                }
                self.1.commit();
            }
        }
        let references = publication
            .references()
            .map(|(id, r)| (id.to_string(), r))
            .collect::<Vec<_>>();
        ensure!(
            self.object_references.len() + references.len() <= 64,
            "reply object-reference capacity exceeded"
        );
        self.object_references.extend(references);
        self.commit = Some(Box::new(Commits(self.commit.take(), Box::new(publication))));
        Ok(())
    }

    pub fn bound_guarded(
        graph: Arc<Graph>,
        publication: crate::bound_objects::PendingBoundBatch<crate::bindings::SessionBinding>,
        guard: crucysian_storage::character_publication::CharacterPublicationGuard,
    ) -> Result<Self> {
        let mut reply = Self::bound(graph, publication)?;
        reply._hold = Some(Arc::new(guard));
        Ok(reply)
    }

    /// Publish one validated session change before the correlated RPC response.
    /// The caller supplies real, ready state and retains its authority fence in
    /// the commit token; this constructor does not establish gameplay readiness.
    pub fn session_transition(
        response: Arc<Graph>,
        notification: Arc<Graph>,
        commit: Box<dyn ReplyCommit>,
    ) -> Self {
        Self {
            body: ReplyBody::Graph(response),
            session_change: Some(notification),
            pre_session_change: None,
            pre_response: Vec::new(),
            commit: Some(commit),
            _hold: None,
            object_references: Vec::new(),
        }
    }
}
pub trait ServiceHandler: Send + Sync + 'static {
    /// A source-supported human interaction may need a longer bounded wait.
    /// Ordinary calls retain the dispatcher's configured deadline.
    fn deadline_override(&self, _method: &str) -> Option<Duration> {
        None
    }
    /// Only a handler explicitly waiting for a remote client interaction may
    /// admit serial nested RPCs on the same authenticated connection.
    fn permits_reentrant_requests(&self, _method: &str) -> bool {
        false
    }
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a>;
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.call(session, request).await.map(ServiceReply::graph) })
    }
}
/// Each advertised method has its actual handler object, explicit role mask,
/// and an implementation revision supplied and maintained by its owner.
pub struct MethodRegistration {
    pub name: String,
    pub roles: RoleMask,
    pub implementation_revision: [u8; 32],
    pub handler: Arc<dyn ServiceHandler>,
}
pub struct ServiceRegistration {
    pub name: String,
    /// The actual service's explicit __machoresolve__ value (None or text).
    pub route: Option<String>,
    pub methods: Vec<MethodRegistration>,
}
#[derive(Clone, Copy, Debug)]
pub struct RegistryLimits {
    pub services: usize,
    pub methods_per_service: usize,
    pub total_methods: usize,
    pub identifier_bytes: usize,
    pub route_bytes: usize,
}
struct RegisteredMethod {
    roles: RoleMask,
    implementation_revision: [u8; 32],
    handler: Arc<dyn ServiceHandler>,
}
struct RegisteredService {
    route: Option<String>,
    methods: BTreeMap<String, RegisteredMethod>,
}
/// Fixed at construction; replace the whole registry at a controlled boundary.
pub struct ServiceRegistry {
    identity: RegistryIdentity,
    services: BTreeMap<String, RegisteredService>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupError {
    UnknownService,
    UnknownMethod,
    RoleDenied,
}
fn identifier(s: &str, limit: usize, method: bool) -> bool {
    !s.is_empty()
        && s.len() <= limit
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && (!method || !s.starts_with('_'))
}
fn hash_string(hash: &mut Sha256, s: &str) {
    hash.update((s.len() as u64).to_le_bytes());
    hash.update(s.as_bytes());
}
impl ServiceRegistry {
    /// The owner assigns a nonzero epoch and a nonzero revision to each actual
    /// handler; revisions must change whenever that handler's behavior changes.
    pub fn new(
        epoch: u64,
        registrations: Vec<ServiceRegistration>,
        limits: RegistryLimits,
    ) -> Result<Self> {
        ensure!(epoch != 0, "registry epoch must be nonzero");
        ensure!(
            (1..=4096).contains(&limits.services)
                && (1..=512).contains(&limits.methods_per_service)
                && (1..=65536).contains(&limits.total_methods)
                && (1..=128).contains(&limits.identifier_bytes)
                && (1..=128).contains(&limits.route_bytes),
            "invalid registry limits"
        );
        ensure!(
            !registrations.is_empty() && registrations.len() <= limits.services,
            "invalid service count"
        );
        let mut services = BTreeMap::new();
        let mut total = 0usize;
        for service in registrations {
            ensure!(
                identifier(&service.name, limits.identifier_bytes, false),
                "invalid service identifier"
            );
            if let Some(route) = &service.route {
                ensure!(
                    route.len() <= limits.route_bytes
                        && route.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
                    "invalid service route"
                );
            }
            ensure!(
                !service.methods.is_empty() && service.methods.len() <= limits.methods_per_service,
                "invalid service method count"
            );
            total = total
                .checked_add(service.methods.len())
                .ok_or_else(|| anyhow::anyhow!("method count overflow"))?;
            ensure!(total <= limits.total_methods, "too many service methods");
            let mut methods = BTreeMap::new();
            for method in service.methods {
                ensure!(
                    identifier(&method.name, limits.identifier_bytes, true),
                    "invalid method identifier"
                );
                ensure!(
                    method.implementation_revision.iter().any(|b| *b != 0),
                    "missing handler revision"
                );
                let entry = RegisteredMethod {
                    roles: method.roles,
                    implementation_revision: method.implementation_revision,
                    handler: method.handler,
                };
                ensure!(
                    methods.insert(method.name, entry).is_none(),
                    "duplicate service method"
                );
            }
            ensure!(
                services
                    .insert(
                        service.name,
                        RegisteredService {
                            route: service.route,
                            methods
                        }
                    )
                    .is_none(),
                "duplicate service identifier"
            );
        }
        let mut hash = Sha256::new();
        hash.update(b"crucysian-service-registry-v1\0");
        for (name, service) in &services {
            hash_string(&mut hash, name);
            match &service.route {
                None => hash.update([0]),
                Some(value) => {
                    hash.update([1]);
                    hash_string(&mut hash, value)
                }
            }
            hash.update((service.methods.len() as u64).to_le_bytes());
            for (name, method) in &service.methods {
                hash_string(&mut hash, name);
                hash.update(method.roles.bits().to_le_bytes());
                hash.update(method.implementation_revision);
            }
        }
        Ok(Self {
            identity: RegistryIdentity {
                epoch,
                sha256: hash.finalize().into(),
            },
            services,
        })
    }
    pub fn identity(&self) -> RegistryIdentity {
        self.identity
    }
    pub fn len(&self) -> usize {
        self.services.len()
    }
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
    /// Target player calls require a nonempty intersection with the exported
    /// role mask. Trusted internal service-account bypass is a separate policy.
    pub fn lookup(
        &self,
        service: &str,
        method: &str,
        roles: RoleMask,
    ) -> std::result::Result<&Arc<dyn ServiceHandler>, LookupError> {
        let service = self
            .services
            .get(service)
            .ok_or(LookupError::UnknownService)?;
        let method = service
            .methods
            .get(method)
            .ok_or(LookupError::UnknownMethod)?;
        if !roles.contains_any(method.roles) {
            return Err(LookupError::RoleDenied);
        }
        Ok(&method.handler)
    }
    /// Prepare the real registered service-to-route dictionary, off network and
    /// simulation threads. Clock is supplied by the owning host; it is not an
    /// invented target server epoch. The uncompressed form is target-supported.
    pub fn prepare_service_info(
        &self,
        node_id: i64,
        wallclock: i64,
        limits: Limits,
    ) -> Result<PreparedServiceInfo> {
        ensure!(
            node_id > 0 && wallclock > 0,
            "invalid service cache node or clock"
        );
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let mut entries = Vec::with_capacity(self.services.len());
        for (name, service) in &self.services {
            let key = graph.nodes.len();
            graph.nodes.push(Value::Bytes(name.as_bytes().to_vec()));
            let val = graph.nodes.len();
            graph.nodes.push(match &service.route {
                None => Value::None,
                Some(route) => Value::Bytes(route.as_bytes().to_vec()),
            });
            entries.push((key, val));
        }
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Dict(entries));
        let bytes = encode_legacy(&graph, limits)?;
        let cache = PreparedCache::prepare_for(
            CacheIdentity::ServiceRegistry(self.identity),
            Arc::from(bytes),
            false,
            limits,
        )?;
        Ok(PreparedServiceInfo {
            cache,
            node_id,
            wallclock,
        })
    }
}
/// Real shared service-info content; not an initial-values mapping or an RPC response.
pub struct PreparedServiceInfo {
    cache: PreparedCache,
    node_id: i64,
    wallclock: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ServiceInfoStamp {
    registry: RegistryIdentity,
    node_id: i64,
    wallclock: i64,
    crc: u16,
}
impl PreparedServiceInfo {
    pub(crate) fn stamp(&self) -> ServiceInfoStamp {
        ServiceInfoStamp {
            registry: self.identity(),
            node_id: self.node_id,
            wallclock: self.wallclock,
            crc: self.cache.crc(),
        }
    }
    pub fn identity(&self) -> RegistryIdentity {
        match self.cache.identity() {
            CacheIdentity::ServiceRegistry(v) => v,
            _ => unreachable!("registry cache"),
        }
    }
    pub fn cache(&self) -> &PreparedCache {
        &self.cache
    }
    fn values(&self) -> Graph {
        Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(SERVICE_INFO_ID.to_vec()),
                Value::Int(self.node_id),
                Value::Int(self.wallclock),
                Value::Int(i64::from(self.cache.crc())),
                Value::Tuple(vec![2, 3]),
            ],
        }
    }
    pub fn reference(&self, limits: Limits) -> Result<Graph> {
        ensure!(
            SERVICE_INFO_ID.len() <= limits.bytes,
            "service cache ID exceeds byte limit"
        );
        let mut graph = self.values();
        graph.root = CacheReference {
            object_id: 0,
            node_id: 1,
            version: 4,
            nonshared: None,
        }
        .append(&mut graph, limits)?;
        // Validate the complete envelope, not only each constituent blob.
        encode_legacy(&graph, limits)?;
        Ok(graph)
    }
    pub fn response(&self, limits: Limits) -> Result<Graph> {
        ensure!(
            SERVICE_INFO_ID.len() <= limits.bytes,
            "service cache ID exceeds byte limit"
        );
        let payload = self.cache.stored_bytes();
        ensure!(
            payload.len() <= limits.bytes,
            "service cache content exceeds byte limit"
        );
        let mut graph = self.values();
        let none = graph.nodes.len();
        graph.nodes.push(Value::None);
        let shared = graph.nodes.len();
        graph.nodes.push(Value::Bool(true));
        let bytes = graph.nodes.len();
        graph.nodes.push(Value::Bytes(payload.to_vec()));
        let compressed = graph.nodes.len();
        graph.nodes.push(Value::Bool(false));
        graph.root = CacheResponse {
            version: 4,
            object: none,
            node_id: 1,
            shared,
            pickle: bytes,
            compressed,
            object_id: 0,
        }
        .append(&mut graph, limits)?;
        encode_legacy(&graph, limits)?;
        Ok(graph)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_objects::{
        CacheIdentity, CacheIndex, CacheReference, CacheResponse, PublicationIdentity,
    };
    use crucysian_domain::roles::{ROLE_GML, ROLE_LOGIN, ROLE_PLAYER};
    use crucysian_protocol::resolve_bytes;
    struct TestHandler;
    impl ServiceHandler for TestHandler {
        fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
            Box::pin(async { Err(anyhow::anyhow!("test handler")) })
        }
    }
    fn limits() -> RegistryLimits {
        RegistryLimits {
            services: 8,
            methods_per_service: 8,
            total_methods: 16,
            identifier_bytes: 64,
            route_bytes: 64,
        }
    }
    fn method(name: &str, revision: u8, roles: RoleMask) -> MethodRegistration {
        MethodRegistration {
            name: name.into(),
            roles,
            implementation_revision: [revision; 32],
            handler: Arc::new(TestHandler),
        }
    }
    fn service(
        name: &str,
        route: Option<&str>,
        methods: Vec<MethodRegistration>,
    ) -> ServiceRegistration {
        ServiceRegistration {
            name: name.into(),
            route: route.map(str::to_owned),
            methods,
        }
    }
    fn two_services() -> Vec<ServiceRegistration> {
        vec![
            service(
                "objectCaching",
                None,
                vec![method("GetCachableObject", 2, ROLE_PLAYER)],
            ),
            service(
                "machoNet",
                Some("node"),
                vec![method("GetInitVals", 1, ROLE_LOGIN | ROLE_PLAYER)],
            ),
        ]
    }
    #[test]
    fn registered_handlers_and_role_masks_control_lookup() {
        let registry = ServiceRegistry::new(1, two_services(), limits()).unwrap();
        assert_eq!(registry.len(), 2);
        assert!(
            registry
                .lookup("machoNet", "GetInitVals", ROLE_LOGIN)
                .is_ok()
        );
        assert!(matches!(
            registry.lookup("machoNet", "GetInitVals", ROLE_GML),
            Err(LookupError::RoleDenied)
        ));
        assert!(matches!(
            registry.lookup("missing", "GetInitVals", ROLE_LOGIN),
            Err(LookupError::UnknownService)
        ));
        assert!(matches!(
            registry.lookup("machoNet", "Unknown", ROLE_LOGIN),
            Err(LookupError::UnknownMethod)
        ));
    }
    #[test]
    fn registry_identity_changes_with_handler_revision_route_and_role() {
        let first = ServiceRegistry::new(7, two_services(), limits()).unwrap();
        let mut reordered = two_services();
        reordered.reverse();
        assert_eq!(
            first.identity(),
            ServiceRegistry::new(7, reordered, limits())
                .unwrap()
                .identity()
        );
        let mut changed = two_services();
        changed[0].methods[0].implementation_revision = [9; 32];
        assert_ne!(
            first.identity(),
            ServiceRegistry::new(7, changed, limits())
                .unwrap()
                .identity()
        );
        let mut changed = two_services();
        changed[0].route = Some("location".into());
        assert_ne!(
            first.identity(),
            ServiceRegistry::new(7, changed, limits())
                .unwrap()
                .identity()
        );
        let mut changed = two_services();
        changed[0].methods[0].roles = ROLE_GML;
        assert_ne!(
            first.identity(),
            ServiceRegistry::new(7, changed, limits())
                .unwrap()
                .identity()
        );
        assert_ne!(
            first.identity(),
            ServiceRegistry::new(8, two_services(), limits())
                .unwrap()
                .identity()
        );
    }
    #[test]
    fn rejects_duplicate_unimplemented_and_unbounded_registrations() {
        assert!(ServiceRegistry::new(0, two_services(), limits()).is_err());
        assert!(
            ServiceRegistry::new(1, vec![service("machoNet", None, vec![])], limits()).is_err()
        );
        assert!(
            ServiceRegistry::new(
                1,
                vec![service(
                    "machoNet",
                    None,
                    vec![method("_hidden", 1, ROLE_LOGIN)]
                )],
                limits()
            )
            .is_err()
        );
        assert!(
            ServiceRegistry::new(
                1,
                vec![service(
                    "machoNet",
                    None,
                    vec![method("GetInitVals", 0, ROLE_LOGIN)]
                )],
                limits()
            )
            .is_err()
        );
        assert!(
            ServiceRegistry::new(
                1,
                vec![
                    service("a", None, vec![method("Run", 1, ROLE_LOGIN)]),
                    service("a", None, vec![method("Run", 1, ROLE_LOGIN)])
                ],
                limits()
            )
            .is_err()
        );
        assert!(
            ServiceRegistry::new(
                1,
                vec![service(
                    "a",
                    None,
                    vec![method("Run", 1, ROLE_LOGIN), method("Run", 1, ROLE_LOGIN)]
                )],
                limits()
            )
            .is_err()
        );
        let mut capped = limits();
        capped.services = 1;
        assert!(ServiceRegistry::new(1, two_services(), capped).is_err());
    }
    #[test]
    fn prepared_shared_service_info_contains_only_actual_registered_routes() -> Result<()> {
        let registry = ServiceRegistry::new(12, two_services(), limits())?;
        let info = registry.prepare_service_info(42, 170000000000000000, Limits::default())?;
        assert_eq!(info.identity(), registry.identity());
        assert_eq!(
            info.cache().identity(),
            CacheIdentity::ServiceRegistry(registry.identity())
        );
        assert!(info.cache().publication().is_none());
        let contents = info.cache().graph();
        let Value::Dict(entries) = &contents.nodes[contents.root] else {
            panic!("dictionary")
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(resolve_bytes(contents, entries[0].0, &[])?, b"machoNet");
        assert_eq!(resolve_bytes(contents, entries[0].1, &[])?, b"node");
        assert_eq!(
            resolve_bytes(contents, entries[1].0, &[])?,
            b"objectCaching"
        );
        assert!(matches!(contents.nodes[entries[1].1], Value::None));
        let reference = info.reference(Limits::default())?;
        let view = CacheReference::view(&reference, reference.root, &[])?;
        assert_eq!(
            resolve_bytes(&reference, view.object_id, &[])?,
            SERVICE_INFO_ID
        );
        assert!(view.nonshared.is_none());
        let response = info.response(Limits::default())?;
        let view = CacheResponse::view(&response, response.root, &[])?;
        assert_eq!(
            resolve_bytes(&response, view.object_id, &[])?,
            SERVICE_INFO_ID
        );
        assert_eq!(
            resolve_bytes(&response, view.pickle, &[])?,
            info.cache().stored_bytes().as_ref()
        );
        assert_eq!(info.cache().identity().static_publication(), None);
        assert_ne!(
            info.cache().identity(),
            CacheIdentity::Static(PublicationIdentity {
                generation: 12,
                source_sha256: registry.identity().sha256
            })
        );
        let index = CacheIndex::new_for(
            info.cache().identity(),
            vec![(SERVICE_INFO_ID.to_vec(), info.cache().clone())],
            1,
            128,
            1024 * 1024,
            10_000,
        )?;
        assert!(index.get(SERVICE_INFO_ID).is_some());
        assert!(index.publication().is_none());
        assert!(
            CacheIndex::new(
                PublicationIdentity {
                    generation: 12,
                    source_sha256: registry.identity().sha256
                },
                vec![(SERVICE_INFO_ID.to_vec(), info.cache().clone())],
                1,
                128,
                1024 * 1024,
                10_000,
            )
            .is_err()
        );
        let tiny = Limits {
            bytes: 8,
            ..Limits::default()
        };
        assert!(registry.prepare_service_info(42, 1, tiny).is_err());
        assert!(info.reference(tiny).is_err());
        assert!(info.response(tiny).is_err());
        let payload_bytes = info.cache().stored_bytes().len();
        assert!(payload_bytes > SERVICE_INFO_ID.len());
        let smaller_than_payload = Limits {
            bytes: payload_bytes - 1,
            ..Limits::default()
        };
        assert!(info.response(smaller_than_payload).is_err());
        // Accommodating each blob separately still cannot fit the envelope.
        let payload_only = Limits {
            bytes: payload_bytes,
            ..Limits::default()
        };
        assert!(info.response(payload_only).is_err());
        Ok(())
    }
}
