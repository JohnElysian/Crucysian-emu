//! Bounded, connection-ordered preparation and dispatch of a supported Macho
//! service-call subset. Authenticated registry rejections use a provisional,
//! fixed-message sanitized error; malformed requests and handler failures close
//! the connection. Wire compatibility and non-local routing remain unverified.
use crate::bindings::{BoundRouter, BoundServiceKind};
use crate::inventory_service::InventoryService;
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{LookupError, PreSessionChange, ReplyBody, ServiceRegistry, ServiceReply},
};
use crucysian_protocol::rpc::ObjectRequest;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, decode, encode_legacy, encode_legacy_overlay,
    exceptions::{PublicError, wrapped_payload},
    macho::{Address, Body, Packet},
    resolve_bytes,
    rpc::ServiceRequest,
    unpack_macho,
};
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

/// One request's share of the output pool before its reply exists.
const BASE_OUTPUT_BYTES: usize = 256 * 1024;
/// Frames and replies up to this size stay on the session's own thread.
pub(crate) const INLINE_FRAME_BYTES: usize = 8 * 1024;
const INLINE_NODES: usize = 512;
const SLOW_CALL: Duration = Duration::from_millis(1);
/// Held replies one connection may have waiting at once. The
/// real bound is the game's: a ship holds at most `maxLockedTargets` pending locks,
/// enforced by its solar system; this cap only stops a client that ignores it.
const HELD_REPLIES_PER_CONNECTION: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct DispatchLimits {
    pub max_inflight: usize,
    pub max_frame_bytes: usize,
    pub handler_deadline: Duration,
    /// Budget for encoding replies.
    pub graph: Limits,
    /// Budget for decoding what a client sends.
    pub request: Limits,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    InvalidConfiguration,
    Closed,
    Busy,
    InvalidRequest {
        stage: RequestStage,
        reason: RequestReason,
    },
    HandlerFailed,
    Deadline,
    WorkerFailed,
}
/// Internal malformed-request metadata. Reasons retain only protocol error
/// codes/static labels; no packet bytes or client-provided names are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestStage {
    Frame,
    Unpack,
    Marshal,
    Packet,
    Context,
    User,
    Source,
    CallId,
    Destination,
    OutOfBand,
    Payload,
    ServiceWrapper,
    ObjectWrapper,
    Method,
    Metadata,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestReason {
    Rule(&'static str),
    Protocol(crucysian_protocol::Error),
}
fn malformed(stage: RequestStage, rule: &'static str) -> DispatchError {
    DispatchError::InvalidRequest {
        stage,
        reason: RequestReason::Rule(rule),
    }
}
fn malformed_protocol(stage: RequestStage, error: crucysian_protocol::Error) -> DispatchError {
    DispatchError::InvalidRequest {
        stage,
        reason: RequestReason::Protocol(error),
    }
}
fn malformed_metadata(error: anyhow::Error) -> DispatchError {
    match error.downcast_ref::<crucysian_protocol::Error>() {
        Some(error) => malformed_protocol(RequestStage::OutOfBand, *error),
        None => malformed(RequestStage::OutOfBand, "invalid object-release metadata"),
    }
}
impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dispatch: {self:?}")
    }
}
impl std::error::Error for DispatchError {}

/// One immutable registry epoch and one bounded global admission pool.
/// The supplied marshal table and registry come from the trusted host.
pub struct Dispatcher {
    registry: Arc<ServiceRegistry>,
    table: Arc<Vec<Vec<u8>>>,
    work: BlockingWork,
    permits: Arc<Semaphore>,
    reentrant: OnceLock<ReentrantReserve>,
    settled: Arc<Notify>,
    proxy_node_id: u64,
    limits: DispatchLimits,
    output_bytes: Arc<Semaphore>,
    output_weight: u32,
    bound: OnceLock<BoundRouter>,
    membership: OnceLock<Arc<crate::corporation_transition_service::CorporationTransitions>>,
}
struct ReentrantReserve {
    permits: Arc<Semaphore>,
    output: Arc<Semaphore>,
    _reserved: OwnedSemaphorePermit,
}
impl Dispatcher {
    pub fn new(
        registry: Arc<ServiceRegistry>,
        table: Arc<Vec<Vec<u8>>>,
        work: BlockingWork,
        proxy_node_id: u64,
        limits: DispatchLimits,
    ) -> Result<Arc<Self>, DispatchError> {
        let weight = Self::output_cost(limits)?;
        let budget = (256usize * 1024 * 1024).max(weight);
        Self::new_with_output_budget(registry, table, work, proxy_node_id, limits, budget)
    }
    /// Reserve a bounded share of the configured output pool before invoking a
    /// handler. Weight accounts for wire/encrypted copies and conservative
    /// per-node encoder scratch; it is not an exact whole-process RSS limit.
    pub fn new_with_output_budget(
        registry: Arc<ServiceRegistry>,
        table: Arc<Vec<Vec<u8>>>,
        work: BlockingWork,
        proxy_node_id: u64,
        limits: DispatchLimits,
        output_budget_bytes: usize,
    ) -> Result<Arc<Self>, DispatchError> {
        let g = limits.graph;
        let cost = Self::output_cost(limits)?;
        if proxy_node_id == 0
            || proxy_node_id >= 10_000_000_000
            || limits.max_inflight == 0
            || limits.max_frame_bytes == 0
            || limits.handler_deadline.is_zero()
            || [g.bytes, g.nodes, g.depth, g.container_items].contains(&0)
            || [limits.request.bytes, limits.request.nodes, limits.request.depth]
                .contains(&0)
            || limits.request.container_items == 0
            || table.len() != 195
            || table.iter().any(|v| v.is_empty() || v.len() > 256)
            || output_budget_bytes < cost
        {
            return Err(DispatchError::InvalidConfiguration);
        }
        Ok(Arc::new(Self {
            registry,
            table,
            work,
            permits: Arc::new(Semaphore::new(limits.max_inflight)),
            reentrant: OnceLock::new(),
            settled: Arc::new(Notify::new()),
            proxy_node_id,
            limits,
            output_bytes: Arc::new(Semaphore::new(output_budget_bytes / 4096)),
            output_weight: u32::try_from(cost.div_ceil(4096))
                .map_err(|_| DispatchError::InvalidConfiguration)?,
            bound: OnceLock::new(),
            membership: OnceLock::new(),
        }))
    }
    pub(crate) fn install_membership(
        &self,
        membership: Arc<crate::corporation_transition_service::CorporationTransitions>,
    ) -> Result<(), DispatchError> {
        self.membership
            .set(membership)
            .map_err(|_| DispatchError::InvalidConfiguration)
    }
    pub(crate) fn membership(
        &self,
    ) -> Option<&Arc<crate::corporation_transition_service::CorporationTransitions>> {
        self.membership.get()
    }
    /// Reserve one existing output share for serial nested client callbacks.
    /// Install before any connections; ordinary hosts retain their full pool.
    pub(crate) fn enable_client_calls(&self) -> Result<(), DispatchError> {
        if self.permits.available_permits() != self.limits.max_inflight
            || self.reentrant.get().is_some()
            || self.output_bytes.available_permits()
                < usize::try_from(self.output_weight)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(2)
        {
            return Err(DispatchError::InvalidConfiguration);
        }
        let reserved = Arc::clone(&self.output_bytes)
            .try_acquire_many_owned(self.output_weight)
            .map_err(|_| DispatchError::Busy)?;
        self.reentrant
            .set(ReentrantReserve {
                permits: Arc::new(Semaphore::new(1)),
                output: Arc::new(Semaphore::new(self.output_weight as usize)),
                _reserved: reserved,
            })
            .map_err(|_| DispatchError::InvalidConfiguration)
    }
    /// Install the same prepared backend registered for invbroker, before the
    /// first connection. It cannot be replaced under live object references.
    pub fn install_inventory(&self, inventory: Arc<InventoryService>) -> Result<(), DispatchError> {
        self.install_bound_services(
            BoundRouter::new(vec![(BoundServiceKind::Inventory, inventory)])
                .map_err(|_| DispatchError::InvalidConfiguration)?,
        )
    }
    pub fn install_bound_services(&self, router: BoundRouter) -> Result<(), DispatchError> {
        self.bound
            .set(router)
            .map_err(|_| DispatchError::InvalidConfiguration)
    }
    /// What every request reserves before its handler runs. It covers any normal
    /// reply; a larger one takes the difference once its real size is known, so
    /// nobody ever waits for memory a reply might have needed but did not.
    fn output_cost(_limits: DispatchLimits) -> Result<usize, DispatchError> {
        Ok(BASE_OUTPUT_BYTES)
    }
    /// The extra share of a reply larger than the base, for its wire and encrypted
    /// copies. It waits only on other large replies: the pool always has room for
    /// every connection's base share and then some.
    async fn large_reply_share(
        &self,
        frames: &OutboundFrames,
    ) -> Result<Option<OwnedSemaphorePermit>, DispatchError> {
        let bytes = frames.iter().map(<[u8]>::len).sum::<usize>().saturating_mul(2);
        if bytes <= BASE_OUTPUT_BYTES {
            return Ok(None);
        }
        let share = u32::try_from((bytes - BASE_OUTPUT_BYTES).div_ceil(4096))
            .map_err(|_| DispatchError::HandlerFailed)?;
        timeout(
            self.limits.handler_deadline,
            Arc::clone(&self.output_bytes).acquire_many_owned(share),
        )
        .await
        .map_err(|_| DispatchError::Deadline)?
        .map(Some)
        .map_err(|_| DispatchError::Closed)
    }
    /// Ownership prevents two sequencers from being created for one session.
    pub fn connection(
        self: &Arc<Self>,
        session: LoginSession,
    ) -> Result<ConnectionDispatcher, DispatchError> {
        if session.client_id() % 10_000_000_000 != self.proxy_node_id {
            return Err(DispatchError::InvalidConfiguration);
        }
        Ok(ConnectionDispatcher {
            dispatcher: Arc::clone(self),
            session: Arc::new(session),
            state: Arc::new(AtomicU8::new(READY)),
            nested: false,
            reentrant_active: Arc::new(ReentrantSignal::new()),
            held: Arc::new(Semaphore::new(HELD_REPLIES_PER_CONNECTION)),
        })
    }
    /// Stop admission and wait for supervisors to finish. A deadline does not
    /// abort committed/submitted work; callers must reconcile an unknown result.
    pub async fn shutdown(&self, deadline: Duration) -> Result<(), DispatchError> {
        if deadline.is_zero() || deadline > Duration::from_secs(300) {
            return Err(DispatchError::InvalidConfiguration);
        }
        self.permits.close();
        if let Some(reserve) = self.reentrant.get() {
            reserve.permits.close();
        }
        timeout(deadline, async {
            loop {
                let notified = self.settled.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let ordinary_settled = self.permits.available_permits() == self.limits.max_inflight;
                let reentrant_settled = self
                    .reentrant
                    .get()
                    .is_none_or(|reserve| reserve.permits.available_permits() == 1);
                if ordinary_settled && reentrant_settled {
                    break;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| DispatchError::Deadline)
    }
}

struct Admission {
    permit: Option<OwnedSemaphorePermit>,
    settled: Arc<Notify>,
}
impl Drop for Admission {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.settled.notify_waiters();
    }
}

// This owner also covers supervisor errors before a reply exists. Field drop
// order releases its session reference before waking admission shutdown.
struct AdmittedSession {
    session: Arc<LoginSession>,
    _admission: Admission,
}

pub struct ConnectionDispatcher {
    dispatcher: Arc<Dispatcher>,
    session: Arc<LoginSession>,
    state: Arc<AtomicU8>,
    nested: bool,
    reentrant_active: Arc<ReentrantSignal>,
    /// Slots for held replies (`ServiceReply::deferred`).
    held: Arc<Semaphore>,
}
pub(crate) struct ReentrantSignal {
    active: AtomicBool,
    notify: Notify,
}
impl ReentrantSignal {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
    fn set(&self, active: bool) {
        self.active.store(active, Ordering::Release);
        self.notify.notify_one();
    }
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub(crate) fn changed(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.notify.notified()
    }
}

const READY: u8 = 0;
const PENDING: u8 = 1;
const COMMITTING: u8 = 2;
const CLOSED: u8 = 3;

impl Drop for ConnectionDispatcher {
    fn drop(&mut self) {
        self.state.store(CLOSED, Ordering::Release);
    }
}

struct PreparationGuard {
    state: Arc<AtomicU8>,
    armed: bool,
}
impl Drop for PreparationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.store(CLOSED, Ordering::Release);
        }
    }
}

/// A publication has one RPC frame and at most one preceding session change.
/// The frames share the dispatcher's aggregate byte budget and reservation.
#[derive(Debug)]
pub(crate) enum OutboundFrames {
    One(Vec<u8>),
    /// Notifications the client must have handled before it sees the response
    /// (no session change), then the response itself.
    Preceded {
        events: Vec<Vec<u8>>,
        response: Vec<u8>,
    },
    /// The optional previous-session event, session change, new-session events and response.
    Transition {
        before: Option<PreSessionChange>,
        notification: Vec<u8>,
        events: Vec<Vec<u8>>,
        response: Vec<u8>,
    },
}
impl OutboundFrames {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let (before, first, events, last): (_, _, &[Vec<u8>], _) = match self {
            Self::One(response) => (None, None, &[], response.as_slice()),
            Self::Preceded { events, response } => (None, None, events.as_slice(), response.as_slice()),
            Self::Transition {
                before,
                notification,
                events,
                response,
            } => (before.as_ref().map(|event| event.frame.as_slice()), Some(notification.as_slice()), events.as_slice(), response.as_slice()),
        };
        before
            .into_iter()
            .chain(first)
            .chain(events.iter().map(Vec::as_slice))
            .chain(std::iter::once(last))
    }

    pub(crate) fn encrypt_with(
        self,
        mut encrypt: impl FnMut(&[u8]) -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        Ok(match self {
            Self::One(response) => Self::One(encrypt(&response)?),
            Self::Preceded { events, response } => Self::Preceded {
                events: events
                    .iter()
                    .map(|event| encrypt(event))
                    .collect::<anyhow::Result<_>>()?,
                response: encrypt(&response)?,
            },
            Self::Transition {
                before,
                notification,
                events,
                response,
            } => Self::Transition {
                before: before.map(|event| -> anyhow::Result<_> {
                    Ok(PreSessionChange { frame: encrypt(&event.frame)?, playback: event.playback })
                }).transpose()?,
                notification: encrypt(&notification)?,
                events: events
                    .iter()
                    .map(|event| encrypt(event))
                    .collect::<anyhow::Result<_>>()?,
                response: encrypt(&response)?,
            },
        })
    }
}

/// The admission reservation and transaction remain owned until the complete
/// ordered publication is written. Dropping aborts any pending transition.
pub struct PreparedResponse {
    frames: OutboundFrames,
    write_required: bool,
    reply: ServiceReply,
    /// A held reply: this call's answer, prepared when it completes. The call
    /// itself writes nothing and frees its permit on commit.
    held: Option<HeldResponse>,
    _output: OwnedSemaphorePermit,
    _large_output: Option<OwnedSemaphorePermit>,
    state: Arc<AtomicU8>,
    armed: bool,
    // Rust drops fields in declaration order. Wake shutdown only after the
    // pending transition, session lease and output charge have been released.
    _admitted: AdmittedSession,
}
/// The later half of a held reply (`PreparedResponse::take_held`).
pub(crate) type HeldResponse =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<PreparedResponse, DispatchError>> + Send>>;
impl PreparedResponse {
    pub fn requires_write(&self) -> bool {
        self.write_required
    }
    /// The held answer, if this call's reply is held: the host commits this
    /// response at once and writes the held one when it completes, while other
    /// calls go on.
    pub(crate) fn take_held(&mut self) -> Option<HeldResponse> {
        self.held.take()
    }
    pub(crate) fn take_frames(&mut self) -> OutboundFrames {
        std::mem::replace(&mut self.frames, OutboundFrames::One(Vec::new()))
    }
    #[cfg(test)]
    pub(crate) fn take_bytes(&mut self) -> Vec<u8> {
        match self.take_frames() {
            OutboundFrames::One(bytes) => bytes,
            OutboundFrames::Preceded { .. } | OutboundFrames::Transition { .. } => {
                panic!("ordered publication requires every frame")
            }
        }
    }
    pub fn commit(mut self) {
        if self
            .state
            .compare_exchange(PENDING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if let Some(commit) = self.reply.commit.take() {
                commit.commit();
            }
            self.armed = false;
            let _ =
                self.state
                    .compare_exchange(COMMITTING, READY, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}
impl Drop for PreparedResponse {
    fn drop(&mut self) {
        // A successful commit changed PENDING to READY. All other paths,
        // including cancellation and socket failures, terminate the connection.
        if self.armed {
            let _ =
                self.state
                    .compare_exchange(PENDING, CLOSED, Ordering::AcqRel, Ordering::Acquire);
            let _ = self.state.compare_exchange(
                COMMITTING,
                CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}
impl ConnectionDispatcher {
    pub(crate) fn reentrant_state(&self) -> Arc<ReentrantSignal> {
        Arc::clone(&self.reentrant_active)
    }
    pub(crate) fn reentrant_connection(&self) -> Option<Self> {
        self.dispatcher.reentrant.get()?;
        Some(Self {
            dispatcher: Arc::clone(&self.dispatcher),
            session: Arc::clone(&self.session),
            state: Arc::new(AtomicU8::new(READY)),
            nested: true,
            reentrant_active: Arc::new(ReentrantSignal::new()),
            held: Arc::clone(&self.held),
        })
    }
    pub(crate) fn login_session(&self) -> &LoginSession {
        &self.session
    }
    /// The host supplies one decrypted Macho frame and must write the returned
    /// reply before dispatching the next. A timeout/cancel is terminal; admitted
    /// work retains its permit and session until its future actually finishes.
    pub async fn prepare(&mut self, frame: Vec<u8>) -> Result<PreparedResponse, DispatchError> {
        match self
            .state
            .compare_exchange(READY, PENDING, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {}
            Err(PENDING | COMMITTING) => return Err(DispatchError::Busy),
            Err(_) => return Err(DispatchError::Closed),
        }
        // Dropping this future at any await closes the connection.
        let mut guard = PreparationGuard {
            state: Arc::clone(&self.state),
            armed: true,
        };
        if frame.len() > self.dispatcher.limits.max_frame_bytes {
            return Err(malformed(
                RequestStage::Frame,
                "frame exceeds configured limit",
            ));
        }
        let permits = if self.nested {
            &self
                .dispatcher
                .reentrant
                .get()
                .ok_or(DispatchError::Busy)?
                .permits
        } else {
            &self.dispatcher.permits
        };
        let permit = if self.nested {
            timeout(
                self.dispatcher.limits.handler_deadline,
                Arc::clone(permits).acquire_owned(),
            )
            .await
            .map_err(|_| DispatchError::Deadline)?
            .map_err(|_| DispatchError::Closed)?
        } else {
            Arc::clone(permits)
                .try_acquire_owned()
                .map_err(|_| DispatchError::Busy)?
        };
        let dispatcher = Arc::clone(&self.dispatcher);
        let held_slots = Arc::clone(&self.held);
        let nested = self.nested;
        let reentrant_active = Arc::clone(&self.reentrant_active);
        let session = Arc::clone(&self.session);
        let state = Arc::clone(&self.state);
        let admitted = AdmittedSession {
            session,
            _admission: Admission {
                permit: Some(permit),
                settled: Arc::clone(&dispatcher.settled),
            },
        };
        let started = tokio::time::Instant::now();
        let (deadline_sender, mut deadline_receiver) =
            tokio::sync::watch::channel(None::<Duration>);
        let mut task = tokio::spawn(async move {
            let session = &admitted.session;
            let table = Arc::clone(&dispatcher.table);
            let proxy = dispatcher.proxy_node_id;
            let graph_limits = dispatcher.limits.graph;
            let request_limits = dispatcher.limits.request;
            let client_id = session.client_id();
            let account_id = session.account().id;
            // Handing a small frame to another thread costs more than parsing it.
            let parsed = if frame.len() <= INLINE_FRAME_BYTES {
                parse_request(frame, &table, request_limits, proxy, client_id, account_id)?
            } else {
                dispatcher
                    .work
                    .submit_when_available(move || {
                        parse_request(frame, &table, request_limits, proxy, client_id, account_id)
                    })
                    .await
                    .map_err(|_| DispatchError::Busy)?
                    .await
                    .map_err(|_| DispatchError::WorkerFailed)??
            };
            let mut parsed = parsed;
            // The pool wait is bounded by the supervisor deadline and the
            // dispatch admission limit; no unbounded output queue is created.
            let output_pool = if nested {
                &dispatcher
                    .reentrant
                    .get()
                    .ok_or(DispatchError::Busy)?
                    .output
            } else {
                &dispatcher.output_bytes
            };
            let output = timeout(
                dispatcher.limits.handler_deadline,
                Arc::clone(output_pool).acquire_many_owned(if parsed.is_notification() {
                    0
                } else {
                    dispatcher.output_weight
                }),
            )
            .await
            .map_err(|_| DispatchError::Deadline)?
            .map_err(|_| DispatchError::Closed)?;
            if !parsed.releases.is_empty() {
                let references = std::mem::take(&mut parsed.releases);
                let handle = session.bound_objects();
                let outcomes = dispatcher
                    .work
                    .submit(move || handle.release_batch(&references))
                    .map_err(|_| DispatchError::Busy)?
                    .await
                    .map_err(|_| DispatchError::WorkerFailed)?
                    .map_err(|_| DispatchError::HandlerFailed)?;
                // A connection reads notifications only after its preceding
                // reply commits. Busy is a terminal internal ordering error,
                // never a successful release or a silently discarded notice.
                if outcomes.contains(&crate::bound_objects::ReleaseOutcome::Busy) {
                    return Err(DispatchError::Busy);
                }
            }
            if parsed.is_notification() {
                return Ok(PreparedResponse {
                    frames: OutboundFrames::One(Vec::new()),
                    write_required: false,
                    reply: ServiceReply::notification(),
                    held: None,
                    _admitted: admitted,
                    _large_output: None,
                    _output: output,
                    state,
                    armed: true,
                });
            }
            if matches!(parsed.request, ParsedRequest::Ping { .. }) {
                let table = Arc::clone(&dispatcher.table);
                let max_frame = dispatcher.limits.max_frame_bytes;
                let (bytes, reply) =
                    encode_ping_response(parsed, &table, graph_limits, client_id, max_frame)?;
                return Ok(PreparedResponse {
                    frames: OutboundFrames::One(bytes),
                    write_required: true,
                    reply,
                    held: None,
                    _admitted: admitted,
                    _large_output: None,
                    _output: output,
                    state,
                    armed: true,
                });
            }
            let handler_started = std::time::Instant::now();
            let mut retries = 0u32;
            let result = match &parsed.request {
                ParsedRequest::Ping { .. } => {
                    unreachable!("Ping completed before service dispatch")
                }
                ParsedRequest::Service(request) => {
                    let service = parsed
                        .service
                        .as_deref()
                        .ok_or_else(|| malformed(RequestStage::Destination, "missing service"))?;
                    match dispatcher
                        .registry
                        .lookup(service, &parsed.method, session.roles())
                    {
                        Ok(handler) => {
                            if nested && handler.permits_reentrant_requests(&parsed.method) {
                                DispatchResult::Rejected(PublicError::Busy)
                            } else {
                                if let Some(deadline) = handler.deadline_override(&parsed.method)
                                    && deadline > dispatcher.limits.handler_deadline
                                    && deadline <= Duration::from_secs(300)
                                {
                                    deadline_sender.send_replace(Some(deadline));
                                }
                                if !nested && handler.permits_reentrant_requests(&parsed.method) {
                                    reentrant_active.set(true);
                                }
                                let reply = retry_contention(&mut retries, || {
                                    handler.call_reply(session, request)
                                })
                                .await;
                                reentrant_active.set(false);
                                let result = handler_result(reply)?;
                                note_unavailable(&result, service, &parsed.method);
                                result
                            }
                        }
                        Err(LookupError::UnknownService | LookupError::UnknownMethod) => {
                            let result = DispatchResult::Rejected(PublicError::Unavailable);
                            note_unavailable(&result, service, &parsed.method);
                            result
                        }
                        Err(LookupError::RoleDenied) => {
                            DispatchResult::Rejected(PublicError::PermissionDenied)
                        }
                    }
                }
                ParsedRequest::Object(request) => {
                    if !session
                        .roles()
                        .contains_any(crucysian_domain::roles::ROLE_PLAYER)
                    {
                        DispatchResult::Rejected(PublicError::PermissionDenied)
                    } else if let Some(router) = dispatcher.bound.get() {
                        let id = crate::bulk_service::ascii(
                            request.graph(),
                            request.object_id(),
                            &dispatcher.table,
                        )
                        .map_err(|_| {
                            malformed(
                                RequestStage::ObjectWrapper,
                                "invalid bound object identifier",
                            )
                        })?;
                        let id = crate::bound_objects::BoundObjectId::parse(
                            std::str::from_utf8(id).map_err(|_| {
                                malformed(
                                    RequestStage::ObjectWrapper,
                                    "bound identifier is not ASCII",
                                )
                            })?,
                        )
                        .map_err(|_| {
                            malformed(
                                RequestStage::ObjectWrapper,
                                "invalid bound object identifier",
                            )
                        })?;
                        // A moniker the client still holds may have been released.
                        let current = match session.bound_objects().lookup(id) {
                            Ok(binding) => binding
                                .for_current_selection(session)
                                .map_err(|_| DispatchError::HandlerFailed)?,
                            Err(_) => None,
                        };
                        match current {
                            Some(binding) if router.contains(binding.service_kind()) => {
                                let result = handler_result(
                                    retry_contention(&mut retries, || {
                                        router.call(session, &binding, request)
                                    })
                                    .await,
                                )?;
                                note_unavailable(&result, "bound object", &parsed.method);
                                result
                            }
                            _ => {
                                let result = DispatchResult::Rejected(PublicError::Unavailable);
                                note_unavailable(&result, "stale bound object", &parsed.method);
                                result
                            }
                        }
                    } else {
                        DispatchResult::Rejected(PublicError::Unavailable)
                    }
                }
                ParsedRequest::Notification => {
                    unreachable!("notification completed before RPC dispatch")
                }
            };
            note_slow(
                parsed.service.as_deref().unwrap_or("bound object"),
                &parsed.method,
                handler_started.elapsed(),
                retries,
            );
            let identity = ReplyIdentity {
                client: client_id,
                account: account_id,
                session_id: session.session_id(),
            };
            let mut result = result;
            if let Some(later) = take_deferred(&mut result) {
                // The nested lane (a chat invite's callback) writes its reply in
                // place and has nowhere to hold one.
                let slot = if nested { None } else { Arc::clone(&held_slots).try_acquire_owned().ok() };
                match slot {
                    Some(slot) => {
                        let held = held_answer(Arc::clone(&dispatcher), Arc::clone(session), slot, later, parsed, identity);
                        return Ok(PreparedResponse {
                            frames: OutboundFrames::One(Vec::new()),
                            write_required: false,
                            reply: ServiceReply::notification(),
                            held: Some(Box::pin(held)),
                            _admitted: admitted,
                            _large_output: None,
                            _output: output,
                            state,
                            armed: true,
                        });
                    }
                    None => result = DispatchResult::Rejected(PublicError::Busy),
                }
            }
            let (frames, reply, large) = encode_answer(&dispatcher, result, parsed, identity).await?;
            Ok(PreparedResponse {
                frames,
                write_required: true,
                reply,
                held: None,
                _admitted: admitted,
                _large_output: large,
                _output: output,
                state,
                armed: true,
            })
        });
        let deadline = tokio::time::sleep_until(started + self.dispatcher.limits.handler_deadline);
        tokio::pin!(deadline);
        let mut watching = true;
        loop {
            tokio::select! {
                biased;
                result=&mut task=>return match result {
                    Ok(Ok(reply))=>{guard.armed=false;Ok(reply)},
                    Ok(Err(error))=>Err(error),
                    Err(_)=>Err(DispatchError::WorkerFailed),
                },
                changed=deadline_receiver.changed(),if watching=>{
                    if changed.is_ok() && let Some(override_deadline)=*deadline_receiver.borrow_and_update() {
                        deadline.as_mut().reset(started+override_deadline);
                    }
                    watching=false;
                }
                _=&mut deadline=>return Err(DispatchError::Deadline),
            }
        }
    }

    #[cfg(test)]
    async fn dispatch(&mut self, frame: Vec<u8>) -> Result<Vec<u8>, DispatchError> {
        let mut prepared = self.prepare(frame).await?;
        let bytes = prepared.take_bytes();
        prepared.commit();
        Ok(bytes)
    }
}

struct Parsed {
    service: Option<String>,
    method: String,
    request: ParsedRequest,
    _macho_version: Option<crucysian_protocol::rpc::MachoVersion>,
    source_call: Value,
    destination: Destination,
    releases: Vec<(crate::bound_objects::BoundObjectId, u64)>,
}
impl Parsed {
    fn is_notification(&self) -> bool {
        matches!(self.request, ParsedRequest::Notification)
    }
}
enum ParsedRequest {
    Service(ServiceRequest),
    Ping {
        graph: Graph,
        times: NodeId,
    },
    Object(ObjectRequest),
    Notification,
}
enum Destination {
    Node { node: Value, call: Value },
    Any { call: Value },
}
fn get(graph: &Graph, id: NodeId, stage: RequestStage) -> Result<&Value, DispatchError> {
    graph
        .nodes
        .get(id)
        .ok_or_else(|| malformed(stage, "invalid graph node"))
}
// The protocol keeps Python longs as little-endian two's complement bytes.
fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::Int(v) => u64::try_from(*v).ok(),
        Value::Long(bytes) if !bytes.is_empty() && bytes.last()? & 0x80 == 0 => {
            if bytes.iter().skip(8).any(|b| *b != 0) {
                return None;
            }
            let mut out = [0u8; 8];
            let n = bytes.len().min(8);
            out[..n].copy_from_slice(&bytes[..n]);
            Some(u64::from_le_bytes(out))
        }
        _ => None,
    }
}
fn name(
    graph: &Graph,
    id: NodeId,
    table: &[Vec<u8>],
    stage: RequestStage,
) -> Result<String, DispatchError> {
    let bytes = match get(graph, id, stage)? {
        Value::Unicode(s) => s.as_bytes(),
        Value::Bytes(_) | Value::StringTable(_) => {
            resolve_bytes(graph, id, table).map_err(|error| malformed_protocol(stage, error))?
        }
        _ => return Err(malformed(stage, "identifier is not text")),
    };
    if bytes.is_empty()
        || bytes.len() > 128
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(malformed(stage, "invalid identifier"));
    }
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| malformed(stage, "identifier is not UTF-8"))?
        .to_owned())
}
fn parse_request(
    frame: Vec<u8>,
    table: &[Vec<u8>],
    limits: Limits,
    proxy: u64,
    client: u64,
    account: u64,
) -> Result<Parsed, DispatchError> {
    let raw = unpack_macho(&frame, limits.bytes)
        .map_err(|error| malformed_protocol(RequestStage::Unpack, error))?;
    let graph =
        decode(&raw, limits).map_err(|error| malformed_protocol(RequestStage::Marshal, error))?;
    let packet = Packet::view(&graph, graph.root, table)
        .map_err(|error| malformed_protocol(RequestStage::Packet, error))?;
    if !matches!(
        get(&graph, packet.context_key, RequestStage::Context)?,
        Value::None
    ) {
        return Err(malformed(
            RequestStage::Context,
            "client context key is not allowed",
        ));
    }
    let user = get(&graph, packet.user_id, RequestStage::User)?;
    if !matches!(user, Value::None) && unsigned(user) != Some(account) {
        return Err(malformed(
            RequestStage::User,
            "user does not match authenticated account",
        ));
    }
    if matches!(
        packet.body,
        Body::CallResponse { .. } | Body::ErrorResponse { .. }
    ) {
        // A canceled server-to-client call can receive a late client reply.
        // Active calls were consumed before dispatch; ignore only a correctly
        // authenticated local LSC response without allocating another reply.
        let (
            Address::Client {
                client_id,
                call_id: source_call,
                service: source_service,
            },
            Address::Node {
                node_id,
                service: destination_service,
                call_id: destination_call,
            },
        ) = (packet.source, packet.destination)
        else {
            return Err(malformed(
                RequestStage::Source,
                "invalid client response addresses",
            ));
        };
        if unsigned(user) != Some(account)
            || unsigned(get(&graph, client_id, RequestStage::Source)?) != Some(client)
            || !matches!(get(&graph, source_call, RequestStage::Source)?, Value::None)
            || resolve_bytes(&graph, source_service, table).ok() != Some(b"LSC".as_slice())
            || unsigned(get(&graph, node_id, RequestStage::Destination)?) != Some(proxy)
            || !matches!(
                get(&graph, destination_service, RequestStage::Destination)?,
                Value::None
            )
            || !unsigned(get(&graph, destination_call, RequestStage::CallId)?)
                .is_some_and(|id| id > 0)
            || !(matches!(
                get(&graph, packet.oob, RequestStage::OutOfBand)?,
                Value::None
            ) || matches!(get(&graph, packet.oob, RequestStage::OutOfBand)?, Value::Dict(entries) if entries.is_empty()))
        {
            return Err(malformed(
                RequestStage::Source,
                "invalid client response identity",
            ));
        }
        return Ok(Parsed {
            service: None,
            method: String::new(),
            request: ParsedRequest::Notification,
            _macho_version: None,
            source_call: Value::None,
            destination: Destination::Node {
                node: get(&graph, node_id, RequestStage::Destination)?.clone(),
                call: get(&graph, destination_call, RequestStage::CallId)?.clone(),
            },
            releases: Vec::new(),
        });
    }
    let is_ping = matches!(packet.body, Body::PingRequest { .. });
    let is_notification = matches!(packet.body, Body::Notification { .. });
    let call_id = match packet.source {
        Address::Client {
            client_id, call_id, ..
        } => {
            if !unsigned(get(&graph, client_id, RequestStage::Source)?)
                .is_some_and(|v| v == 0 || v == client)
            {
                return Err(malformed(
                    RequestStage::Source,
                    "source client identity does not match session",
                ));
            }
            call_id
        }
        // The target's ObjectCall release helper emits this anonymous Node
        // source for a one-way notification. Authority still comes solely
        // from the authenticated connection and its bound-object registry.
        Address::Node {
            node_id,
            service,
            call_id,
        } if is_notification => {
            if !matches!(get(&graph, node_id, RequestStage::Source)?, Value::None)
                || !matches!(get(&graph, service, RequestStage::Source)?, Value::None)
                || !matches!(get(&graph, call_id, RequestStage::Source)?, Value::None)
            {
                return Err(malformed(RequestStage::Source, "invalid release source"));
            }
            call_id
        }
        _ => {
            return Err(malformed(
                RequestStage::Source,
                "source is not a client address",
            ));
        }
    };
    let call = get(&graph, call_id, RequestStage::CallId)?;
    if if is_notification {
        !matches!(call, Value::None)
    } else {
        !unsigned(call).is_some_and(|n| n > 0)
    } {
        return Err(malformed(
            RequestStage::CallId,
            "invalid request or notification call identity",
        ));
    }
    let (service, destination) = match packet.destination {
        Address::Node {
            node_id,
            service,
            call_id,
        } => {
            if unsigned(get(&graph, node_id, RequestStage::Destination)?) != Some(proxy) {
                return Err(malformed(
                    RequestStage::Destination,
                    "destination is not this proxy node",
                ));
            }
            (
                if matches!(
                    get(&graph, service, RequestStage::Destination)?,
                    Value::None
                ) {
                    None
                } else {
                    Some(name(&graph, service, table, RequestStage::Destination)?)
                },
                Destination::Node {
                    node: get(&graph, node_id, RequestStage::Destination)?.clone(),
                    call: get(&graph, call_id, RequestStage::Destination)?.clone(),
                },
            )
        }
        // Explicit single-process local-route policy, not general Macho routing.
        Address::Any { service, call_id } => (
            if is_ping
                && matches!(
                    get(&graph, service, RequestStage::Destination)?,
                    Value::None
                )
            {
                None
            } else {
                Some(name(&graph, service, table, RequestStage::Destination)?)
            },
            Destination::Any {
                call: get(&graph, call_id, RequestStage::Destination)?.clone(),
            },
        ),
        _ => {
            return Err(malformed(
                RequestStage::Destination,
                "unsupported destination address",
            ));
        }
    };
    if let Body::PingRequest { times } = packet.body {
        let source_service = match packet.source {
            Address::Client { service, .. } => service,
            _ => unreachable!(),
        };
        if service.is_some()
            || !matches!(
                get(&graph, source_service, RequestStage::Source)?,
                Value::None
            )
            || !matches!(
                &destination,
                Destination::Node {
                    call: Value::None,
                    ..
                } | Destination::Any { call: Value::None }
            )
        {
            return Err(malformed(
                RequestStage::Destination,
                "Ping requires an unbound local transport address",
            ));
        }
        if !matches!(
            get(&graph, packet.oob, RequestStage::OutOfBand)?,
            Value::None
        ) && !matches!(get(&graph, packet.oob, RequestStage::OutOfBand)?, Value::Dict(values) if values.is_empty())
        {
            return Err(malformed(
                RequestStage::OutOfBand,
                "Ping metadata is unavailable",
            ));
        }
        validate_ping_times(&graph, times, table)?;
        let source_call = call.clone();
        let mut graph = graph;
        append_ping_stamp(&mut graph, times, b"proxy::handle_message", limits)?;
        // Local-route policy: this is the actual handoff from request parsing
        // back to the dispatcher, not a claim of a separate network hop.
        append_ping_stamp(&mut graph, times, b"proxy::writing", limits)?;
        return Ok(Parsed {
            service: None,
            method: String::new(),
            request: ParsedRequest::Ping { graph, times },
            _macho_version: None,
            source_call,
            destination,
            releases: Vec::new(),
        });
    }
    let releases;
    let payload = match packet.body {
        Body::CallRequest {
            payload: Some(payload),
        } => {
            {
                releases =
                    crate::bound_release::incoming_oid_releases(&graph, packet.oob, table, limits)
                        .map_err(malformed_metadata)?;
            }
            payload
        }
        Body::Notification {
            payload: Some(payload),
        } if service.is_none() => {
            if !matches!(
                &destination,
                Destination::Node {
                    call: Value::None,
                    ..
                }
            ) {
                return Err(malformed(
                    RequestStage::Destination,
                    "invalid release destination",
                ));
            }
            let releases = crate::bound_release::parse_release_notification(
                &graph, payload, packet.oob, table, limits,
            )
            .map_err(malformed_metadata)?;
            return Ok(Parsed {
                service,
                method: String::new(),
                request: ParsedRequest::Notification,
                _macho_version: None,
                source_call: Value::None,
                destination,
                releases,
            });
        }
        _ => {
            return Err(malformed(
                RequestStage::Payload,
                "unsupported or missing request payload",
            ));
        }
    };
    let (request, method, macho_version) = if service.is_some() {
        let mut request = ServiceRequest::decode(&graph, payload, table, limits)
            .map_err(|error| malformed_protocol(RequestStage::ServiceWrapper, error))?;
        let method = name(
            request.graph(),
            request.method(),
            table,
            RequestStage::Method,
        )?;
        let version = request
            .take_default_macho_version(table, limits)
            .map_err(|error| malformed_protocol(RequestStage::Metadata, error))?;
        (ParsedRequest::Service(request), method, version)
    } else {
        {
            let mut request = ObjectRequest::decode(&graph, payload, table, limits)
                .map_err(|error| malformed_protocol(RequestStage::ObjectWrapper, error))?;
            let method = name(
                request.graph(),
                request.method(),
                table,
                RequestStage::Method,
            )?;
            let version = request
                .take_default_macho_version(table, limits)
                .map_err(|error| malformed_protocol(RequestStage::Metadata, error))?;
            (ParsedRequest::Object(request), method, version)
        }
    };
    Ok(Parsed {
        service,
        method,
        request,
        _macho_version: macho_version,
        source_call: call.clone(),
        destination,
        releases,
    })
}
// Source Ping traces are lists of (adjusted wall time, actual wall time, label).
// This single-process host has no wall-clock offset; both values are sampled
// separately from the shared real clock, at the actual represented events.
fn validate_ping_times(
    graph: &Graph,
    times: NodeId,
    table: &[Vec<u8>],
) -> Result<(), DispatchError> {
    let Value::List(entries) = get(graph, times, RequestStage::Payload)? else {
        return Err(malformed(
            RequestStage::Payload,
            "Ping times must be a list",
        ));
    };
    // Leave room for the four timestamps added along our local route.
    if entries.len() > 60 {
        return Err(malformed(RequestStage::Payload, "Ping trace exceeds bound"));
    }
    for entry in entries {
        let Value::Tuple(parts) = get(graph, *entry, RequestStage::Payload)? else {
            return Err(malformed(
                RequestStage::Payload,
                "Ping trace entry must be a tuple",
            ));
        };
        if parts.len() != 3
            || !parts[..2].iter().all(|id| {
                get(graph, *id, RequestStage::Payload)
                    .ok()
                    .and_then(unsigned)
                    .is_some_and(|v| v <= i64::MAX as u64)
            })
        {
            return Err(malformed(RequestStage::Payload, "invalid Ping clock pair"));
        }
        let label = match get(graph, parts[2], RequestStage::Payload)? {
            Value::Unicode(label) => label.as_bytes(),
            _ => resolve_bytes(graph, parts[2], table)
                .map_err(|error| malformed_protocol(RequestStage::Payload, error))?,
        };
        if label.len() > 128 {
            return Err(malformed(RequestStage::Payload, "Ping label exceeds bound"));
        }
    }
    Ok(())
}
fn append_ping_stamp(
    graph: &mut Graph,
    times: NodeId,
    label: &[u8],
    limits: Limits,
) -> Result<(), DispatchError> {
    if graph
        .nodes
        .len()
        .checked_add(4)
        .is_none_or(|n| n > limits.nodes)
    {
        return Err(DispatchError::HandlerFailed);
    }
    let first = crate::clock::filetime_now().map_err(|_| DispatchError::HandlerFailed)?;
    let second = crate::clock::filetime_now().map_err(|_| DispatchError::HandlerFailed)?;
    let start = graph.nodes.len();
    graph.nodes.extend([
        Value::Int(first as i64),
        Value::Int(second as i64),
        Value::Bytes(label.to_vec()),
        Value::Tuple(vec![start, start + 1, start + 2]),
    ]);
    let Some(Value::List(entries)) = graph.nodes.get_mut(times) else {
        return Err(DispatchError::HandlerFailed);
    };
    if entries.len() >= 64 || entries.len() >= limits.container_items {
        return Err(DispatchError::HandlerFailed);
    }
    entries.push(start + 3);
    Ok(())
}
fn encode_ping_response(
    parsed: Parsed,
    table: &[Vec<u8>],
    limits: Limits,
    client: u64,
    max_frame: usize,
) -> Result<(Vec<u8>, ServiceReply), DispatchError> {
    let Parsed {
        request,
        source_call,
        destination,
        ..
    } = parsed;
    let ParsedRequest::Ping { mut graph, times } = request else {
        return Err(DispatchError::HandlerFailed);
    };
    let user_id = Packet::view(&graph, graph.root, table)
        .map_err(|_| DispatchError::HandlerFailed)?
        .user_id;
    // The response worker handles the result of the real in-process handoff.
    append_ping_stamp(&mut graph, times, b"proxy::handle_message", limits)?;
    append_ping_stamp(&mut graph, times, b"proxy::turnaround", limits)?;
    let none = graph.nodes.len();
    graph.nodes.push(Value::None);
    let client_node = graph.nodes.len();
    graph.nodes.push(Value::Int(client as i64));
    let call_node = graph.nodes.len();
    graph.nodes.push(source_call);
    let source = match destination {
        Destination::Node { node, call } => {
            let node_id = graph.nodes.len();
            graph.nodes.push(node);
            let call_id = graph.nodes.len();
            graph.nodes.push(call);
            Address::Node {
                node_id,
                service: none,
                call_id,
            }
        }
        Destination::Any { call } => {
            let call_id = graph.nodes.len();
            graph.nodes.push(call);
            Address::Any {
                service: none,
                call_id,
            }
        }
    };
    graph.root = Packet {
        source,
        destination: Address::Client {
            client_id: client_node,
            call_id: call_node,
            service: none,
        },
        user_id,
        body: Body::PingResponse { times },
        oob: none,
        context_key: none,
    }
    .append(&mut graph, table, limits)
    .map_err(|_| DispatchError::HandlerFailed)?;
    let bytes = encode_legacy(
        &graph,
        Limits {
            bytes: limits.bytes.min(max_frame),
            ..limits
        },
    )
    .map_err(|_| DispatchError::HandlerFailed)?;
    if bytes.len() > max_frame {
        return Err(DispatchError::HandlerFailed);
    }
    Ok((bytes, ServiceReply::graph(Arc::new(graph))))
}

enum DispatchResult {
    Success(ServiceReply),
    Rejected(PublicError),
}
const CONTENTION_WINDOW: Duration = Duration::from_secs(3);
const CONTENTION_BACKOFF_LIMIT: Duration = Duration::from_millis(50);
fn is_contention(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<crucysian_storage::Error>(),
        Some(
            crucysian_storage::Error::PendingDogmaTransition
                | crucysian_storage::Error::PublicationBusy
        )
    ) || matches!(
        error.downcast_ref::<crate::blocking_work::BlockingWorkError>(),
        Some(crate::blocking_work::BlockingWorkError::Busy)
    )
}
/// Signalled whenever a character publication fence is dropped (storage
/// `on_publication_release`, installed by the host).
static PUBLICATION_RELEASED: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);
pub(crate) fn publication_released() {
    PUBLICATION_RELEASED.notify_waiters();
}
/// Contention rejects an attempt before it changes anything and clears on its
/// own, so the request waits rather than raising a transient error in the client.
/// A fence release wakes it at once; the backoff covers waits a release does not
/// end (an undelivered dogma transition, a full worker pool). `retries` counts
/// the attempts that were refused, for the slow-call line.
async fn retry_contention<F, Fut>(retries: &mut u32, mut attempt: F) -> anyhow::Result<ServiceReply>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<ServiceReply>>,
{
    let deadline = tokio::time::Instant::now() + CONTENTION_WINDOW;
    let mut delay = Duration::from_millis(1);
    loop {
        // Listen before trying, so a release between the refusal and the wait is not lost.
        let released = PUBLICATION_RELEASED.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        match attempt().await {
            Err(error) if is_contention(&error) && tokio::time::Instant::now() < deadline => {
                *retries += 1;
                let _ = tokio::time::timeout(delay, released).await;
                delay = (delay * 2).min(CONTENTION_BACKOFF_LIMIT);
            }
            result => return result,
        }
    }
}
/// Whether a reply is small enough to encode where it stands. Anything larger goes to
/// a worker, so it can never hold up other sessions on this thread.
fn encodes_inline(result: &DispatchResult) -> bool {
    let DispatchResult::Success(reply) = result else {
        return true;
    };
    match &reply.body {
        ReplyBody::Graph(graph) => {
            graph.nodes.len() <= INLINE_NODES
                && graph
                    .nodes
                    .iter()
                    .map(|node| match node {
                        Value::Bytes(data) | Value::Stream(data) | Value::Long(data) => data.len(),
                        Value::Unicode(text) => text.len(),
                        _ => 8,
                    })
                    .sum::<usize>()
                    <= INLINE_FRAME_BYTES
        }
        ReplyBody::EncodedGraph { encoded, .. } => encoded.len() <= INLINE_FRAME_BYTES,
        ReplyBody::Overlay { .. } => false,
        ReplyBody::Rows(rows) => rows.encoded_len_estimate() <= INLINE_FRAME_BYTES,
        _ => true,
    }
}
/// Anything over the budget is worth seeing, so the test log shows the real number
/// for each call that misses it and silence means every call met it.
/// Calls that return when another pilot answers (the stock `Invite` waits for the
/// invitee's Chat Invite box): their time is a person's, not the server's work.
const WAITS_ON_A_PILOT: &[(&str, &str)] = &[("LSC", "Invite")];
/// `retries` counts attempts refused by contention (another call holding the
/// pilot's publication), so a wait is told apart from slow work.
fn note_slow(target: &str, method: &str, elapsed: Duration, retries: u32) {
    if elapsed >= SLOW_CALL && !WAITS_ON_A_PILOT.contains(&(target, method)) {
        #[cfg(feature = "day-test")]
        if !crate::space::exercise::CALLS.sample(elapsed) {
            return;
        }
        let describe =
            |text: &str| -> String { text.chars().filter(|c| !c.is_control()).take(64).collect() };
        let waited = if retries > 0 {
            format!(" (waited out {retries} busy refusal(s))")
        } else {
            String::new()
        };
        eprintln!(
            "slow call: {} {} took {:.2} ms{waited}",
            describe(target),
            describe(method),
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
/// A call the server has no answer for is a gap worth seeing, so it goes in the
/// same log as handler failures rather than only reaching the client.
fn note_unavailable(result: &DispatchResult, target: &str, method: &str) {
    let unavailable = match result {
        DispatchResult::Rejected(error) => *error == PublicError::Unavailable,
        DispatchResult::Success(reply) => matches!(
            reply.body,
            ReplyBody::PublicError(PublicError::Unavailable)
        ),
        #[allow(unreachable_patterns)]
        _ => false,
    };
    if unavailable {
        let describe = |text: &str| -> String {
            text.chars().filter(|c| !c.is_control()).take(128).collect()
        };
        eprintln!(
            "unavailable call: {} {}",
            describe(target),
            describe(method)
        );
    }
}
/// A held reply's handler future, if the handler gave one.
fn take_deferred(result: &mut DispatchResult) -> Option<crate::service_registry::DeferredReply> {
    let DispatchResult::Success(reply) = result else { return None };
    match std::mem::replace(&mut reply.body, ReplyBody::NoReply) {
        ReplyBody::Deferred(later) => Some(later),
        body => {
            reply.body = body;
            None
        }
    }
}
/// A call's answer as frames: encoded inline when small, else on a worker, with
/// its share of the output pool when large.
async fn encode_answer(
    dispatcher: &Arc<Dispatcher>,
    result: DispatchResult,
    parsed: Parsed,
    identity: ReplyIdentity,
) -> Result<(OutboundFrames, ServiceReply, Option<OwnedSemaphorePermit>), DispatchError> {
    let table = Arc::clone(&dispatcher.table);
    let graph_limits = dispatcher.limits.graph;
    let max_frame = dispatcher.limits.max_frame_bytes;
    let (frames, reply) = if encodes_inline(&result) {
        encode_response(result, parsed, &table, graph_limits, identity, max_frame)?
    } else {
        dispatcher
            .work
            .submit_when_available(move || encode_response(result, parsed, &table, graph_limits, identity, max_frame))
            .await
            .map_err(|_| DispatchError::Busy)?
            .await
            .map_err(|_| DispatchError::WorkerFailed)??
    };
    let large = dispatcher.large_reply_share(&frames).await?;
    Ok((frames, reply, large))
}
/// A held reply's answer: it waits holding no dispatch
/// permit, only the connection's held slot and the session, bounded by the
/// handler's deadline; then it is encoded like any answer. Its response is outside
/// the connection's call sequence (the client matches replies by call ID), so it
/// has its own commit state.
async fn held_answer(
    dispatcher: Arc<Dispatcher>,
    session: Arc<LoginSession>,
    slot: OwnedSemaphorePermit,
    later: crate::service_registry::DeferredReply,
    parsed: Parsed,
    identity: ReplyIdentity,
) -> Result<PreparedResponse, DispatchError> {
    let result = match timeout(later.deadline, later.reply).await {
        Ok(reply) => handler_result(reply)?,
        Err(_) => {
            eprintln!("held reply to {} passed its deadline", parsed.method);
            DispatchResult::Rejected(PublicError::InternalError)
        }
    };
    let output = timeout(
        dispatcher.limits.handler_deadline,
        Arc::clone(&dispatcher.output_bytes).acquire_many_owned(dispatcher.output_weight),
    )
    .await
    .map_err(|_| DispatchError::Deadline)?
    .map_err(|_| DispatchError::Closed)?;
    let (frames, reply, large) = encode_answer(&dispatcher, result, parsed, identity).await?;
    drop(slot);
    Ok(PreparedResponse {
        frames,
        write_required: true,
        reply,
        held: None,
        _admitted: AdmittedSession {
            session,
            _admission: Admission { permit: None, settled: Arc::clone(&dispatcher.settled) },
        },
        _large_output: large,
        _output: output,
        state: Arc::new(AtomicU8::new(PENDING)),
        armed: true,
    })
}
fn handler_result(result: anyhow::Result<ServiceReply>) -> Result<DispatchResult, DispatchError> {
    match result {
        Ok(reply) => Ok(DispatchResult::Success(reply)),
        Err(error) if is_contention(&error) => Ok(DispatchResult::Rejected(PublicError::Busy)),
        // A snapshot can still be running in the market child. Report a
        // temporary refusal without feeding it back into retry_contention.
        Err(error) if error.is::<market_common::rpc::ReadTimeout>() => {
            eprintln!("market snapshot timeout: {error:#}");
            Ok(DispatchResult::Rejected(PublicError::Busy))
        }
        Err(error) => {
            // One failed call fails that call. The client gets a fixed message and
            // never the internal error chain, and its connection stays up, because
            // the target's client cannot reconnect once a session has been dropped.
            let detail: String = format!("{error:#}")
                .chars()
                .filter(|c| !c.is_control())
                .take(1024)
                .collect();
            eprintln!("handler failure: {detail}");
            Ok(DispatchResult::Rejected(PublicError::InternalError))
        }
    }
}
struct ReplyIdentity {
    client: u64,
    account: u64,
    session_id: u64,
}
fn encode_response(
    result: DispatchResult,
    parsed: Parsed,
    table: &[Vec<u8>],
    limits: Limits,
    identity: ReplyIdentity,
    max_frame: usize,
) -> Result<(OutboundFrames, ServiceReply), DispatchError> {
    let ReplyIdentity {
        client,
        account,
        session_id,
    } = identity;
    let limits = Limits {
        bytes: limits.bytes.min(max_frame),
        ..limits
    };
    let (mut result, payload, rejected) = match result {
        DispatchResult::Success(result) => {
            let rejected = matches!(
                result.body,
                ReplyBody::UserError(_) | ReplyBody::PublicError(_) | ReplyBody::CacheOk
            );
            let payload = match &result.body {
                ReplyBody::NoReply | ReplyBody::Deferred(_) => return Err(DispatchError::HandlerFailed),
                ReplyBody::Graph(graph) => encode_legacy(graph, limits),
                ReplyBody::EncodedGraph { encoded, .. } => {
                    if encoded.len() > limits.bytes {
                        return Err(DispatchError::HandlerFailed);
                    }
                    Ok(encoded.clone())
                }
                ReplyBody::UserError(error) => {
                    if result.session_change.is_some()
                        || result.commit.is_some()
                        || !result.object_references.is_empty()
                    {
                        return Err(DispatchError::HandlerFailed);
                    }
                    let graph = crucysian_protocol::exceptions::user_error_payload(*error)
                        .map_err(|_| DispatchError::HandlerFailed)?;
                    match graph.nodes.first() {
                        Some(Value::Bytes(bytes)) => Ok(bytes.clone()),
                        _ => return Err(DispatchError::HandlerFailed),
                    }
                }
                ReplyBody::PublicError(error) => {
                    if result.session_change.is_some()
                        || result.commit.is_some()
                        || !result.object_references.is_empty()
                    {
                        return Err(DispatchError::HandlerFailed);
                    }
                    let graph =
                        wrapped_payload(*error).map_err(|_| DispatchError::HandlerFailed)?;
                    match graph.nodes.first() {
                        Some(Value::Bytes(bytes)) => Ok(bytes.clone()),
                        _ => return Err(DispatchError::HandlerFailed),
                    }
                }
                ReplyBody::CacheOk => {
                    let graph = crucysian_protocol::exceptions::cache_ok_payload()
                        .map_err(|_| DispatchError::HandlerFailed)?;
                    match graph.nodes.first() {
                        Some(Value::Bytes(bytes)) => Ok(bytes.clone()),
                        _ => return Err(DispatchError::HandlerFailed),
                    }
                }
                ReplyBody::Overlay { base, extra, root } => {
                    encode_legacy_overlay(base.graph(), extra, *root, limits)
                }
                ReplyBody::Rows(rows) => rows
                    .encode(limits)
                    .map_err(|_| crucysian_protocol::Error::Limit("inventory rows")),
            }
            .map_err(|_| DispatchError::HandlerFailed)?;
            (result, payload, rejected)
        }
        DispatchResult::Rejected(error) => {
            let payload = wrapped_payload(error).map_err(|_| DispatchError::HandlerFailed)?;
            let Some(Value::Bytes(serialized)) = payload.nodes.first() else {
                return Err(DispatchError::HandlerFailed);
            };
            let serialized = serialized.clone();
            (ServiceReply::graph(Arc::new(payload)), serialized, true)
        }
    };
    let mut graph = Graph {
        root: 0,
        nodes: vec![
            Value::None,
            parsed
                .service
                .map(|service| Value::Bytes(service.into_bytes()))
                .unwrap_or(Value::None),
            Value::Int(client as i64),
            parsed.source_call,
            Value::Int(account as i64),
            Value::Bytes(payload),
        ],
    };
    let destination = Address::Client {
        client_id: 2,
        call_id: 3,
        service: 0,
    };
    let source = match parsed.destination {
        Destination::Node { node, call } => {
            let n = graph.nodes.len();
            graph.nodes.push(node);
            let c = graph.nodes.len();
            graph.nodes.push(call);
            Address::Node {
                node_id: n,
                service: 1,
                call_id: c,
            }
        }
        Destination::Any { call } => {
            let c = graph.nodes.len();
            graph.nodes.push(call);
            Address::Any {
                service: 1,
                call_id: c,
            }
        }
    };
    let body = if rejected {
        let tuple = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![5]));
        let original_command = graph.nodes.len();
        graph.nodes.push(Value::Int(6));
        let code = graph.nodes.len();
        graph.nodes.push(Value::Int(
            crucysian_protocol::macho::ERROR_WRAPPED_EXCEPTION,
        ));
        Body::ErrorResponse {
            original_command,
            code,
            payload: tuple,
        }
    } else {
        Body::CallResponse { payload: 5 }
    };
    let oob = if result.object_references.is_empty() {
        0
    } else {
        let mut references = Vec::with_capacity(result.object_references.len());
        for (object, reference) in &result.object_references {
            let object_id = graph.nodes.len();
            graph.nodes.push(Value::Bytes(object.as_bytes().to_vec()));
            let ref_id = graph.nodes.len();
            graph.nodes.push(Value::Int(
                i64::try_from(*reference).map_err(|_| DispatchError::HandlerFailed)?,
            ));
            references.push(crucysian_protocol::object_refs::OidEntry { object_id, ref_id });
        }
        let extra = crucysian_protocol::object_refs::build_oid_oob(
            &graph,
            None,
            &references,
            &[],
            table,
            limits,
            64,
        )
        .map_err(|_| DispatchError::HandlerFailed)?;
        graph.nodes.extend(extra.nodes);
        extra.root
    };
    graph.root = Packet {
        source,
        destination,
        user_id: 4,
        body,
        oob,
        context_key: 0,
    }
    .append(&mut graph, table, limits)
    .map_err(|_| DispatchError::HandlerFailed)?;
    let wire = encode_legacy(&graph, limits).map_err(|_| DispatchError::HandlerFailed)?;
    if wire.len() > max_frame {
        return Err(DispatchError::HandlerFailed);
    }
    let before = result.pre_session_change.take();
    if before.as_ref().is_some_and(|event| {
        result.session_change.is_none() || event.frame.is_empty() || event.frame.len() > max_frame
    }) {
        return Err(DispatchError::HandlerFailed);
    }
    let frames = match result.session_change.take() {
        None if result.pre_response.is_empty() => OutboundFrames::One(wire),
        None => {
            let events = std::mem::take(&mut result.pre_response);
            if events.iter().any(|event| event.is_empty() || event.len() > max_frame) {
                return Err(DispatchError::HandlerFailed);
            }
            OutboundFrames::Preceded {
                events,
                response: wire,
            }
        }
        Some(notification) => {
            validate_transition_notification(&notification, table, client, account, session_id)?;
            let remaining = max_frame
                .checked_sub(wire.len())
                .ok_or(DispatchError::HandlerFailed)?;
            let notification = encode_legacy(
                &notification,
                Limits {
                    bytes: limits.bytes.min(remaining),
                    ..limits
                },
            )
            .map_err(|_| DispatchError::HandlerFailed)?;
            if notification
                .len()
                .checked_add(wire.len())
                .is_none_or(|n| n > max_frame)
            {
                return Err(DispatchError::HandlerFailed);
            }
            let events = std::mem::take(&mut result.pre_response);
            if events.iter().any(|event| event.is_empty() || event.len() > max_frame) {
                return Err(DispatchError::HandlerFailed);
            }
            OutboundFrames::Transition {
                before,
                notification,
                events,
                response: wire,
            }
        }
    };
    Ok((frames, result))
}

fn validate_transition_notification(
    graph: &Graph,
    table: &[Vec<u8>],
    client: u64,
    account: u64,
    session_id: u64,
) -> Result<(), DispatchError> {
    if graph.nodes.len() > 512 {
        return Err(DispatchError::HandlerFailed);
    }
    let packet =
        Packet::view(graph, graph.root, table).map_err(|_| DispatchError::HandlerFailed)?;
    let Address::Node {
        node_id,
        service,
        call_id,
    } = packet.source
    else {
        return Err(DispatchError::HandlerFailed);
    };
    let is_none = |id| matches!(graph.nodes.get(id), Some(Value::None));
    if graph.nodes.get(node_id).and_then(unsigned) != Some(client % 10_000_000_000)
        || !is_none(service)
        || !is_none(call_id)
    {
        return Err(DispatchError::HandlerFailed);
    }
    let Address::Client {
        client_id,
        service,
        call_id,
    } = packet.destination
    else {
        return Err(DispatchError::HandlerFailed);
    };
    let Body::SessionChange { sid, .. } = packet.body else {
        return Err(DispatchError::HandlerFailed);
    };
    if graph.nodes.get(client_id).and_then(unsigned) != Some(client)
        || graph.nodes.get(packet.user_id).and_then(unsigned) != Some(account)
        || graph.nodes.get(sid).and_then(unsigned) != Some(session_id)
        || !is_none(service)
        || !is_none(call_id)
        || !is_none(packet.context_key)
        || !(is_none(packet.oob)
            || matches!(graph.nodes.get(packet.oob), Some(Value::Dict(entries)) if entries.is_empty()))
    {
        return Err(DispatchError::HandlerFailed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account_service::{AccountLimits, AccountPolicy, AccountService},
        character_selection::CharacterSelectionHandler,
        gps::{AccountRequest, PasswordEvidence},
        login::{LoginHost, LoginRegistry},
        service_registry::{
            HandlerFuture, MethodRegistration, RegistryLimits, ReplyCommit, ReplyFuture,
            ServiceHandler, ServiceRegistration,
        },
        transport::HandshakeHost,
    };
    use crucysian_domain::roles::{ROLE_LOGIN, ROLE_SERVICE};
    use crucysian_protocol::rpc::decode_service_response;
    use crucysian_storage::Storage;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroize::Zeroizing;

    #[test]
    fn late_client_callback_is_ignored_only_for_exact_authenticated_address() -> anyhow::Result<()>
    {
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Int(100),
                Value::Bytes(b"LSC".to_vec()),
                Value::Int(42),
                Value::Int(5),
                Value::Int(7),
            ],
        };
        graph.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 0,
                service: 2,
            },
            destination: Address::Node {
                node_id: 3,
                service: 0,
                call_id: 4,
            },
            user_id: 5,
            body: Body::CallResponse { payload: 0 },
            oob: 0,
            context_key: 0,
        }
        .append(&mut graph, &[], Limits::default())?;
        let bytes = encode_legacy(&graph, Limits::default())?;
        let parsed = parse_request(bytes.clone(), &[], Limits::default(), 42, 100, 7)?;
        assert!(parsed.is_notification());
        assert!(parse_request(bytes.clone(), &[], Limits::default(), 42, 101, 7).is_err());
        assert!(parse_request(bytes.clone(), &[], Limits::default(), 42, 100, 8).is_err());
        assert!(parse_request(bytes, &[], Limits::default(), 43, 100, 7).is_err());
        Ok(())
    }

    struct Handler {
        calls: AtomicUsize,
        business: AtomicUsize,
        block: Option<Arc<Semaphore>>,
    }
    impl ServiceHandler for Handler {
        fn call<'a>(
            &'a self,
            _: &'a LoginSession,
            request: &'a ServiceRequest,
        ) -> HandlerFuture<'a> {
            Box::pin(async move {
                if let Some(id) = request.kwargs() {
                    let Value::Dict(pairs) = &request.graph().nodes[id] else {
                        anyhow::bail!("bad keywords")
                    };
                    for &(key, value) in pairs {
                        match &request.graph().nodes[key] {
                            Value::Bytes(key)
                                if key == b"business"
                                    && request.graph().nodes[value] == Value::Int(17) =>
                            {
                                self.business.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => anyhow::bail!("unexpected keyword"),
                        }
                    }
                }
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(gate) = &self.block {
                    gate.acquire().await?.forget();
                }
                Ok(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::Int(42)],
                }))
            })
        }
    }
    #[test]
    fn ping_requires_bounded_times_authenticated_source_and_ping_only_any_route() {
        fn frame(body: Body, source: i64, times: Value) -> Vec<u8> {
            let mut graph = Graph {
                root: 0,
                nodes: vec![Value::None, Value::Int(source), Value::Int(9), times],
            };
            graph.root = Packet {
                source: Address::Client {
                    client_id: 1,
                    call_id: 2,
                    service: 0,
                },
                destination: Address::Any {
                    service: 0,
                    call_id: 0,
                },
                user_id: 0,
                body,
                oob: 0,
                context_key: 0,
            }
            .append(&mut graph, &[], Limits::default())
            .unwrap();
            encode_legacy(&graph, Limits::default()).unwrap()
        }
        let parse = |wire| parse_request(wire, &[], Limits::default(), 1, 10, 20);
        assert!(
            parse(frame(
                Body::PingRequest { times: 3 },
                0,
                Value::List(vec![])
            ))
            .is_ok()
        );
        // The target's handler appends to a list; an explicit None is not an
        // empty trace and must never be silently converted to one.
        assert!(matches!(
            parse(frame(Body::PingRequest { times: 3 }, 0, Value::None)),
            Err(DispatchError::InvalidRequest {
                stage: RequestStage::Payload,
                ..
            })
        ));
        assert!(matches!(
            parse(frame(
                Body::PingRequest { times: 3 },
                11,
                Value::List(vec![])
            )),
            Err(DispatchError::InvalidRequest {
                stage: RequestStage::Source,
                ..
            })
        ));
        assert!(
            parse(frame(
                Body::PingRequest { times: 3 },
                0,
                Value::List(vec![0; 63])
            ))
            .is_err()
        );
        assert!(
            parse(frame(
                Body::PingResponse { times: 3 },
                0,
                Value::List(vec![])
            ))
            .is_err()
        );
        assert!(matches!(
            parse(frame(
                Body::CallRequest { payload: Some(3) },
                0,
                Value::List(vec![])
            )),
            Err(DispatchError::InvalidRequest {
                stage: RequestStage::Destination,
                ..
            })
        ));
    }
    fn make_registry(handler: Arc<Handler>) -> Arc<ServiceRegistry> {
        registry_for(handler)
    }
    fn registry_for(handler: Arc<dyn ServiceHandler>) -> Arc<ServiceRegistry> {
        let service = ServiceRegistration {
            name: "machoNet".into(),
            route: None,
            methods: vec![
                MethodRegistration {
                    name: "Run".into(),
                    roles: ROLE_LOGIN,
                    implementation_revision: [1; 32],
                    handler: handler.clone(),
                },
                MethodRegistration {
                    name: "Admin".into(),
                    roles: ROLE_SERVICE,
                    implementation_revision: [2; 32],
                    handler,
                },
            ],
        };
        Arc::new(
            ServiceRegistry::new(
                1,
                vec![service],
                RegistryLimits {
                    services: 2,
                    methods_per_service: 4,
                    total_methods: 4,
                    identifier_bytes: 64,
                    route_bytes: 64,
                },
            )
            .unwrap(),
        )
    }

    struct CommitToken {
        committed: Arc<AtomicUsize>,
        aborted: Arc<AtomicUsize>,
        finished: bool,
    }
    impl ReplyCommit for CommitToken {
        fn commit(mut self: Box<Self>) {
            self.finished = true;
            self.committed.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Drop for CommitToken {
        fn drop(&mut self) {
            if !self.finished {
                self.aborted.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    struct CommitHandler {
        committed: Arc<AtomicUsize>,
        aborted: Arc<AtomicUsize>,
    }
    impl ServiceHandler for CommitHandler {
        fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
            Box::pin(async { anyhow::bail!("use transactional reply") })
        }
        fn call_reply<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> ReplyFuture<'a> {
            Box::pin(async move {
                Ok(ServiceReply {
                    body: ReplyBody::Graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(42)],
                    })),
                    session_change: None,
                    pre_session_change: None,
                    pre_response: Vec::new(),
                    commit: Some(Box::new(CommitToken {
                        committed: Arc::clone(&self.committed),
                        aborted: Arc::clone(&self.aborted),
                        finished: false,
                    })),
                    _hold: None,
                    object_references: Vec::new(),
                })
            })
        }
    }
    /// Answers once its gate opens (a held reply, as AddTarget's).
    struct HeldHandler {
        gate: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    impl ServiceHandler for HeldHandler {
        fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
            Box::pin(async { anyhow::bail!("use transactional reply") })
        }
        fn call_reply<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> ReplyFuture<'a> {
            let gate = self.gate.lock().unwrap().take();
            Box::pin(async move {
                let gate = gate.ok_or_else(|| anyhow::anyhow!("one call"))?;
                Ok(ServiceReply::deferred(
                    async move {
                        gate.await?;
                        Ok(ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::Int(7)] })))
                    },
                    Duration::from_secs(5),
                ))
            })
        }
    }
    fn table() -> Arc<Vec<Vec<u8>>> {
        Arc::new((0..195).map(|i| format!("test-{i}").into_bytes()).collect())
    }
    fn limits(deadline: Duration) -> DispatchLimits {
        DispatchLimits {
            max_inflight: 1,
            max_frame_bytes: 1024 * 1024,
            handler_deadline: deadline,
            graph: Limits::default(),
            request: Limits::default(),
        }
    }
    fn request_frame(
        source: Value,
        user: Value,
        context: Value,
        destination: Value,
        method: &str,
    ) -> Vec<u8> {
        request_frame_with_business(source, user, context, destination, method, false)
    }
    fn request_frame_with_business(
        source: Value,
        user: Value,
        context: Value,
        destination: Value,
        method: &str,
        business: bool,
    ) -> Vec<u8> {
        let mut inner = Graph {
            root: 4,
            nodes: vec![
                Value::Int(1),
                Value::Bytes(method.as_bytes().to_vec()),
                Value::Tuple(vec![]),
                Value::Dict(vec![(5, 6)]),
                Value::Tuple(vec![0, 1, 2, 3]),
                Value::Bytes(b"machoVersion".to_vec()),
                Value::Int(1),
            ],
        };
        if business {
            inner.nodes.push(Value::Bytes(b"business".to_vec()));
            inner.nodes.push(Value::Int(17));
            inner.nodes[3] = Value::Dict(vec![(5, 6), (7, 8)]);
        }
        let payload = encode_legacy(&inner, Limits::default()).unwrap();
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                source,
                Value::Long(vec![1, 0, 0, 0, 0, 0, 0, 0x80, 0]),
                user,
                context,
                destination,
                Value::Bytes(b"machoNet".to_vec()),
                Value::Int(0),
                Value::Bytes(payload),
                Value::Tuple(vec![7, 8]),
            ],
        };
        graph.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 2,
                service: 0,
            },
            destination: Address::Node {
                node_id: 5,
                service: 6,
                call_id: 0,
            },
            user_id: 3,
            body: Body::CallRequest { payload: Some(9) },
            oob: 0,
            context_key: 4,
        }
        .append(&mut graph, &[], Limits::default())
        .unwrap();
        encode_legacy(&graph, Limits::default()).unwrap()
    }
    fn request(method: &str) -> Vec<u8> {
        request_frame(
            Value::Int(0),
            Value::None,
            Value::None,
            Value::Int(1),
            method,
        )
    }
    #[test]
    fn prepared_payload_keeps_wire_identity_fence_and_frame_budget() {
        let graph = Arc::new(Graph { root: 0, nodes: vec![Value::Bytes(vec![7; 256])] });
        let payload = encode_legacy(&graph, Limits::default()).unwrap();
        let guard = Arc::new(());
        let prepared = ServiceReply::guarded_encoded_graph(Arc::clone(&graph), payload.clone(), Arc::clone(&guard));
        let encode = |reply, budget| encode_response(
            DispatchResult::Success(reply),
            parse_request(request("Run"), &[], Limits::default(), 1, 10_000_000_001, 9).unwrap(),
            &[], Limits::default(),
            ReplyIdentity { client: 10_000_000_001, account: 9, session_id: 17 }, budget,
        );
        let (ordinary_frames, _) = encode(ServiceReply::graph(Arc::clone(&graph)), 1024 * 1024).unwrap();
        let (prepared_frames, held) = encode(prepared, 1024 * 1024).unwrap();
        assert_eq!(ordinary_frames.iter().collect::<Vec<_>>(), prepared_frames.iter().collect::<Vec<_>>());
        assert_eq!(Arc::strong_count(&guard), 2);
        drop(held);
        assert_eq!(Arc::strong_count(&guard), 1);
        let oversized = ServiceReply::guarded_encoded_graph(graph, payload.clone(), Arc::clone(&guard));
        assert!(encode(oversized, payload.len() - 1).is_err());
        assert_eq!(Arc::strong_count(&guard), 1);
    }
    #[test]
    fn typed_gameplay_rejections_are_correlated_wrapped_errors_without_state_publication() {
        use crucysian_protocol::exceptions::{UserError, UserErrorArgs, UserErrorCode};
        let user = UserError::new(UserErrorCode::QueueTooLong, UserErrorArgs::None).unwrap();
        for (reply, expected) in [
            (
                ServiceReply::user_error(user),
                b"ccp_exceptions.UserError".as_slice(),
            ),
            (
                ServiceReply::public_error(PublicError::Busy),
                b"exceptions.RuntimeError".as_slice(),
            ),
        ] {
            let parsed =
                parse_request(request("Run"), &[], Limits::default(), 1, 10_000_000_001, 9)
                    .unwrap();
            let (frames, reply) = encode_response(
                DispatchResult::Success(reply),
                parsed,
                &[],
                Limits::default(),
                ReplyIdentity {
                    client: 10_000_000_001,
                    account: 9,
                    session_id: 17,
                },
                1024 * 1024,
            )
            .unwrap();
            assert!(matches!(&frames, OutboundFrames::One(_)));
            assert!(
                reply.commit.is_none()
                    && reply.session_change.is_none()
                    && reply.object_references.is_empty()
            );
            let graph = decode(frames.iter().next().unwrap(), Limits::default()).unwrap();
            let packet = Packet::view(&graph, graph.root, &[]).unwrap();
            assert_eq!(unsigned(&graph.nodes[packet.user_id]), Some(9));
            let Body::ErrorResponse {
                original_command,
                code,
                payload,
            } = packet.body
            else {
                panic!("rejection must not be a successful call response");
            };
            assert_eq!(graph.nodes[original_command], Value::Int(6));
            assert_eq!(
                graph.nodes[code],
                Value::Int(crucysian_protocol::macho::ERROR_WRAPPED_EXCEPTION)
            );
            let Value::Tuple(items) = &graph.nodes[payload] else {
                panic!("wrapped error tuple");
            };
            let Value::Bytes(bytes) = &graph.nodes[items[0]] else {
                panic!("serialized exception");
            };
            let error = decode(bytes, Limits::default()).unwrap();
            assert!(
                error
                    .nodes
                    .iter()
                    .any(|node| matches!(node,Value::Global(name) if name==expected))
            );
        }
        for error in [
            crucysian_storage::Error::PublicationBusy,
            crucysian_storage::Error::PendingDogmaTransition,
        ] {
            assert!(is_contention(&anyhow::Error::new(error).context("attempt")));
        }
        for error in [
            crucysian_storage::Error::PublicationBusy,
            crucysian_storage::Error::PendingDogmaTransition,
        ] {
            assert!(matches!(
                handler_result(Err(anyhow::Error::new(error).context("private diagnostic"))),
                Ok(DispatchResult::Rejected(PublicError::Busy))
            ));
        }
        assert!(matches!(
            handler_result(Err(anyhow::Error::new(
                crate::blocking_work::BlockingWorkError::Busy
            )
            .context("private diagnostic"))),
            Ok(DispatchResult::Rejected(PublicError::Busy))
        ));
        assert!(matches!(
            handler_result(Err(anyhow::Error::new(
                crate::blocking_work::BlockingWorkError::WorkerFailed
            ))),
            Ok(DispatchResult::Rejected(PublicError::InternalError))
        ));
        let timeout = anyhow::Error::new(market_common::rpc::ReadTimeout).context("GetOrders");
        assert!(!is_contention(&timeout));
        assert!(matches!(
            handler_result(Err(timeout)),
            Ok(DispatchResult::Rejected(PublicError::Busy))
        ));
        // One failed call fails that call, and its private detail stays local.
        assert!(matches!(
            handler_result(Err(anyhow::Error::new(crucysian_storage::Error::Invalid(
                "private diagnostic"
            )))),
            Ok(DispatchResult::Rejected(PublicError::InternalError))
        ));
    }

    fn any_request(method: &str) -> Vec<u8> {
        let mut graph = decode(&request(method), Limits::default()).unwrap();
        let mut packet = Packet::view(&graph, graph.root, &[]).unwrap();
        let Address::Node {
            service, call_id, ..
        } = packet.destination
        else {
            unreachable!()
        };
        packet.destination = Address::Any { service, call_id };
        graph.root = packet.append(&mut graph, &[], Limits::default()).unwrap();
        encode_legacy(&graph, Limits::default()).unwrap()
    }
    /// A fresh account per session: one account holds one connection.
    async fn session(host: &LoginHost, peer: std::net::SocketAddr) -> LoginSession {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let pilot = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        host.authenticate(
            peer,
            AccountRequest {
                username: format!("pilot{pilot}"),
                was_unicode: true,
                raw_username: None,
                password: PasswordEvidence::Plaintext(Zeroizing::new("pass".into())),
                language: "EN".into(),
                affiliate_id: 0,
            },
        )
        .await
        .unwrap()
        .unwrap()
        .session
    }
    fn host(root: &std::path::Path) -> (Storage, AccountService, LoginHost, std::net::SocketAddr) {
        let storage = Storage::open(root.join("auth.sqlite"), 4).unwrap();
        let peer = "127.0.0.1:26000".parse().unwrap();
        let accounts = AccountService::new(
            storage.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 2,
            },
        )
        .unwrap();
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(4, 1).unwrap(),
            table(),
            None,
        );
        (storage, accounts, host, peer)
    }
    #[tokio::test]
    async fn a_held_reply_frees_its_permit_and_is_written_when_answered() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let (open, gate) = tokio::sync::oneshot::channel();
        let handler = Arc::new(HeldHandler { gate: std::sync::Mutex::new(Some(gate)) });
        let dispatcher =
            Dispatcher::new(registry_for(handler), table(), BlockingWork::new(1).unwrap(), 1, limits(Duration::from_secs(2)))
                .unwrap();
        let mut connection = dispatcher.connection(session(&host, peer).await).unwrap();
        let mut prepared = connection.prepare(request("Run")).await.unwrap();
        // Nothing is written for the call itself, and committing it frees its
        // permit: the connection takes its next call while the answer waits.
        assert!(!prepared.requires_write());
        let held = prepared.take_held().expect("held answer");
        prepared.commit();
        assert_eq!(dispatcher.permits.available_permits(), 1);
        let held = tokio::spawn(held);
        let next = connection.prepare(request("Run")).await.unwrap();
        next.commit();
        open.send(()).unwrap();
        let mut answer = held.await.unwrap().unwrap();
        assert!(answer.requires_write() && !answer.take_bytes().is_empty());
        answer.commit();
        assert_eq!(dispatcher.permits.available_permits(), 1);
        drop(connection);
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown()).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn prepared_reply_reserves_admission_and_commits_once_or_closes_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let committed = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CommitHandler {
            committed: Arc::clone(&committed),
            aborted: Arc::clone(&aborted),
        });
        let dispatcher = Dispatcher::new(
            registry_for(handler),
            table(),
            BlockingWork::new(1).unwrap(),
            1,
            limits(Duration::from_secs(2)),
        )
        .unwrap();
        let mut first = dispatcher.connection(session(&host, peer).await).unwrap();
        let prepared = first.prepare(request("Run")).await.unwrap();
        assert_eq!(dispatcher.permits.available_permits(), 0);
        assert!(matches!(
            first.prepare(request("Run")).await,
            Err(DispatchError::Busy)
        ));
        let mut other = dispatcher.connection(session(&host, peer).await).unwrap();
        assert!(matches!(
            other.prepare(request("Run")).await,
            Err(DispatchError::Busy)
        ));
        assert_eq!(committed.load(Ordering::SeqCst), 0);
        drop(prepared);
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        assert_eq!(dispatcher.permits.available_permits(), 1);
        assert!(matches!(
            first.prepare(request("Run")).await,
            Err(DispatchError::Closed)
        ));

        let mut next = dispatcher.connection(session(&host, peer).await).unwrap();
        let mut prepared = next.prepare(request("Run")).await.unwrap();
        assert!(!prepared.take_bytes().is_empty());
        prepared.commit(); // caller has acknowledged the completed full write
        assert_eq!(committed.load(Ordering::SeqCst), 1);
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        let prepared = next.prepare(request("Run")).await.unwrap();
        drop(next); // connection closed before write acknowledgement
        prepared.commit();
        assert_eq!(committed.load(Ordering::SeqCst), 1);
        assert_eq!(aborted.load(Ordering::SeqCst), 2);
        drop(first);
        drop(other);
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[cfg(feature = "publish")]
    #[tokio::test]
    #[ignore = "decodes the installed client's bulk data: minutes in a debug build"]
    async fn real_bulk_overlay_dispatches_with_complete_registration_and_committed_cursor() {
        use crate::{
            bulk_publication::tests::fixture_with_empty,
            bulk_service::{BulkBaseline, BulkService},
            bulk_transfer::{BulkTransfers, TransferLimits},
        };
        let temp = tempfile::tempdir().unwrap();
        let fixture_dir = temp.path().join("fixture");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        let (authority, _, _, _, proof) = fixture_with_empty(&fixture_dir).unwrap();
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof)).unwrap());
        let work = BlockingWork::new(2).unwrap();
        let transfers = BulkTransfers::prepare(
            Arc::clone(&baseline),
            work.clone(),
            TransferLimits {
                decode_bytes: 4 * 1024 * 1024,
                cached_sources: 1,
                active_sets: 4,
                waiters: 8,
                expiry: Duration::from_secs(30),
                fragment: Limits::default(),
            },
        )
        .unwrap();
        let service = Arc::new(
            BulkService::new(
                Arc::clone(&baseline),
                table().as_ref().clone().into(),
                work.clone(),
            )
            .unwrap()
            .with_transfers(Arc::clone(&transfers))
            .unwrap(),
        );
        let registry = Arc::new(
            ServiceRegistry::new(
                1,
                vec![service.registration(None, ROLE_LOGIN, [9; 32])],
                RegistryLimits {
                    services: 2,
                    methods_per_service: 8,
                    total_methods: 8,
                    identifier_bytes: 64,
                    route_bytes: 64,
                },
            )
            .unwrap(),
        );
        let dispatcher =
            Dispatcher::new(registry, table(), work, 1, limits(Duration::from_secs(3))).unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let mut conn = dispatcher.connection(session(&host, peer).await).unwrap();
        let make_request = |method: &str, args: Vec<Value>| {
            let mut outer = decode(&request(method), Limits::default()).unwrap();
            let packet = Packet::view(&outer, outer.root, &[]).unwrap();
            let Address::Node { service, .. } = packet.destination else {
                panic!("destination")
            };
            let Body::CallRequest {
                payload: Some(wrapper),
            } = packet.body
            else {
                panic!("request wrapper")
            };
            let Value::Tuple(parts) = &outer.nodes[wrapper] else {
                panic!("request wrapper tuple")
            };
            let payload_id = parts[1];
            let Value::Bytes(payload) = &outer.nodes[payload_id] else {
                panic!("request payload")
            };
            let mut inner = decode(payload, Limits::default()).unwrap();
            let Value::Tuple(fields) = &inner.nodes[inner.root] else {
                panic!("service request")
            };
            let args_id = fields[2];
            let mut ids = Vec::new();
            for arg in args {
                ids.push(inner.nodes.len());
                inner.nodes.push(arg);
            }
            inner.nodes[args_id] = Value::Tuple(ids);
            outer.nodes[service] = Value::Bytes(b"bulkMgr".to_vec());
            outer.nodes[payload_id] =
                Value::Bytes(encode_legacy(&inner, Limits::default()).unwrap());
            encode_legacy(&outer, Limits::default()).unwrap()
        };
        let mut first = conn
            .prepare(make_request("GetFullFiles", vec![Value::None]))
            .await
            .unwrap();
        let outer = decode(&first.take_bytes(), Limits::default()).unwrap();
        let packet = Packet::view(&outer, outer.root, &[]).unwrap();
        let Body::CallResponse { payload } = packet.body else {
            panic!("first response")
        };
        let inner = decode_service_response(&outer, payload, &[], Limits::default()).unwrap();
        let Value::Tuple(fields) = &inner.nodes[inner.root] else {
            panic!("first result")
        };
        assert_eq!(fields.len(), 5);
        let Value::Int(set) = inner.nodes[fields[3]] else {
            panic!("set identity")
        };
        assert!(matches!(
            conn.prepare(make_request(
                "GetFullFilesChunk",
                vec![Value::Int(set), Value::Int(1)]
            ))
            .await,
            Err(DispatchError::Busy)
        ));
        first.commit();
        let mut second = conn
            .prepare(make_request(
                "GetFullFilesChunk",
                vec![Value::Int(set), Value::Int(1)],
            ))
            .await
            .unwrap();
        let outer = decode(&second.take_bytes(), Limits::default()).unwrap();
        let packet = Packet::view(&outer, outer.root, &[]).unwrap();
        let Body::CallResponse { payload } = packet.body else {
            panic!("second response")
        };
        let inner = decode_service_response(&outer, payload, &[], Limits::default()).unwrap();
        assert!(matches!(&inner.nodes[inner.root], Value::Tuple(fields) if fields.len() == 2));
        second.commit();
        drop(conn);
        dispatcher.shutdown(Duration::from_secs(1)).await.unwrap();
        drop(dispatcher);
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
        drop(transfers);
        drop(baseline);
        tokio::task::spawn_blocking(move || authority.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn byte_weighted_output_reservation_waits_until_write_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let handler = Arc::new(Handler {
            calls: AtomicUsize::new(0),
            business: AtomicUsize::new(0),
            block: None,
        });
        let mut bounds = limits(Duration::from_secs(3));
        bounds.max_inflight = 2;
        let budget = Dispatcher::output_cost(bounds).unwrap();
        let dispatcher = Dispatcher::new_with_output_budget(
            make_registry(handler.clone()),
            table(),
            BlockingWork::new(2).unwrap(),
            1,
            bounds,
            budget,
        )
        .unwrap();
        let mut first = dispatcher.connection(session(&host, peer).await).unwrap();
        let mut second = dispatcher.connection(session(&host, peer).await).unwrap();
        let prepared = first.prepare(request("Run")).await.unwrap();
        let mut pending = Box::pin(second.prepare(request("Run")));
        assert!(
            timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
        prepared.commit();
        let prepared = timeout(Duration::from_secs(2), &mut pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(handler.calls.load(Ordering::SeqCst), 2);
        prepared.commit();
        drop(pending);
        drop(first);
        drop(second);
        dispatcher.shutdown(Duration::from_secs(1)).await.unwrap();
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn authenticated_dispatch_binds_identity_and_roles_and_preserves_call_id() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let handler = Arc::new(Handler {
            calls: AtomicUsize::new(0),
            business: AtomicUsize::new(0),
            block: None,
        });
        let dispatcher = Dispatcher::new(
            make_registry(handler.clone()),
            table(),
            BlockingWork::new(1).unwrap(),
            1,
            limits(Duration::from_secs(2)),
        )
        .unwrap();
        let login = session(&host, peer).await;
        let expected_client = login.client_id();
        let expected_user = login.account().id;
        let mut conn = dispatcher.connection(login).unwrap();
        let bytes = conn.dispatch(request("Run")).await.unwrap();
        let graph = decode(&bytes, Limits::default()).unwrap();
        let packet = Packet::view(&graph, graph.root, &[]).unwrap();
        let Address::Client {
            client_id, call_id, ..
        } = packet.destination
        else {
            panic!("client destination")
        };
        assert_eq!(unsigned(&graph.nodes[client_id]), Some(expected_client));
        assert_eq!(
            graph.nodes[call_id],
            Value::Long(vec![1, 0, 0, 0, 0, 0, 0, 0x80, 0])
        );
        assert_eq!(unsigned(&graph.nodes[packet.user_id]), Some(expected_user));
        let result = decode_service_response(
            &graph,
            match packet.body {
                Body::CallResponse { payload } => payload,
                _ => panic!("response"),
            },
            &[],
            Limits::default(),
        )
        .unwrap();
        assert_eq!(result.nodes[result.root], Value::Int(42));
        let bytes = conn.dispatch(any_request("Run")).await.unwrap();
        let graph = decode(&bytes, Limits::default()).unwrap();
        assert!(matches!(
            Packet::view(&graph, graph.root, &[]).unwrap().source,
            Address::Any { .. }
        ));
        let extra = request_frame_with_business(
            Value::Int(0),
            Value::None,
            Value::None,
            Value::Int(1),
            "Run",
            true,
        );
        conn.dispatch(extra).await.unwrap();
        assert_eq!(handler.business.load(Ordering::SeqCst), 1);
        for (method, expected) in [
            ("Admin", b"Permission denied".as_slice()),
            ("Missing", b"Service unavailable".as_slice()),
        ] {
            let bytes = conn.dispatch(request(method)).await.unwrap();
            let graph = decode(&bytes, Limits::default()).unwrap();
            let packet = Packet::view(&graph, graph.root, &[]).unwrap();
            let Address::Client {
                client_id, call_id, ..
            } = packet.destination
            else {
                panic!("client destination")
            };
            assert_eq!(unsigned(&graph.nodes[client_id]), Some(expected_client));
            assert_eq!(
                graph.nodes[call_id],
                Value::Long(vec![1, 0, 0, 0, 0, 0, 0, 0x80, 0])
            );
            assert_eq!(unsigned(&graph.nodes[packet.user_id]), Some(expected_user));
            let Body::ErrorResponse {
                original_command,
                code,
                payload,
            } = packet.body
            else {
                panic!("error response")
            };
            assert_eq!(graph.nodes[original_command], Value::Int(6));
            assert_eq!(
                graph.nodes[code],
                Value::Int(crucysian_protocol::macho::ERROR_WRAPPED_EXCEPTION)
            );
            let Value::Tuple(items) = &graph.nodes[payload] else {
                panic!("exception tuple")
            };
            assert_eq!(items.len(), 1);
            let Value::Bytes(blob) = &graph.nodes[items[0]] else {
                panic!("exception stream")
            };
            assert!(blob.windows(expected.len()).any(|part| part == expected));
            let exception = decode(blob, Limits::default()).unwrap();
            assert!(matches!(
                exception.nodes[exception.root],
                Value::Reduce { .. }
            ));
        }
        let mut unknown = decode(&request("Run"), Limits::default()).unwrap();
        let name = unknown
            .nodes
            .iter_mut()
            .find(|value| matches!(value, Value::Bytes(bytes) if bytes == b"machoNet"))
            .unwrap();
        *name = Value::Bytes(b"missingService".to_vec());
        let wire = conn
            .dispatch(encode_legacy(&unknown, Limits::default()).unwrap())
            .await
            .unwrap();
        let decoded = decode(&wire, Limits::default()).unwrap();
        assert!(matches!(
            Packet::view(&decoded, decoded.root, &[]).unwrap().body,
            Body::ErrorResponse { .. }
        ));
        conn.dispatch(request("Run")).await.unwrap();
        assert_eq!(handler.calls.load(Ordering::SeqCst), 4);
        let rejected = conn.prepare(request("Admin")).await.unwrap();
        assert_eq!(dispatcher.permits.available_permits(), 0);
        rejected.commit();
        assert_eq!(dispatcher.permits.available_permits(), 1);
        // An unwritten rejection must close the sequencer, just as an unwritten
        // successful reply does; no subsequent call may pass it.
        drop(conn.prepare(request("Admin")).await.unwrap());
        assert_eq!(
            conn.dispatch(request("Run")).await,
            Err(DispatchError::Closed)
        );
        drop(conn);
        dispatcher.shutdown(Duration::from_secs(1)).await.unwrap();
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn actual_character_handler_accepts_target_default_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let login = session(&host, peer).await;
        let account_id = login.account().id;
        let db = storage.clone();
        tokio::task::spawn_blocking(move || db.create_character(42, account_id, "Pilot".into()))
            .await
            .unwrap()
            .unwrap();
        let work = BlockingWork::new(2).unwrap();
        let handler = Arc::new(
            CharacterSelectionHandler::new(
                storage.clone(),
                work.clone(),
                table().as_slice().into(),
            )
            .unwrap(),
        );
        let registry = Arc::new(
            ServiceRegistry::new(
                1,
                vec![ServiceRegistration {
                    name: "charUnboundMgr".into(),
                    route: None,
                    methods: vec![MethodRegistration {
                        name: "GetCharactersToSelect".into(),
                        roles: ROLE_LOGIN,
                        implementation_revision: [1; 32],
                        handler,
                    }],
                }],
                RegistryLimits {
                    services: 1,
                    methods_per_service: 1,
                    total_methods: 1,
                    identifier_bytes: 64,
                    route_bytes: 64,
                },
            )
            .unwrap(),
        );
        let dispatcher =
            Dispatcher::new(registry, table(), work, 1, limits(Duration::from_secs(2))).unwrap();
        let mut conn = dispatcher.connection(login).unwrap();
        let mut graph = decode(&request("GetCharactersToSelect"), Limits::default()).unwrap();
        let packet = Packet::view(&graph, graph.root, &[]).unwrap();
        let Address::Node { service, .. } = packet.destination else {
            unreachable!()
        };
        graph.nodes[service] = Value::Bytes(b"charUnboundMgr".to_vec());
        let reply = conn
            .dispatch(encode_legacy(&graph, Limits::default()).unwrap())
            .await
            .unwrap();
        let outer = decode(&reply, Limits::default()).unwrap();
        let packet = Packet::view(&outer, outer.root, &[]).unwrap();
        let Body::CallResponse { payload } = packet.body else {
            panic!("response")
        };
        let result = decode_service_response(&outer, payload, &[], Limits::default()).unwrap();
        let Value::NewObj { list, .. } = &result.nodes[result.root] else {
            panic!("rowset")
        };
        assert_eq!(list.len(), 1);
        let (_, cells) = crucysian_protocol::dbrow_cells(&result, list[0]).unwrap();
        assert_eq!(cells[0], crucysian_protocol::DbCell::Signed(42));
        drop(conn);
        dispatcher.shutdown(Duration::from_secs(1)).await.unwrap();
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn timed_out_handler_retains_admission_until_finished() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let release = Arc::new(Semaphore::new(0));
        let handler = Arc::new(Handler {
            calls: AtomicUsize::new(0),
            business: AtomicUsize::new(0),
            block: Some(release.clone()),
        });
        let dispatcher = Dispatcher::new(
            make_registry(handler.clone()),
            table(),
            BlockingWork::new(2).unwrap(),
            1,
            limits(Duration::from_millis(100)),
        )
        .unwrap();
        let mut first = dispatcher.connection(session(&host, peer).await).unwrap();
        let mut second = dispatcher.connection(session(&host, peer).await).unwrap();
        assert_eq!(
            first.dispatch(request("Run")).await,
            Err(DispatchError::Deadline)
        );
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            second.dispatch(request("Run")).await,
            Err(DispatchError::Busy)
        );
        assert_eq!(
            first.dispatch(request("Run")).await,
            Err(DispatchError::Closed)
        );
        assert_eq!(
            dispatcher.shutdown(Duration::from_millis(30)).await,
            Err(DispatchError::Deadline)
        );
        release.add_permits(1);
        dispatcher.shutdown(Duration::from_secs(2)).await.unwrap();
        drop(first);
        drop(second);
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn canceled_dispatch_stays_terminal_and_does_not_cancel_handler() {
        let temp = tempfile::tempdir().unwrap();
        let (storage, accounts, host, peer) = host(temp.path());
        let release = Arc::new(Semaphore::new(0));
        let handler = Arc::new(Handler {
            calls: AtomicUsize::new(0),
            business: AtomicUsize::new(0),
            block: Some(release.clone()),
        });
        let dispatcher = Dispatcher::new(
            make_registry(handler.clone()),
            table(),
            BlockingWork::new(1).unwrap(),
            1,
            limits(Duration::from_secs(2)),
        )
        .unwrap();
        let mut conn = dispatcher.connection(session(&host, peer).await).unwrap();
        let mut future = Box::pin(conn.dispatch(request("Run")));
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                tokio::select! {
                    result = &mut future => panic!("handler unexpectedly completed: {result:?}"),
                    _ = tokio::task::yield_now() => if handler.calls.load(Ordering::SeqCst) > 0 { break; },
                }
            }
        }).await.unwrap();
        drop(future);
        assert_eq!(
            conn.dispatch(request("Run")).await,
            Err(DispatchError::Closed)
        );
        assert_eq!(
            dispatcher.shutdown(Duration::from_millis(20)).await,
            Err(DispatchError::Deadline)
        );
        release.add_permits(1);
        dispatcher.shutdown(Duration::from_secs(2)).await.unwrap();
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
        drop(conn);
        drop(host);
        accounts.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
    #[test]
    fn rejects_spoofed_source_user_wrong_node_and_context() {
        for (frame, expected_stage) in [
            (
                request_frame(
                    Value::Int(2),
                    Value::None,
                    Value::None,
                    Value::Int(1),
                    "Run",
                ),
                RequestStage::Source,
            ),
            (
                request_frame(
                    Value::Int(0),
                    Value::Int(2),
                    Value::None,
                    Value::Int(1),
                    "Run",
                ),
                RequestStage::User,
            ),
            (
                request_frame(
                    Value::Int(0),
                    Value::None,
                    Value::Int(1),
                    Value::Int(1),
                    "Run",
                ),
                RequestStage::Context,
            ),
            (
                request_frame(
                    Value::Int(0),
                    Value::None,
                    Value::None,
                    Value::Int(2),
                    "Run",
                ),
                RequestStage::Destination,
            ),
        ] {
            let error = parse_request(frame, &[], Limits::default(), 1, 10_000_000_001, 1)
                .err()
                .unwrap();
            assert!(
                matches!(error, DispatchError::InvalidRequest { stage, reason: RequestReason::Rule(_) } if stage == expected_stage)
            );
        }
        assert!(
            parse_request(request("Run"), &[], Limits::default(), 1, 10_000_000_001, 1).is_ok()
        );
    }

    #[test]
    fn malformed_requests_retain_original_stage_and_static_protocol_reason() {
        let parse_error = |bytes| {
            parse_request(bytes, &[], Limits::default(), 1, 10_000_000_001, 1)
                .err()
                .unwrap()
        };
        assert!(matches!(
            parse_error(vec![0x78, 0x9c, 0]),
            DispatchError::InvalidRequest {
                stage: RequestStage::Unpack,
                reason: RequestReason::Protocol(crucysian_protocol::Error::Compression),
            }
        ));
        assert!(matches!(
            parse_error(vec![0x7e, 0, 0, 0, 0, 0x3f]),
            DispatchError::InvalidRequest {
                stage: RequestStage::Marshal,
                reason: RequestReason::Protocol(crucysian_protocol::Error::Unsupported(0x3f)),
            }
        ));
        let plain_int = encode_legacy(
            &Graph {
                root: 0,
                nodes: vec![Value::Int(1)],
            },
            Limits::default(),
        )
        .unwrap();
        assert!(matches!(
            parse_error(plain_int),
            DispatchError::InvalidRequest {
                stage: RequestStage::Packet,
                reason: RequestReason::Protocol(crucysian_protocol::Error::Invalid(
                    "expected legacy instance"
                )),
            }
        ));
        assert!(matches!(
            parse_error(request("Bad-Method")),
            DispatchError::InvalidRequest {
                stage: RequestStage::Method,
                reason: RequestReason::Rule("invalid identifier"),
            }
        ));

        let mut wrapper = decode(&request("Run"), Limits::default()).unwrap();
        let packet = Packet::view(&wrapper, wrapper.root, &[]).unwrap();
        let Body::CallRequest {
            payload: Some(payload),
        } = packet.body
        else {
            unreachable!()
        };
        wrapper.nodes[payload] = Value::Tuple(vec![]);
        assert!(matches!(
            parse_error(encode_legacy(&wrapper, Limits::default()).unwrap()),
            DispatchError::InvalidRequest {
                stage: RequestStage::ServiceWrapper,
                reason: RequestReason::Protocol(crucysian_protocol::Error::Invalid(
                    "invalid ObjectCall request wrapper"
                )),
            }
        ));

        let mut metadata = decode(&request("Run"), Limits::default()).unwrap();
        let packet = Packet::view(&metadata, metadata.root, &[]).unwrap();
        let Body::CallRequest {
            payload: Some(payload),
        } = packet.body
        else {
            unreachable!()
        };
        let Value::Tuple(wrapper) = &metadata.nodes[payload] else {
            unreachable!()
        };
        let serialized = wrapper[1];
        let mut inner = decode(
            resolve_bytes(&metadata, serialized, &[]).unwrap(),
            Limits::default(),
        )
        .unwrap();
        let Value::Tuple(fields) = &inner.nodes[inner.root] else {
            unreachable!()
        };
        let Value::Dict(kwargs) = &inner.nodes[fields[3]] else {
            unreachable!()
        };
        let version = kwargs[0].1;
        inner.nodes[version] = Value::Int(2);
        metadata.nodes[serialized] =
            Value::Bytes(encode_legacy(&inner, Limits::default()).unwrap());
        assert!(matches!(
            parse_error(encode_legacy(&metadata, Limits::default()).unwrap()),
            DispatchError::InvalidRequest {
                stage: RequestStage::Metadata,
                reason: RequestReason::Protocol(crucysian_protocol::Error::Invalid(
                    "unsupported cached-method version"
                )),
            }
        ));
    }
}
