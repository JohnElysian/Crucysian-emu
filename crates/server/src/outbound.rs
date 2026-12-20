//! Ordered, bounded authenticated outboxes. No SQL, I/O, polling or synchronous
//! callbacks into chat occur while the hub mutex is held.
#[path = "client_calls.rs"]
pub(crate) mod client_calls;
#[path = "outbound_feeds.rs"]
pub mod feeds;
pub use feeds::{Feed, FeedHold, PreparedFeedEvent};
use crate::{
    broadcast::PreparedBroadcast,
    chat::{
        ChannelId, ChannelScope, ChatBackpressure, ChatDelivery, ChatDeliveryItem, ChatPublication,
        ChatRecipient, ChatSelectionMarker,
    },
};
use anyhow::{Context, Result, anyhow, ensure};
use crucysian_protocol::{Graph, Limits};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;

/// What the hub admits, from `[limits]` in the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundLimits {
    /// Messages waiting for one session (its own replies' notifications, calls,
    /// targeted events; station and channel broadcasts wait in their feeds).
    pub session_messages: usize,
    pub session_bytes: usize,
    /// Messages in one queued (not fed) batch: its recipients times its events.
    pub broadcast_recipients: usize,
    pub client_calls: usize,
    pub client_calls_per_session: usize,
    pub client_call_bytes: usize,
    /// Events one feed keeps for members that have not been sent them yet.
    pub feed_backlog: usize,
    /// Appends between two trims of what every member has been sent.
    pub feed_trim_interval: usize,
    /// Feed events a session's writer takes from one feed in one look (its
    /// notification batch): the feed's lock is taken once per run, not per event.
    pub feed_run: usize,
}
impl OutboundLimits {
    pub fn from_config(limits: &crucysian_tools::ServerLimits) -> Self {
        Self {
            session_messages: limits.session_messages,
            session_bytes: limits.session_bytes,
            broadcast_recipients: limits.broadcast_messages,
            client_calls: limits.client_calls,
            client_calls_per_session: limits.client_calls_per_session,
            client_call_bytes: limits.client_call_bytes,
            feed_backlog: limits.feed_backlog,
            feed_trim_interval: limits.feed_trim_interval,
            feed_run: limits.notice_batch,
        }
    }
}
const CLIENT_STRIDE: u64 = 10_000_000_000;
// Integer binding uses a fixed small header. This covers its overlay arenas and
// encoder maps independently of the three separately charged wire buffers.
const HEADER_SCRATCH_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundIdentity {
    pub session_id: u64,
    pub client_id: u64,
    pub account_id: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedIdentity {
    pub character_id: u64,
    pub context_revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundUsage {
    pub reserved_bytes: usize,
    pub messages: usize,
    pub session_slots: usize,
}
/// Immutable event shared across recipients and prepared only on bounded workers.
pub struct SelectedEvent {
    pub name: &'static str,
    pub arguments: Arc<Graph>,
}
impl SelectedEvent {
    /// Personal cash and order changes are independent of the owner's current
    /// ship and location. Corporation accounts and inventory changes still
    /// require their original context.
    fn follows_character(&self, character: u64) -> bool {
        use crucysian_protocol::Value;
        let g = &self.arguments;
        let Some(Value::Tuple(fields)) = g.nodes.get(g.root) else { return false };
        let &[a, b, c] = fields.as_slice() else { return false };
        match self.name {
            "OnAccountChange" =>
                matches!(g.nodes.get(a), Some(Value::Bytes(key)) if key == b"cash")
                    && matches!(g.nodes.get(b), Some(Value::Int(id)) if u64::try_from(*id) == Ok(character))
                    && matches!(g.nodes.get(c), Some(Value::Float(amount)) if amount.is_finite()),
            "OnOwnOrderChanged" => matches!(g.nodes.get(c), Some(Value::Bool(false))),
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedReserveError {
    Full,
    Transition,
    Stale,
    Unavailable,
    InvalidBatch,
}
impl std::fmt::Display for SelectedReserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "selected notification queue is full",
            Self::Transition => "selected context transition in progress",
            Self::Stale => "selected notification lease ended",
            Self::Unavailable => "selected notification authority unavailable",
            Self::InvalidBatch => "selected notification batch exceeds its limit",
        })
    }
}
impl std::error::Error for SelectedReserveError {}
struct SelectedDeliveryItem {
    recipient: ChatRecipient,
    event: Arc<SelectedEvent>,
    channel: Option<ChannelId>,
    /// The event already encoded by a fan-out that shares it with every recipient.
    prepared: Option<PreparedEvent>,
}
#[derive(Clone)]
struct PreparedEvent {
    value: Arc<PreparedBroadcast>,
    charge: usize,
}

#[derive(Default)]
struct AtomicUsage {
    bytes: AtomicUsize,
    messages: AtomicUsize,
    changed: Notify,
    revision: AtomicUsize,
}
struct CapacityToken {
    global: Arc<AtomicUsage>,
    slot: Arc<AtomicUsage>,
    bytes: usize,
}
impl Drop for CapacityToken {
    fn drop(&mut self) {
        let global_bytes = self.global.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        let slot_bytes = self.slot.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        let global_messages = self.global.messages.fetch_sub(1, Ordering::AcqRel);
        let slot_messages = self.slot.messages.fetch_sub(1, Ordering::AcqRel);
        if slot_messages == 1 {
            self.slot.changed.notify_waiters();
        }
        debug_assert!(
            global_bytes >= self.bytes
                && slot_bytes >= self.bytes
                && global_messages > 0
                && slot_messages > 0
        );
        self.global.revision.fetch_add(1, Ordering::Release);
        self.global.changed.notify_waiters();
        self.global.changed.notify_one();
    }
}
struct AuthenticationMarker {
    live: AtomicBool,
}
struct SlotStatus {
    live: AtomicBool,
    reason: AtomicU8,
    /// The single skills pump may have a transaction or its ACK in progress.
    reading_skills: AtomicBool,
    // Record the failure site for the host log only. Never log a message
    // payload, a session identity or a developer's filesystem path.
    failure_site: std::sync::OnceLock<&'static std::panic::Location<'static>>,
    receiver_taken: AtomicBool,
    notify: Notify,
    closed: Notify,
    usage: Arc<AtomicUsage>,
    allocated_slots: Arc<AtomicUsize>,
    /// Session attributes someone else changed, applied when this session is idle.
    context_changes: Mutex<Vec<crate::character_session_notification::AttributeChange>>,
    context_wake: Notify,
    /// At most one pending forced hull change for this selected pilot.
    combat_loss: Mutex<Option<crate::space::loss::LossNotice>>,
    combat_wake: Notify,
    /// The station and channel feeds this session is a member of.
    feeds: Mutex<Vec<Arc<Feed>>>,
    /// An unsubscribe can end an idle run without appending another event.
    recheck_feeds: AtomicBool,
    /// Something was placed in this session's queue since its writer last found
    /// it empty (lets the writer send feed events without the hub mutex).
    queued: AtomicBool,
    /// The order a sealed transition took effect at; feed events after it wait.
    sealed_at: Mutex<u64>,
    /// A transition is waiting for this session's in-flight messages.
    transition_pending: AtomicBool,
}
impl SlotStatus {
    // Only hold this inner lock for the order read or assignment. Never
    // acquire a feed log or the hub while holding it.
    fn feed_cutoff(&self) -> MutexGuard<'_, u64> {
        self.sealed_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[track_caller]
    fn close(&self, reason: CloseReason) {
        if matches!(reason, CloseReason::AuthorityFailed) {
            let _ = self.failure_site.set(std::panic::Location::caller());
        }
        let _ = self
            .reason
            .compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
        self.live.store(false, Ordering::Release);
        if let Ok(mut loss) = self.combat_loss.lock() {
            loss.take();
        }
        self.notify.notify_one();
        self.closed.notify_waiters();
        self.usage.changed.notify_waiters();
    }
    fn close_reason(&self) -> Option<&'static str> {
        match self.reason.load(Ordering::Acquire) {
            0 => None,
            1 => Some("authenticated session ended"),
            2 => Some("outbound receiver closed"),
            3 => Some("outbound recipient is slow or stale"),
            4 => Some("outbound authority failed"),
            5 => Some("outbound hub closed"),
            6 => Some("account subscription changed; reconnect required"),
            7 => Some("account logged in from another client"),
            8 => Some("account banned"),
            9 => Some("account deactivated"),
            _ => Some("outbound state invalid"),
        }
    }
}
impl SlotStatus {
    fn closed(&self, hub: &Weak<OutboundHub>, identity: OutboundIdentity) -> OutboundClosed {
        let hub = hub.upgrade();
        let cause = match self.reason.load(Ordering::Acquire) {
            code if code == CloseReason::Displaced as u8 => CloseCause::Displaced,
            code if code == CloseReason::Banned as u8 => CloseCause::Banned,
            code if code == CloseReason::Deactivated as u8 => CloseCause::Deactivated,
            code if code == CloseReason::SubscriptionChanged as u8 => {
                CloseCause::SubscriptionChanged
            }
            _ => CloseCause::Failed,
        };
        let notice = match (&cause, &hub) {
            (CloseCause::Banned | CloseCause::Deactivated, Some(hub)) => {
                hub.access_notice(identity, cause == CloseCause::Banned).ok()
            }
            _ => None,
        };
        OutboundClosed {
            reason: self.close_reason().unwrap_or("outbound session closed"),
            failure_site: (self.reason.load(Ordering::Acquire) == CloseReason::AuthorityFailed as u8)
                .then(|| self.failure_site.get().copied())
                .flatten(),
            cause,
            logged_on_users: hub.map_or(0, |hub| hub.allocated_slots.load(Ordering::Acquire)),
            notice,
        }
    }
}
impl OutboundHub {
    /// Admit a loss for the exact selected account. When there is no live
    /// recipient the worker may commit it as a disconnected loss.
    pub(crate) fn offer_combat_loss(&self, notice: crate::space::loss::LossNotice) -> Result<Option<crate::space::loss::LossNotice>> {
        let state = self.lock();
        let mut slots = state.by_character.get(&notice.character()).into_iter().flatten()
            .filter_map(|id| state.slots.get(id)).filter(|slot| {
                slot.identity.account_id == notice.account() && slot_live(slot)
                    && slot.binding.as_ref().is_some_and(|b| selection_live(&b.lease))
            });
        let Some(slot) = slots.next() else { return Ok(Some(notice)); };
        ensure!(slots.next().is_none(), "ambiguous combat loss recipient");
        let mut pending = slot.status.combat_loss.lock().map_err(|_| anyhow!("combat loss admission unavailable"))?;
        ensure!(pending.is_none(), "a combat loss is already waiting for publication");
        *pending = Some(notice);
        slot.status.combat_wake.notify_one();
        Ok(None)
    }

    /// `OnServerMessage((label, {}))` for one client: TQ told a banned or deactivated
    /// account why before closing it (00112:2232-2240, labels
    /// `/Carbon/MachoNet/DelayedCloseNotification/*`).
    fn access_notice(&self, identity: OutboundIdentity, banned: bool) -> Result<Vec<u8>> {
        let label: &[u8] = if banned {
            b"/Carbon/MachoNet/DelayedCloseNotification/AccountBanned"
        } else {
            b"/Carbon/MachoNet/DelayedCloseNotification/AccountNotActive"
        };
        let args = Graph {
            root: 3,
            nodes: vec![
                crucysian_protocol::Value::Bytes(label.to_vec()),
                crucysian_protocol::Value::Dict(Vec::new()),
                crucysian_protocol::Value::Tuple(vec![0, 1]),
                crucysian_protocol::Value::Tuple(vec![2]),
            ],
        };
        PreparedBroadcast::new(
            "OnServerMessage",
            Arc::new(args),
            self.proxy_node_id,
            Arc::clone(&self.table),
            self.wire_limits,
        )?
        .encode(identity.client_id, identity.account_id, self.wire_limits)
    }
}
impl Drop for SlotStatus {
    fn drop(&mut self) {
        let previous = self.allocated_slots.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0);
    }
}
#[derive(Clone, Copy)]
#[repr(u8)]
enum CloseReason {
    AuthenticationEnded = 1,
    ReceiverClosed = 2,
    Slow = 3,
    AuthorityFailed = 4,
    HubClosed = 5,
    SubscriptionChanged = 6,
    Displaced = 7,
    Banned = 8,
    Deactivated = 9,
}
struct Binding {
    character_id: u64,
    context_revision: u64,
    lease: Weak<ChatSelectionMarker>,
}
enum PreparedDelivery {
    Broadcast(Arc<PreparedBroadcast>),
    ClientCall { call_id: u64, bytes: Arc<[u8]> },
}
struct QueueEntry {
    prepared: PreparedDelivery,
    /// Only deferred chat on an unchanged channel may follow the exact
    /// selection barrier that was already sealed when we admitted it.
    admitted_seal: Option<std::num::NonZeroU64>,
    /// Its place in the hub's one order, set when it is placed in the queue.
    order: u64,
    reservation: u64,
    ready: bool,
    recipient: ChatRecipient,
    context_revision: u64,
    capacity: CapacityToken,
    receipt: Option<WriteReceipt>,
}
struct PendingCallPermit(Arc<AtomicUsize>);
impl Drop for PendingCallPermit {
    fn drop(&mut self) {
        let old = self.0.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(old > 0);
    }
}
struct PendingClientCall {
    identity: client_calls::CallIdentity,
    selected: SelectedIdentity,
    lease: Weak<ChatSelectionMarker>,
    reentrant_channel: Option<u64>,
    queued: bool,
    written: Arc<AtomicBool>,
    response: tokio::sync::oneshot::Sender<client_calls::Response>,
    _permit: PendingCallPermit,
}
pub(crate) struct ClientCallTicket {
    hub: Weak<OutboundHub>,
    target: OutboundIdentity,
    identity: client_calls::CallIdentity,
    marker: Arc<ChatSelectionMarker>,
    response: tokio::sync::oneshot::Receiver<client_calls::Response>,
}
impl ClientCallTicket {
    pub(crate) fn identity(&self) -> client_calls::CallIdentity {
        self.identity
    }
    pub(crate) fn matches_recipient(&self, recipient: &ChatRecipient) -> bool {
        self.target.session_id == recipient.session_id
            && self.target.client_id == recipient.client_id
            && recipient.lease.ptr_eq(&Arc::downgrade(&self.marker))
            && self.marker.is_live()
    }
    pub(crate) async fn wait(
        mut self,
        deadline: std::time::Duration,
    ) -> Result<client_calls::Response> {
        ensure!(
            !deadline.is_zero() && deadline <= std::time::Duration::from_secs(300),
            "invalid client-call deadline"
        );
        tokio::time::timeout(deadline, async {
            tokio::select! {
                biased;
                _=self.marker.wait_revoked()=>Err(anyhow!("client-call selection revoked")),
                result=&mut self.response=>result.map_err(|_|anyhow!("client-call session ended")),
            }
        })
        .await
        .map_err(|_| anyhow!("client-call deadline"))?
    }
}
impl Drop for ClientCallTicket {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            let mut state = hub.lock();
            if let Some(slot) = state.slots.get_mut(&self.target.session_id)
                && slot.identity == self.target
            {
                slot.calls.remove(&self.identity.call_id);
                slot.queue.retain(|entry|!matches!(&entry.prepared,PreparedDelivery::ClientCall{call_id,..} if *call_id==self.identity.call_id));
                slot.status.notify.notify_one();
            }
        }
    }
}

/// Reports completion once. Dropping an uncompleted receipt reports failure.
pub(crate) struct WriteReceipt(Option<Box<dyn FnOnce(bool) + Send>>);
impl WriteReceipt {
    pub(crate) fn new(callback: impl FnOnce(bool) + Send + 'static) -> Self {
        Self(Some(Box::new(callback)))
    }
    fn complete(mut self) {
        if let Some(callback) = self.0.take() {
            callback(true);
        }
    }
}
impl Drop for WriteReceipt {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            callback(false);
        }
    }
}
struct Slot {
    queue: VecDeque<QueueEntry>,
    held_chat: VecDeque<QueueEntry>,
    transition: Option<(u64, bool)>,
    relocation_affected: Option<(u64, BTreeSet<ChannelId>, bool)>,
    identity: OutboundIdentity,
    auth: Weak<AuthenticationMarker>,
    binding: Option<Binding>,
    status: Arc<SlotStatus>,
    calls: BTreeMap<u64, PendingClientCall>,
}
struct State {
    slots: BTreeMap<u64, Slot>,
    /// The sessions each selected character is bound in, so finding a character's
    /// sessions never scans every slot (space broadcasts reach a system's pilots
    /// every second). Kept with every binding change and slot removal.
    by_character: HashMap<u64, Vec<u64>>,
    next_reservation: u64,
    next_call_id: u64,
}
impl State {
    fn index_binding(&mut self, character: u64, session: u64) {
        let sessions = self.by_character.entry(character).or_default();
        if !sessions.contains(&session) {
            sessions.push(session);
        }
    }
    fn unindex_binding(&mut self, character: u64, session: u64) {
        if let Some(sessions) = self.by_character.get_mut(&character) {
            sessions.retain(|s| *s != session);
            if sessions.is_empty() {
                self.by_character.remove(&character);
            }
        }
    }
}
pub struct OutboundHub {
    own: Weak<OutboundHub>,
    proxy_node_id: u64,
    session_capacity: usize,
    limits: OutboundLimits,
    /// The one order every queued message and feed event takes its place from.
    next_order: AtomicU64,
    table: Arc<[Vec<u8>]>,
    wire_limits: Limits,
    state: Mutex<State>,
    healthy: AtomicBool,
    usage: Arc<AtomicUsage>,
    allocated_slots: Arc<AtomicUsize>,
    global_bytes: usize,
    global_messages: usize,
    pending_calls: Arc<AtomicUsize>,
}

impl OutboundHub {
    pub(crate) async fn wait_session_closed(&self, identity: OutboundIdentity) {
        let status = {
            let state = self.lock();
            state
                .slots
                .get(&identity.session_id)
                .filter(|slot| slot.identity == identity)
                .map(|slot| Arc::clone(&slot.status))
        };
        let Some(status) = status else { return };
        loop {
            let closed = status.closed.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if !status.live.load(Ordering::Acquire) {
                return;
            }
            closed.await;
        }
    }
    /// Ask a pilot a yes-or-no question on their screen (`svc.LSC.AskYesNoQuestion`,
    /// 00340:1553), and wait. An error is no answer.
    pub(crate) async fn ask_yes_no(
        &self,
        character_id: u64,
        question: Graph,
        work: &crate::blocking_work::BlockingWork,
        deadline: std::time::Duration,
    ) -> Result<bool> {
        let method = client_calls::ClientMethod::AskYesNoQuestion;
        let ticket = self.begin_client_call(character_id, method, None)?;
        let identity = ticket.identity();
        let (table, limits) = (Arc::clone(&self.table), self.wire_limits);
        let bytes = work
            .submit(move || client_calls::request(identity, question, &table, limits))?
            .await??;
        self.queue_client_call(&ticket, bytes, false)?;
        match ticket.wait(deadline).await? {
            client_calls::Response::Value(answer) => Ok(matches!(
                answer.nodes.get(answer.root),
                Some(crucysian_protocol::Value::Bool(true))
            )),
            client_calls::Response::RemoteError => Err(anyhow!("the client could not ask")),
        }
    }
    pub(crate) async fn prepare_client_call(
        &self,
        character_id: u64,
        method: client_calls::ClientMethod,
        args: Graph,
        reentrant_channel: Option<u64>,
        work: &crate::blocking_work::BlockingWork,
    ) -> Result<(ClientCallTicket, Box<dyn ChatPublication>)> {
        let ticket = self.begin_client_call(character_id, method, reentrant_channel)?;
        let identity = ticket.identity();
        let table = Arc::clone(&self.table);
        let limits = self.wire_limits;
        let bytes = work
            .submit(move || client_calls::request(identity, args, &table, limits))?
            .await??;
        let reservation = self.queue_client_call(&ticket, bytes, true)?;
        let sessions = ReservationTargets::One(ticket.target.session_id);
        Ok((
            ticket,
            Box::new(Reservation {
                hub: self.own.clone(),
                id: reservation,
                sessions,
                done: false,
                _sender_fence: None,
            }),
        ))
    }
    /// Reserve a bounded pending call for the unique live selected character.
    /// No packet is visible until `enqueue_client_call` succeeds.
    pub(crate) fn begin_client_call(
        &self,
        character_id: u64,
        method: client_calls::ClientMethod,
        reentrant_channel: Option<u64>,
    ) -> Result<ClientCallTicket> {
        positive(character_id)?;
        match method {
            client_calls::ClientMethod::ChatInvite => ensure!(
                reentrant_channel.is_some_and(|n| (1..=i32::MAX as u64).contains(&n)),
                "invalid invite channel"
            ),
            client_calls::ClientMethod::AskYesNoQuestion => {
                ensure!(reentrant_channel.is_none(), "a question has no channel");
            }
        }
        let mut state = self.lock();
        ensure!(self.is_healthy(), "outbound authority unavailable");
        ensure!(
            self.pending_calls.load(Ordering::Acquire) < self.limits.client_calls,
            "client-call capacity reached"
        );
        let mut found = state
            .slots
            .iter()
            .filter(|(_, slot)| {
                slot_live(slot)
                    && slot.transition.is_none()
                    && slot
                        .binding
                        .as_ref()
                        .is_some_and(|b| b.character_id == character_id && selection_live(&b.lease))
            })
            .map(|(id, _)| *id);
        let session = found.next().context("selected recipient unavailable")?;
        ensure!(found.next().is_none(), "selected recipient ambiguous");
        let call_id = state.next_call_id;
        ensure!(
            call_id > 0 && call_id < i64::MAX as u64,
            "client-call IDs exhausted"
        );
        state.next_call_id = call_id + 1;
        let slot = state.slots.get_mut(&session).expect("selected slot");
        ensure!(
            slot.calls.len() < self.limits.client_calls_per_session,
            "recipient client-call capacity reached"
        );
        let binding = slot.binding.as_ref().expect("selected binding");
        let marker = binding
            .lease
            .upgrade()
            .context("selected recipient revoked")?;
        ensure!(marker.is_live(), "selected recipient revoked");
        let selected = SelectedIdentity {
            character_id,
            context_revision: binding.context_revision,
        };
        let identity = client_calls::CallIdentity {
            proxy: self.proxy_node_id,
            client: slot.identity.client_id,
            account: slot.identity.account_id,
            call_id,
            method,
        };
        let (send, response) = tokio::sync::oneshot::channel();
        self.pending_calls.fetch_add(1, Ordering::AcqRel);
        slot.calls.insert(
            call_id,
            PendingClientCall {
                identity,
                selected,
                lease: binding.lease.clone(),
                reentrant_channel,
                queued: false,
                written: Arc::new(AtomicBool::new(false)),
                response: send,
                _permit: PendingCallPermit(Arc::clone(&self.pending_calls)),
            },
        );
        let target = slot.identity;
        drop(state);
        Ok(ClientCallTicket {
            hub: self.own.clone(),
            target,
            identity,
            marker,
            response,
        })
    }

    /// Queue one already source-encoded client call behind existing frames.
    /// The same per-session/global capacity tokens cover it through socket write.
    #[cfg(test)]
    pub(crate) fn enqueue_client_call(
        &self,
        ticket: &ClientCallTicket,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.queue_client_call(ticket, bytes, false).map(|_| ())
    }
    fn queue_client_call(
        &self,
        ticket: &ClientCallTicket,
        bytes: Vec<u8>,
        hidden: bool,
    ) -> Result<u64> {
        ensure!(
            !bytes.is_empty()
                && bytes.len() <= self.limits.client_call_bytes
                && bytes.len() <= self.wire_limits.bytes,
            "client-call frame limit"
        );
        let charge = bytes
            .len()
            .checked_mul(3)
            .and_then(|n| n.checked_add(HEADER_SCRATCH_BYTES))
            .and_then(|n| n.checked_add(std::mem::size_of::<QueueEntry>()))
            .context("client-call budget overflow")?;
        let mut state = self.lock();
        ensure!(self.is_healthy(), "outbound authority unavailable");
        let reservation = if hidden {
            let id = state.next_reservation;
            state.next_reservation = id
                .checked_add(1)
                .context("client-call reservation exhausted")?;
            id
        } else {
            0
        };
        let slot = state
            .slots
            .get_mut(&ticket.target.session_id)
            .context("client-call session ended")?;
        ensure!(
            slot.identity == ticket.target && slot_live(slot) && slot.transition.is_none(),
            "client-call session changed"
        );
        let pending = slot
            .calls
            .get_mut(&ticket.identity.call_id)
            .context("client-call ended")?;
        ensure!(
            pending.identity == ticket.identity
                && !pending.queued
                && selection_live(&pending.lease),
            "client-call selection changed"
        );
        let binding = slot.binding.as_ref().context("selected binding ended")?;
        ensure!(
            binding.character_id == pending.selected.character_id
                && binding.context_revision == pending.selected.context_revision
                && binding.lease.ptr_eq(&pending.lease),
            "client-call context changed"
        );
        ensure!(
            slot.status.usage.messages.load(Ordering::Acquire) < self.limits.session_messages
                && slot
                    .status
                    .usage
                    .bytes
                    .load(Ordering::Acquire)
                    .checked_add(charge)
                    .is_some_and(|n| n <= self.limits.session_bytes)
                && self
                    .usage
                    .messages
                    .load(Ordering::Acquire)
                    .checked_add(1)
                    .is_some_and(|n| n <= self.global_messages)
                && self
                    .usage
                    .bytes
                    .load(Ordering::Acquire)
                    .checked_add(charge)
                    .is_some_and(|n| n <= self.global_bytes),
            "client-call outbound capacity"
        );
        let recipient = ChatRecipient {
            session_id: slot.identity.session_id,
            client_id: slot.identity.client_id,
            character_id: binding.character_id,
            lease: binding.lease.clone(),
        };
        pending.queued = true;
        let written = Arc::clone(&pending.written);
        self.usage.bytes.fetch_add(charge, Ordering::AcqRel);
        self.usage.messages.fetch_add(1, Ordering::AcqRel);
        slot.status.usage.bytes.fetch_add(charge, Ordering::AcqRel);
        slot.status.usage.messages.fetch_add(1, Ordering::AcqRel);
        slot.status.queued.store(true, Ordering::Release);
        slot.queue.push_back(QueueEntry {
            admitted_seal: None,
            prepared: PreparedDelivery::ClientCall {
                call_id: ticket.identity.call_id,
                bytes: Arc::from(bytes),
            },
            order: self.next_order(),
            reservation,
            ready: !hidden,
            recipient,
            context_revision: binding.context_revision,
            capacity: CapacityToken {
                global: Arc::clone(&self.usage),
                slot: Arc::clone(&slot.status.usage),
                bytes: charge,
            },
            receipt: Some(WriteReceipt::new(move |success| {
                if success {
                    written.store(true, Ordering::Release);
                }
            })),
        });
        if !hidden {
            slot.status.notify.notify_one();
        }
        Ok(reservation)
    }

    /// Consume a correlated CallRsp/ErrorResponse only for this exact live
    /// selection. Unknown IDs are late/cancelled replies and have no effects.
    pub(crate) fn accept_client_response(
        &self,
        target: OutboundIdentity,
        plain: &[u8],
    ) -> Result<bool> {
        // The ordinary session hot path must not decode every request twice.
        // A late response after cancellation is handled by the dispatcher's
        // regular single decode as an inert authenticated response.
        if self.pending_calls.load(Ordering::Acquire) == 0 {
            return Ok(false);
        }
        {
            let state = self.lock();
            if !state.slots.get(&target.session_id).is_some_and(|slot| {
                slot.identity == target && slot_live(slot) && !slot.calls.is_empty()
            }) {
                return Ok(false);
            }
        }
        let Some(call_id) = client_calls::response_id(plain, &self.table, self.wire_limits)? else {
            return Ok(false);
        };
        let expected = {
            let state = self.lock();
            let Some(slot) = state
                .slots
                .get(&target.session_id)
                .filter(|slot| slot.identity == target && slot_live(slot))
            else {
                return Ok(true);
            };
            let Some(pending) = slot.calls.get(&call_id) else {
                return Ok(true);
            };
            let binding = slot
                .binding
                .as_ref()
                .context("client-call selection ended")?;
            ensure!(
                pending.queued
                    && pending.written.load(Ordering::Acquire)
                    && selection_live(&pending.lease)
                    && binding.lease.ptr_eq(&pending.lease)
                    && binding.character_id == pending.selected.character_id
                    && binding.context_revision == pending.selected.context_revision,
                "client-call response is stale or premature"
            );
            pending.identity
        };
        let Some(response) =
            client_calls::response(plain, expected, &self.table, self.wire_limits)?
        else {
            unreachable!("response classified")
        };
        let pending = {
            let mut state = self.lock();
            let Some(slot) = state
                .slots
                .get_mut(&target.session_id)
                .filter(|slot| slot.identity == target && slot_live(slot))
            else {
                return Ok(true);
            };
            let valid = slot.calls.get(&call_id).is_some_and(|pending| {
                pending.identity == expected
                    && pending.written.load(Ordering::Acquire)
                    && selection_live(&pending.lease)
                    && slot.binding.as_ref().is_some_and(|b| {
                        b.lease.ptr_eq(&pending.lease)
                            && b.context_revision == pending.selected.context_revision
                            && b.character_id == pending.selected.character_id
                    })
            });
            if !valid {
                return Ok(true);
            }
            slot.calls.remove(&call_id)
        };
        if let Some(pending) = pending {
            let _ = pending.response.send(response);
        }
        Ok(true)
    }
    /// Atomically reserve one hidden event for every currently selected live
    /// session of an account. `builder` is bounded, pure graph construction:
    /// it must never perform I/O, SQL, or call back into the hub.
    /// The live selections of these characters. Offline ones are simply absent.
    fn online<T>(&self, characters: &[u64], capture: impl Fn(&Slot, &Binding) -> T) -> Vec<T> {
        let wanted = characters.iter().copied().collect::<std::collections::BTreeSet<_>>();
        let state = self.lock();
        let state = &*state;
        let mut found = Vec::new();
        for character in wanted {
            for session in state.by_character.get(&character).into_iter().flatten() {
                let Some(slot) = state.slots.get(session).filter(|slot| slot_live(slot)) else {
                    continue;
                };
                let Some(binding) = slot
                    .binding
                    .as_ref()
                    .filter(|b| b.character_id == character && selection_live(&b.lease))
                else {
                    continue;
                };
                found.push(capture(slot, binding));
            }
        }
        found
    }
    /// Tell other players something changed, after it has committed. These events
    /// keep a client's caches true, so a client too far behind to take one is closed
    /// rather than left showing old state, as chat does with a slow recipient.
    pub(crate) fn is_online(&self, character: u64) -> bool {
        !self.online(&[character], |_, _| ()).is_empty()
    }
    pub(crate) fn notify_online(&self, characters: &[u64], event: &Arc<SelectedEvent>) {
        self.notify_online_tracked(characters, event, &mut |_| {});
    }

    pub(crate) fn notify_online_tracked(
        &self,
        characters: &[u64],
        event: &Arc<SelectedEvent>,
        admitted: &mut dyn FnMut(u64),
    ) {
        // A replacement can select the same character and revision during
        // encoding. Keep the lease we observed with the original identity.
        let online = self.online(characters, |slot, binding| (
            slot.identity,
            SelectedIdentity {
                character_id: binding.character_id,
                context_revision: binding.context_revision,
            },
            binding.lease.clone(),
        ));
        if online.is_empty() {
            return;
        }
        // Encoded once and shared: only the recipient's own addressing differs per
        // session, and that is bound when its frame is written.
        let prepared = match self.prepare_event(event) {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("{} not prepared: {error:#}", event.name);
                self.fail();
                return;
            }
        };
        for (identity, selected, lease) in online {
            if event.follows_character(selected.character_id) {
                let recipient = ChatRecipient {
                    session_id: identity.session_id,
                    client_id: identity.client_id,
                    character_id: selected.character_id,
                    lease,
                };
                if self.deliver_personal(recipient, event, &prepared) {
                    admitted(selected.character_id);
                }
                continue;
            }
            match self.try_selected(
                identity,
                selected.character_id,
                Some(selected.context_revision),
                std::slice::from_ref(event),
                None,
                Some(&prepared),
            ) {
                Ok(publication) => {
                    publication.commit();
                    admitted(selected.character_id);
                }
                Err(SelectedReserveError::Transition | SelectedReserveError::Stale) => {}
                Err(error) => {
                    eprintln!("{} not delivered: {error}", event.name);
                    self.close_selected_at(identity, selected);
                }
            }
        }
    }
    fn deliver_personal(
        &self,
        recipient: ChatRecipient,
        event: &Arc<SelectedEvent>,
        prepared: &PreparedEvent,
    ) -> bool {
        let item = SelectedDeliveryItem {
            recipient,
            event: Arc::clone(event),
            channel: None,
            prepared: Some(prepared.clone()),
        };
        // Same bounded, ordered hold as reserve_after. Admission revalidates
        // the exact lease and takes its current revision under the hub lock.
        match self.reserve_notifications(&[item], None, true, false) {
            Ok(publication) => {
                publication.commit();
                true
            }
            Err(error) => {
                // request_close verifies the lease even on a stale target.
                self.request_close(&error.slow);
                false
            }
        }
    }
    /// Hand a committed change of session attributes to that character's own session,
    /// which applies it in order with its own traffic. Offline characters read it fresh.
    pub(crate) fn change_context(
        &self,
        character: u64,
        changes: &[crate::character_session_notification::AttributeChange],
    ) {
        for status in self.online(&[character], |slot, _| Arc::clone(&slot.status)) {
            if let Ok(mut waiting) = status.context_changes.lock() {
                waiting.extend_from_slice(changes);
            }
            status.context_wake.notify_one();
        }
    }
    pub(crate) fn try_reserve_account_selected<F>(
        &self,
        account_id: u64,
        required: (OutboundIdentity, SelectedIdentity),
        builder: F,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        if account_id == 0 || required.0.account_id != account_id {
            return Err(SelectedReserveError::InvalidBatch);
        }
        self.try_reserve_matching_selected(
            required,
            |identity, _| identity.account_id == account_id,
            builder,
            None,
            false,
        )
    }
    /// Reserve all currently selected recipients in one hidden publication.
    /// Offline characters are omitted; the initiating selection is mandatory.
    /// The caller must hold the applicable selection/publication fence through
    /// the durable transaction and commit or drop this reservation afterward.
    pub(crate) fn try_reserve_characters_selected<F>(
        &self,
        characters: &[u64],
        required: (OutboundIdentity, SelectedIdentity),
        builder: F,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        if characters.len() > 10_000
            || characters
                .iter()
                .any(|id| *id == 0 || *id > i64::MAX as u64)
        {
            return Err(SelectedReserveError::InvalidBatch);
        }
        let unique = characters
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if unique.len() != characters.len() {
            return Err(SelectedReserveError::InvalidBatch);
        }
        self.try_reserve_matching_selected(
            required,
            |_, selected| unique.contains(&selected.character_id),
            builder,
            None,
            false,
        )
    }
    /// Reserve an exact gated selection set; unlike character fanout this
    /// rejects a missing or replaced member rather than treating it as offline.
    /// The caller retains the station-presence gate until commit or rollback.
    #[cfg(test)]
    pub(crate) fn try_reserve_exact_selected<F>(
        &self,
        recipients: &[(OutboundIdentity, SelectedIdentity)],
        builder: F,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        self.reserve_exact_selected(recipients, builder, false)
    }
    pub(crate) fn try_reserve_exact_selected_deferred<F>(
        &self,
        recipients: &[(OutboundIdentity, SelectedIdentity)],
        builder: F,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        self.reserve_exact_selected(recipients, builder, true)
    }
    fn reserve_exact_selected<F>(
        &self,
        recipients: &[(OutboundIdentity, SelectedIdentity)],
        builder: F,
        deferred: bool,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        if recipients.is_empty() || recipients.len() > self.session_capacity {
            return Err(SelectedReserveError::InvalidBatch);
        }
        let mut expected = BTreeMap::new();
        if recipients.iter().any(|(identity, selected)| {
            identity.session_id == 0
                || identity.client_id == 0
                || identity.account_id == 0
                || selected.character_id == 0
                || selected.context_revision == 0
                || expected
                    .insert(identity.session_id, (*identity, *selected))
                    .is_some()
        }) {
            return Err(SelectedReserveError::InvalidBatch);
        }
        self.try_reserve_matching_selected(
            recipients[0],
            |identity, selected| expected.get(&identity.session_id) == Some(&(identity, selected)),
            builder,
            Some(recipients.len()),
            deferred,
        )
    }
    fn try_reserve_matching_selected<P, F>(
        &self,
        required: (OutboundIdentity, SelectedIdentity),
        include: P,
        builder: F,
        exact_count: Option<usize>,
        deferred: bool,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError>
    where
        P: Fn(OutboundIdentity, SelectedIdentity) -> bool,
        F: Fn(SelectedIdentity) -> Result<Arc<SelectedEvent>>,
    {
        let mut state = self.lock();
        if !self.is_healthy() {
            return Err(SelectedReserveError::Unavailable);
        }
        let mut prepared = Vec::new();
        let mut shared_events = BTreeMap::<usize, (Arc<SelectedEvent>, PreparedEvent)>::new();
        let mut required_seen = false;
        let mut total_bytes = 0usize;
        for slot in state.slots.values() {
            if !slot_live(slot) {
                continue;
            }
            let Some(binding) = slot
                .binding
                .as_ref()
                .filter(|binding| selection_live(&binding.lease))
            else {
                continue;
            };
            let selected = SelectedIdentity {
                character_id: binding.character_id,
                context_revision: binding.context_revision,
            };
            if slot.identity == required.0 && selected == required.1 {
                required_seen = true;
                if slot.transition.is_some() {
                    return Err(SelectedReserveError::Transition);
                }
            }
            if !include(slot.identity, selected) {
                continue;
            }
            if slot.transition.is_some() {
                return Err(SelectedReserveError::Transition);
            }
            if prepared.len() >= self.limits.broadcast_recipients {
                return Err(SelectedReserveError::InvalidBatch);
            }
            let source = builder(selected).map_err(|_| SelectedReserveError::InvalidBatch)?;
            let key = Arc::as_ptr(&source) as usize;
            if let std::collections::btree_map::Entry::Vacant(entry) = shared_events.entry(key) {
                let event = self
                    .prepare_event(&source)
                    .map_err(|_| SelectedReserveError::InvalidBatch)?;
                entry.insert((source, event));
            }
            let cached = &shared_events[&key].1;
            let event = PreparedEvent {
                value: Arc::clone(&cached.value),
                charge: cached.charge,
            };
            if slot
                .status
                .usage
                .messages
                .load(Ordering::Acquire)
                .checked_add(1)
                .is_none_or(|v| v > self.limits.session_messages)
                || slot
                    .status
                    .usage
                    .bytes
                    .load(Ordering::Acquire)
                    .checked_add(event.charge)
                    .is_none_or(|v| v > self.limits.session_bytes)
            {
                return Err(SelectedReserveError::Full);
            }
            total_bytes = total_bytes
                .checked_add(event.charge)
                .ok_or(SelectedReserveError::InvalidBatch)?;
            let recipient = ChatRecipient {
                session_id: slot.identity.session_id,
                client_id: slot.identity.client_id,
                character_id: binding.character_id,
                lease: binding.lease.clone(),
            };
            prepared.push((slot.identity.session_id, selected, recipient, event));
        }
        if !required_seen || exact_count.is_some_and(|count| count != prepared.len()) {
            return Err(SelectedReserveError::Stale);
        }
        let needs_sender_fence = !prepared
            .iter()
            .any(|(session_id, _, _, _)| *session_id == required.0.session_id);
        if needs_sender_fence
            && state.slots[&required.0.session_id]
                .status
                .usage
                .messages
                .load(Ordering::Acquire)
                >= self.limits.session_messages
        {
            return Err(SelectedReserveError::Full);
        }
        if self
            .usage
            .bytes
            .load(Ordering::Acquire)
            .checked_add(total_bytes)
            .is_none_or(|v| v > self.global_bytes)
            || self
                .usage
                .messages
                .load(Ordering::Acquire)
                .checked_add(prepared.len() + usize::from(needs_sender_fence))
                .is_none_or(|v| v > self.global_messages)
        {
            return Err(SelectedReserveError::Full);
        }
        let reservation = state.next_reservation;
        state.next_reservation = reservation
            .checked_add(1)
            .ok_or(SelectedReserveError::Unavailable)?;
        let sender_fence = if needs_sender_fence {
            let slot = &state.slots[&required.0.session_id];
            self.usage.messages.fetch_add(1, Ordering::AcqRel);
            slot.status.usage.messages.fetch_add(1, Ordering::AcqRel);
            Some(CapacityToken {
                global: Arc::clone(&self.usage),
                slot: Arc::clone(&slot.status.usage),
                bytes: 0,
            })
        } else {
            None
        };
        let mut delayed = Vec::new();
        let sessions = (!deferred).then(||
            ReservationTargets::from_ids(prepared.iter().map(|entry| entry.0)));
        for (session_id, selected, recipient, event) in prepared {
            let slot = state
                .slots
                .get_mut(&session_id)
                .expect("selected session held under lock");
            let charge = event.charge;
            self.usage.bytes.fetch_add(charge, Ordering::AcqRel);
            self.usage.messages.fetch_add(1, Ordering::AcqRel);
            slot.status.usage.bytes.fetch_add(charge, Ordering::AcqRel);
            slot.status.usage.messages.fetch_add(1, Ordering::AcqRel);
            let entry = QueueEntry {
                prepared: PreparedDelivery::Broadcast(event.value),
                admitted_seal: None,
                order: 0,
                reservation,
                ready: deferred,
                recipient,
                context_revision: selected.context_revision,
                capacity: CapacityToken {
                    global: Arc::clone(&self.usage),
                    slot: Arc::clone(&slot.status.usage),
                    bytes: charge,
                },
                receipt: None,
            };
            if deferred {
                delayed.push(entry);
            } else {
                place(slot, entry, self);
            }
        }
        if deferred {
            return Ok(Box::new(DeferredReservation {
                hub: self.own.clone(),
                entries: delayed,
                _sender_fence: sender_fence,
            }));
        }
        Ok(Box::new(Reservation {
            hub: self.own.clone(),
            id: reservation,
            sessions: sessions.expect("visible batch has targets"),
            done: false,
            _sender_fence: sender_fence,
        }))
    }
    /// Begin draining one exact selected generation. The sole writer continues
    /// delivering every already-admitted old-context frame in FIFO order.
    pub(crate) fn begin_selected_transition(
        &self,
        identity: OutboundIdentity,
        old: SelectedIdentity,
    ) -> Result<SelectedTransition> {
        self.begin_transition(identity, old, None)
    }
    /// Begin a location transition. New publications to the affected old
    /// scoped channels fail Busy; unrelated chat retains normal FIFO holding.
    pub(crate) fn begin_selected_relocation(
        &self,
        identity: OutboundIdentity,
        old: SelectedIdentity,
        affected: BTreeSet<ChannelId>,
    ) -> Result<SelectedTransition> {
        ensure!(
            affected.len() <= 3 && affected.iter().all(|id| matches!(id,
                ChannelId::Scoped(ChannelScope::Local | ChannelScope::Constellation | ChannelScope::Region, n) if *n > 0)),
            "invalid relocation channel set"
        );
        self.begin_transition(identity, old, Some(affected))
    }
    fn begin_transition(
        &self,
        identity: OutboundIdentity,
        old: SelectedIdentity,
        affected: Option<BTreeSet<ChannelId>>,
    ) -> Result<SelectedTransition> {
        let mut state = self.lock();
        let id = state.next_reservation;
        state.next_reservation = id
            .checked_add(1)
            .ok_or_else(|| anyhow!("outbound reservation exhausted"))?;
        let slot = state
            .slots
            .get_mut(&identity.session_id)
            .ok_or_else(|| anyhow!("outbound session ended"))?;
        ensure!(
            slot.identity == identity && slot_live(slot) && slot.transition.is_none(),
            "selected transition unavailable"
        );
        ensure!(
            slot.binding
                .as_ref()
                .is_some_and(|b| b.character_id == old.character_id
                    && b.context_revision == old.context_revision
                    && selection_live(&b.lease)),
            "selected transition lease changed"
        );
        slot.transition = Some((id, false));
        slot.relocation_affected = affected.map(|channels| (id, channels, false));
        // Feed events from now on wait for the session change; earlier ones are
        // still sent first.
        slot.status.transition_pending.store(true, Ordering::Release);
        // Allocate and publish the cutoff atomically with respect to the
        // writer. A read of an old cutoff must not include a newer append.
        let mut cutoff = slot.status.feed_cutoff();
        *cutoff = self.next_order();
        drop(cutoff);
        Ok(SelectedTransition {
            hub: self.own.clone(),
            drain: Arc::clone(&slot.status.usage),
            identity,
            old,
            id,
            finished: false,
        })
    }
    /// Revoke the bounded set of live sessions for an administratively changed
    /// account. No database work or callbacks run under the hub mutex.
    pub fn close_account(&self, account_id: u64) {
        self.close_account_for(account_id, CloseReason::SubscriptionChanged);
    }
    /// The account logged in again elsewhere: its live sessions end, so the old
    /// client is disconnected and everything it held is released.
    pub fn displace_account(&self, account_id: u64) {
        self.close_account_for(account_id, CloseReason::Displaced);
    }
    /// A GM banned or deactivated the account: its live sessions end, each told why
    /// first (the session sends the notice, then closes).
    pub fn revoke_account(&self, account_id: u64, banned: bool) {
        self.close_account_for(
            account_id,
            if banned { CloseReason::Banned } else { CloseReason::Deactivated },
        );
    }
    fn close_account_for(&self, account_id: u64, reason: CloseReason) {
        let mut state = self.lock();
        for slot in state.slots.values_mut() {
            if slot.identity.account_id == account_id {
                close_slot(slot, reason);
            }
        }
    }
    #[track_caller]
    pub fn close_selected_at(&self, identity: OutboundIdentity, selected: SelectedIdentity) {
        let mut state = self.lock();
        if let Some(slot) = state.slots.get_mut(&identity.session_id)
            && slot.identity == identity
            && slot.binding.as_ref().is_some_and(|binding| {
                binding.character_id == selected.character_id
                    && binding.context_revision == selected.context_revision
            })
        {
            close_slot(slot, CloseReason::AuthorityFailed);
        }
    }
    /// Exact conservative charge used by queue admission, including shared
    /// event storage and the encoder/encryption/write scratch allowance.
    pub fn selected_batch_charge(&self, events: &[Arc<SelectedEvent>]) -> Result<(usize, usize)> {
        ensure!(
            events.len() <= self.limits.session_messages,
            "notification batch limit"
        );
        let mut bytes = 0usize;
        for event in events {
            bytes = bytes
                .checked_add(self.prepare_event(event)?.charge)
                .ok_or_else(|| anyhow!("notification charge overflow"))?;
        }
        Ok((bytes, events.len()))
    }
    fn prepare_event(&self, event: &SelectedEvent) -> Result<PreparedEvent> {
        let value = Arc::new(PreparedBroadcast::new(
            event.name,
            Arc::clone(&event.arguments),
            self.proxy_node_id,
            Arc::clone(&self.table),
            self.wire_limits,
        )?);
        let wire = value.encode(i64::MAX as u64, i64::MAX as u64, self.wire_limits)?;
        let encrypted = wire
            .len()
            .checked_div(8)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| anyhow!("outbound encrypted frame overflow"))?;
        ensure!(
            encrypted
                <= self
                    .wire_limits
                    .bytes
                    .checked_add(8)
                    .ok_or_else(|| anyhow!("outbound frame budget overflow"))?,
            "outbound encrypted frame budget"
        );
        let scratch = wire
            .capacity()
            .checked_add(16)
            .and_then(|n| n.checked_mul(3))
            .and_then(|n| n.checked_add(HEADER_SCRATCH_BYTES))
            .ok_or_else(|| anyhow!("outbound scratch budget overflow"))?;
        let charge = value
            .retained_heap_bytes()
            .checked_add(scratch)
            .and_then(|n| n.checked_add(std::mem::size_of::<QueueEntry>()))
            .ok_or_else(|| anyhow!("outbound retained budget overflow"))?;
        Ok(PreparedEvent { value, charge })
    }
    /// One pump consumes this event; token release retains a wake permit even
    /// if it precedes the wait. Always retry admission after another wake too.
    pub async fn capacity_changed(&self) {
        self.usage.changed.notified().await;
    }
    pub(crate) fn capacity_revision(&self) -> usize {
        self.usage.revision.load(Ordering::Acquire)
    }
    /// Multiple bounded jobs can wait without stealing another pump's wake.
    /// Capture the revision before attempting admission, including its SQL work.
    pub(crate) async fn wait_capacity_change(&self, observed: usize) {
        loop {
            let changed = self.usage.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.capacity_revision() != observed {
                return;
            }
            changed.await;
        }
    }
    /// Pin the exact revision for a skills transaction. Merely checking
    /// live_selected is insufficient: SQL commits the move before the writer
    /// publishes it. No lock crosses a database operation or socket write.
    pub(crate) fn pin_skill_context(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
    ) -> std::result::Result<SkillContext, SelectedReserveError> {
        let state = self.lock();
        if !self.is_healthy() {
            return Err(SelectedReserveError::Unavailable);
        }
        let slot = state.slots.get(&identity.session_id)
            .filter(|slot| slot.identity == identity && slot_live(slot))
            .ok_or(SelectedReserveError::Stale)?;
        if !slot.binding.as_ref().is_some_and(|binding| {
            binding.character_id == selected.character_id
                && binding.context_revision == selected.context_revision
                && selection_live(&binding.lease)
        }) {
            return Err(SelectedReserveError::Stale);
        }
        if slot.transition.is_some() || slot.status.reading_skills.swap(true, Ordering::AcqRel) {
            return Err(SelectedReserveError::Transition);
        }
        Ok(SkillContext {
            status: Arc::clone(&slot.status),
            usage: Arc::clone(&self.usage),
        })
    }
    pub fn live_selected(&self, identity: OutboundIdentity) -> Option<SelectedIdentity> {
        let state = self.lock();
        if !self.is_healthy() {
            return None;
        }
        let slot = state.slots.get(&identity.session_id)?;
        if slot.identity != identity || !slot_live(slot) {
            return None;
        }
        let binding = slot.binding.as_ref()?;
        selection_live(&binding.lease).then_some(SelectedIdentity {
            character_id: binding.character_id,
            context_revision: binding.context_revision,
        })
    }
    /// Nonblocking failure handoff to the one connection writer.
    #[track_caller]
    pub fn close_selected(&self, identity: OutboundIdentity, character_id: u64) {
        let mut state = self.lock();
        if let Some(slot) = state.slots.get_mut(&identity.session_id)
            && slot.identity == identity
            && slot
                .binding
                .as_ref()
                .is_some_and(|binding| binding.character_id == character_id)
        {
            close_slot(slot, CloseReason::AuthorityFailed);
        }
    }
    pub fn selected_is_live(&self, identity: OutboundIdentity, character_id: u64) -> bool {
        let state = self.lock();
        self.is_healthy()
            && state.slots.get(&identity.session_id).is_some_and(|slot| {
                slot.identity == identity
                    && slot_live(slot)
                    && slot.binding.as_ref().is_some_and(|binding| {
                        binding.character_id == character_id && selection_live(&binding.lease)
                    })
            })
    }
    /// A hub with the configuration's default limits (tests, tools).
    pub fn new(
        proxy_node_id: u64,
        session_capacity: usize,
        table: Arc<[Vec<u8>]>,
        wire_limits: Limits,
    ) -> Result<Arc<Self>> {
        let limits = OutboundLimits::from_config(&crucysian_tools::ServerLimits::default());
        Self::new_with(proxy_node_id, session_capacity, table, wire_limits, limits)
    }
    pub fn new_with(
        proxy_node_id: u64,
        session_capacity: usize,
        table: Arc<[Vec<u8>]>,
        wire_limits: Limits,
        limits: OutboundLimits,
    ) -> Result<Arc<Self>> {
        positive(proxy_node_id)?;
        ensure!(
            proxy_node_id < CLIENT_STRIDE,
            "proxy node cannot be represented in client identity"
        );
        ensure!(session_capacity > 0, "invalid outbound session capacity");
        ensure!(
            limits.session_messages > 0
                && limits.session_bytes > 0
                && limits.broadcast_recipients > 0
                && limits.client_calls > 0
                && limits.client_calls_per_session > 0
                && limits.client_call_bytes > 0
                && limits.feed_backlog > 1
                && limits.feed_trim_interval > 0
                && limits.feed_run > 0,
            "invalid outbound limits"
        );
        ensure!(
            wire_limits.bytes > 0
                && wire_limits.nodes > 0
                && wire_limits.depth > 0
                && wire_limits.container_items > 0
                && wire_limits.shared > 0,
            "invalid outbound wire limits"
        );
        let global_bytes = session_capacity
            .checked_mul(limits.session_bytes)
            .ok_or_else(|| anyhow!("outbound byte budget overflow"))?;
        let global_messages = session_capacity
            .checked_mul(limits.session_messages)
            .ok_or_else(|| anyhow!("outbound message budget overflow"))?;
        Ok(Arc::new_cyclic(|own| Self {
            own: own.clone(),
            proxy_node_id,
            session_capacity,
            limits,
            next_order: AtomicU64::new(1),
            table,
            wire_limits,
            state: Mutex::new(State {
                slots: BTreeMap::new(),
                by_character: HashMap::new(),
                next_reservation: 1,
                next_call_id: 1,
            }),
            healthy: AtomicBool::new(true),
            usage: Arc::new(AtomicUsage::default()),
            allocated_slots: Arc::new(AtomicUsize::new(0)),
            global_bytes,
            global_messages,
            pending_calls: Arc::new(AtomicUsize::new(0)),
        }))
    }
    pub fn register(&self, identity: OutboundIdentity) -> Result<OutboundSession> {
        positive(identity.session_id)?;
        positive(identity.client_id)?;
        positive(identity.account_id)?;
        ensure!(
            identity.client_id % CLIENT_STRIDE == self.proxy_node_id,
            "client identity belongs to another proxy"
        );
        let mut state = self.lock();
        ensure!(self.is_healthy(), "outbound authority unavailable");
        ensure!(
            self.allocated_slots.load(Ordering::Acquire) < self.session_capacity,
            "outbound session capacity reached"
        );
        ensure!(
            !state.slots.contains_key(&identity.session_id)
                && !state
                    .slots
                    .values()
                    .any(|slot| slot.identity.client_id == identity.client_id),
            "outbound identity already registered"
        );
        let auth = Arc::new(AuthenticationMarker {
            live: AtomicBool::new(true),
        });
        self.allocated_slots.fetch_add(1, Ordering::AcqRel);
        let status = Arc::new(SlotStatus {
            live: AtomicBool::new(true),
            reason: AtomicU8::new(0),
            reading_skills: AtomicBool::new(false),
            failure_site: std::sync::OnceLock::new(),
            receiver_taken: AtomicBool::new(false),
            notify: Notify::new(),
            closed: Notify::new(),
            usage: Arc::new(AtomicUsage::default()),
            allocated_slots: Arc::clone(&self.allocated_slots),
            context_changes: Mutex::new(Vec::new()),
            context_wake: Notify::new(),
            combat_loss: Mutex::new(None),
            combat_wake: Notify::new(),
            feeds: Mutex::new(Vec::new()),
            recheck_feeds: AtomicBool::new(false),
            queued: AtomicBool::new(false),
            sealed_at: Mutex::new(u64::MAX),
            transition_pending: AtomicBool::new(false),
        });
        state.slots.insert(
            identity.session_id,
            Slot {
                queue: VecDeque::new(),
                held_chat: VecDeque::new(),
                transition: None,
                relocation_affected: None,
                identity,
                auth: Arc::downgrade(&auth),
                binding: None,
                status: Arc::clone(&status),
                calls: BTreeMap::new(),
            },
        );
        Ok(OutboundSession {
            hub: self.own.clone(),
            identity,
            auth,
            status,
        })
    }
    pub fn limits(&self) -> OutboundLimits {
        self.limits
    }
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
    pub fn usage(&self) -> OutboundUsage {
        OutboundUsage {
            reserved_bytes: self.usage.bytes.load(Ordering::Acquire),
            messages: self.usage.messages.load(Ordering::Acquire),
            session_slots: self.allocated_slots.load(Ordering::Acquire),
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| {
            self.healthy.store(false, Ordering::Release);
            let mut state = poisoned.into_inner();
            for slot in state.slots.values_mut() {
                close_slot(slot, CloseReason::AuthorityFailed);
            }
            state
        })
    }
    fn close_exact(
        &self,
        identity: OutboundIdentity,
        auth: &Weak<AuthenticationMarker>,
        reason: CloseReason,
        remove: bool,
    ) {
        let mut state = self.lock();
        if state
            .slots
            .get(&identity.session_id)
            .is_some_and(|slot| slot.identity == identity && slot.auth.ptr_eq(auth))
        {
            if remove {
                if let Some(mut slot) = state.slots.remove(&identity.session_id) {
                    if let Some(binding) = &slot.binding {
                        state.unindex_binding(binding.character_id, identity.session_id);
                    }
                    close_slot(&mut slot, reason);
                }
            } else if let Some(slot) = state.slots.get_mut(&identity.session_id) {
                close_slot(slot, reason);
            }
        }
    }
    fn fail(&self) {
        self.healthy.store(false, Ordering::Release);
        for slot in self.lock().slots.values_mut() {
            close_slot(slot, CloseReason::AuthorityFailed);
        }
    }
    fn finish(&self, reservation: u64, sessions: &ReservationTargets, commit: bool) {
        let mut state = self.lock();
        // A broadcast may commit one reservation per recipient. Scanning
        // every session for each message made that quadratic under this lock.
        for session in sessions.ids() {
            let Some(slot) = state.slots.get_mut(session) else { continue };
            let mut touched = false;
            let mut index = 0;
            while index < slot.queue.len() {
                if slot.queue[index].reservation != reservation {
                    index += 1;
                    continue;
                }
                touched = true;
                let live = slot_live(slot)
                    && matches_recipient(slot, &slot.queue[index].recipient)
                    && selection_live(&slot.queue[index].recipient.lease);
                if commit && live {
                    slot.queue[index].ready = true;
                    index += 1;
                } else {
                    slot.queue.remove(index);
                }
            }
            let mut index = 0;
            while index < slot.held_chat.len() {
                if slot.held_chat[index].reservation != reservation {
                    index += 1;
                    continue;
                }
                touched = true;
                let live = slot_live(slot)
                    && matches_recipient(slot, &slot.held_chat[index].recipient)
                    && selection_live(&slot.held_chat[index].recipient.lease);
                if commit && live {
                    slot.held_chat[index].ready = true;
                    index += 1;
                } else {
                    slot.held_chat.remove(index);
                }
            }
            if touched {
                slot.status.notify.notify_one();
            }
        }
    }
    /// Reserve ordered notifications for this exact authenticated selected lease.
    /// Preparation may encode graphs: invoke on a bounded worker, never the tick.
    pub fn reserve_selected(
        &self,
        identity: OutboundIdentity,
        character_id: u64,
        events: &[Arc<SelectedEvent>],
    ) -> Result<Box<dyn ChatPublication>> {
        self.try_reserve_selected(identity, character_id, events)
            .map_err(|error| {
                if error == SelectedReserveError::Full {
                    self.close_selected(identity, character_id);
                }
                anyhow!(error)
            })
    }
    /// A full mailbox remains live; retry only after actual capacity is released.
    pub fn try_reserve_selected(
        &self,
        identity: OutboundIdentity,
        character_id: u64,
        events: &[Arc<SelectedEvent>],
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError> {
        self.try_selected(identity, character_id, None, events, None, None)
    }
    pub fn reserve_selected_at(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
        events: &[Arc<SelectedEvent>],
    ) -> Result<Box<dyn ChatPublication>> {
        self.try_reserve_selected_at(identity, selected, events)
            .map_err(|error| {
                if error == SelectedReserveError::Full {
                    self.close_selected(identity, selected.character_id);
                }
                anyhow!(error)
            })
    }
    pub fn try_reserve_selected_at(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
        events: &[Arc<SelectedEvent>],
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError> {
        self.try_selected(
            identity,
            selected.character_id,
            Some(selected.context_revision),
            events,
            None,
            None,
        )
    }
    pub(crate) fn try_reserve_selected_with_receipt(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
        events: &[Arc<SelectedEvent>],
        receipt: WriteReceipt,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError> {
        if events.is_empty() {
            return Err(SelectedReserveError::InvalidBatch);
        }
        self.try_selected(
            identity,
            selected.character_id,
            Some(selected.context_revision),
            events,
            Some(receipt),
            None,
        )
    }
    /// Commit makes the reservation visible; only the receiver reports final
    /// encrypted socket write. Await it off SQL and with a caller-owned deadline.
    /// The session must service outbound notifications while its RPC is pending.
    #[allow(clippy::type_complexity)]
    pub(crate) fn try_reserve_selected_ack(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
        events: &[Arc<SelectedEvent>],
    ) -> std::result::Result<
        (
            Box<dyn ChatPublication>,
            tokio::sync::oneshot::Receiver<bool>,
        ),
        SelectedReserveError,
    > {
        let (send, receive) = tokio::sync::oneshot::channel();
        let receipt = WriteReceipt::new(move |success| {
            let _ = send.send(success);
        });
        let publication =
            self.try_reserve_selected_with_receipt(identity, selected, events, receipt)?;
        Ok((publication, receive))
    }
    fn try_selected(
        &self,
        identity: OutboundIdentity,
        character_id: u64,
        expected_revision: Option<u64>,
        events: &[Arc<SelectedEvent>],
        receipt: Option<WriteReceipt>,
        prepared: Option<&PreparedEvent>,
    ) -> std::result::Result<Box<dyn ChatPublication>, SelectedReserveError> {
        // A shared encoding stands for exactly one event.
        if events.len() > self.limits.session_messages || (prepared.is_some() && events.len() != 1) {
            return Err(SelectedReserveError::InvalidBatch);
        }
        if !self.is_healthy() {
            return Err(SelectedReserveError::Unavailable);
        }
        if events.is_empty() {
            if receipt.is_some() {
                return Err(SelectedReserveError::InvalidBatch);
            }
            let state = self.lock();
            let slot = state
                .slots
                .get(&identity.session_id)
                .filter(|slot| slot.identity == identity && slot_live(slot))
                .ok_or(SelectedReserveError::Stale)?;
            let binding = slot
                .binding
                .as_ref()
                .filter(|binding| {
                    binding.character_id == character_id
                        && selection_live(&binding.lease)
                        && expected_revision
                            .is_none_or(|revision| revision == binding.context_revision)
                })
                .ok_or(SelectedReserveError::Stale)?;
            let _ = binding;
            if slot.transition.is_some() {
                return Err(SelectedReserveError::Transition);
            }
            if slot.status.usage.messages.load(Ordering::Acquire) >= self.limits.session_messages
                || self.usage.messages.load(Ordering::Acquire) >= self.global_messages
            {
                return Err(SelectedReserveError::Full);
            }
            self.usage.messages.fetch_add(1, Ordering::AcqRel);
            slot.status.usage.messages.fetch_add(1, Ordering::AcqRel);
            return Ok(Box::new(SelectionFence {
                _capacity: CapacityToken {
                    global: Arc::clone(&self.usage),
                    slot: Arc::clone(&slot.status.usage),
                    bytes: 0,
                },
            }));
        }
        let recipient = (|| -> Result<_> {
            let state = self.lock();
            let slot = state
                .slots
                .get(&identity.session_id)
                .ok_or_else(|| anyhow!("notification session ended"))?;
            ensure!(
                slot.identity == identity && slot_live(slot),
                "notification authentication changed"
            );
            let binding = slot
                .binding
                .as_ref()
                .ok_or_else(|| anyhow!("notification selection not attached"))?;
            ensure!(
                binding.character_id == character_id && selection_live(&binding.lease),
                "notification selection ended"
            );
            ensure!(
                expected_revision.is_none_or(|expected| expected == binding.context_revision),
                "notification context revision changed"
            );
            Ok(ChatRecipient {
                session_id: identity.session_id,
                client_id: identity.client_id,
                character_id,
                lease: binding.lease.clone(),
            })
        })()
        .map_err(|_| SelectedReserveError::Stale)?;
        let batch = events
            .iter()
            .map(|event| SelectedDeliveryItem {
                recipient: recipient.clone(),
                event: Arc::clone(event),
                channel: None,
                prepared: prepared.cloned(),
            })
            .collect::<Vec<_>>();
        self.reserve_notifications(&batch, receipt, false, false)
            .map_err(|error| {
                if !self.is_healthy() {
                    SelectedReserveError::Unavailable
                } else if error.slow.is_empty() {
                    SelectedReserveError::Transition
                } else if !self.selected_is_live(identity, character_id) {
                    SelectedReserveError::Stale
                } else {
                    SelectedReserveError::Full
                }
            })
    }
    fn reserve_notifications(
        &self,
        batch: &[SelectedDeliveryItem],
        mut receipt: Option<WriteReceipt>,
        hold_while_sealed: bool,
        deferred: bool,
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
        if batch.len() > self.limits.broadcast_recipients || (deferred && receipt.is_some()) {
            self.fail();
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning: vec![],
            });
        }
        // Fast identity/count rejection precedes preparation. Final byte/identity
        // validation repeats after preparation, under the same admission mutex.
        {
            let state = self.lock();
            if !self.is_healthy() {
                return Err(ChatBackpressure {
                    slow: vec![],
                    transitioning: vec![],
                });
            }
            let mut counts = BTreeMap::<u64, usize>::new();
            let mut slow = Vec::new();
            let mut transitioning = Vec::new();
            for item in batch {
                if hold_while_sealed
                    && state
                        .slots
                        .get(&item.recipient.session_id)
                        .is_some_and(|slot| {
                            recipient_live(slot, &item.recipient)
                                && item.channel.as_ref().is_some_and(|channel| {
                                    slot.relocation_affected
                                        .as_ref()
                                        .is_some_and(|(_, affected, _)| affected.contains(channel))
                                })
                        })
                {
                    add_slow(&mut transitioning, &item.recipient);
                    continue;
                }
                if !hold_while_sealed
                    && state
                        .slots
                        .get(&item.recipient.session_id)
                        .is_some_and(|slot| slot.transition.is_some_and(|(_, sealed)| sealed))
                {
                    return Err(ChatBackpressure {
                        slow: vec![],
                        transitioning: vec![],
                    });
                }
                let Some(slot) = state.slots.get(&item.recipient.session_id).filter(|slot| {
                    recipient_live(slot, &item.recipient)
                        && (hold_while_sealed || !slot.transition.is_some_and(|(_, sealed)| sealed))
                }) else {
                    add_slow(&mut slow, &item.recipient);
                    continue;
                };
                let count = counts.entry(item.recipient.session_id).or_default();
                *count += 1;
                let valid = slot
                    .status
                    .usage
                    .messages
                    .load(Ordering::Acquire)
                    .checked_add(*count)
                    .is_some_and(|total| total <= self.limits.session_messages);
                if !valid {
                    add_slow(&mut slow, &item.recipient);
                }
            }
            if !transitioning.is_empty() {
                return Err(ChatBackpressure {
                    slow: vec![],
                    transitioning,
                });
            }
            if !slow.is_empty() {
                return Err(ChatBackpressure {
                    slow,
                    transitioning: vec![],
                });
            }
        }
        let mut prepared = BTreeMap::<usize, PreparedEvent>::new();
        let mut totals = BTreeMap::<u64, (usize, usize)>::new();
        for item in batch {
            let key = Arc::as_ptr(&item.event) as usize;
            if let std::collections::btree_map::Entry::Vacant(entry) = prepared.entry(key) {
                let result = match &item.prepared {
                    Some(shared) => Ok(shared.clone()),
                    None => self.prepare_event(&item.event),
                };
                let Ok(value) = result else {
                    self.fail();
                    return Err(ChatBackpressure {
                        slow: vec![],
                        transitioning: vec![],
                    });
                };
                entry.insert(value);
            }
            let total = totals.entry(item.recipient.session_id).or_default();
            let Some(bytes) = total.0.checked_add(prepared[&key].charge) else {
                self.fail();
                return Err(ChatBackpressure {
                    slow: vec![],
                    transitioning: vec![],
                });
            };
            total.0 = bytes;
            total.1 += 1;
            // This also bounds all distinct prepared buffers by the derived
            // global per-slot budget (plus one bounded preparation in progress).
            if total.0 > self.limits.session_bytes {
                return Err(ChatBackpressure {
                    slow: vec![item.recipient.clone()],
                    transitioning: vec![],
                });
            }
        }
        let mut state = self.lock();
        if !self.is_healthy() {
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning: vec![],
            });
        }
        let mut slow = Vec::new();
        let mut transitioning = Vec::new();
        for item in batch {
            if hold_while_sealed
                && state
                    .slots
                    .get(&item.recipient.session_id)
                    .is_some_and(|slot| {
                        recipient_live(slot, &item.recipient)
                            && item.channel.as_ref().is_some_and(|channel| {
                                slot.relocation_affected
                                    .as_ref()
                                    .is_some_and(|(_, affected, _)| affected.contains(channel))
                            })
                    })
            {
                add_slow(&mut transitioning, &item.recipient);
                continue;
            }
            if !hold_while_sealed
                && state
                    .slots
                    .get(&item.recipient.session_id)
                    .is_some_and(|slot| slot.transition.is_some_and(|(_, sealed)| sealed))
            {
                return Err(ChatBackpressure {
                    slow: vec![],
                    transitioning: vec![],
                });
            }
            let valid = state
                .slots
                .get(&item.recipient.session_id)
                .is_some_and(|slot| {
                    let (bytes, messages) = totals[&item.recipient.session_id];
                    recipient_live(slot, &item.recipient)
                        && slot
                            .status
                            .usage
                            .bytes
                            .load(Ordering::Acquire)
                            .checked_add(bytes)
                            .is_some_and(|n| n <= self.limits.session_bytes)
                        && slot
                            .status
                            .usage
                            .messages
                            .load(Ordering::Acquire)
                            .checked_add(messages)
                            .is_some_and(|n| n <= self.limits.session_messages)
                });
            if !valid {
                add_slow(&mut slow, &item.recipient);
            }
        }
        if !transitioning.is_empty() {
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning,
            });
        }
        if !slow.is_empty() {
            return Err(ChatBackpressure {
                slow,
                transitioning: vec![],
            });
        }
        let added_bytes = totals
            .values()
            .try_fold(0usize, |sum, (bytes, _)| sum.checked_add(*bytes));
        if added_bytes
            .and_then(|bytes| self.usage.bytes.load(Ordering::Acquire).checked_add(bytes))
            .is_none_or(|n| n > self.global_bytes)
            || self
                .usage
                .messages
                .load(Ordering::Acquire)
                .checked_add(batch.len())
                .is_none_or(|n| n > self.global_messages)
        {
            // Live/retiring slot permits make a global-only overflow impossible
            // after all per-slot checks. Treat a violated invariant as authority
            // failure instead of blaming an otherwise healthy recipient.
            self.healthy.store(false, Ordering::Release);
            for slot in state.slots.values_mut() {
                close_slot(slot, CloseReason::AuthorityFailed);
            }
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning: vec![],
            });
        }
        let reservation = state.next_reservation;
        let Some(next) = reservation.checked_add(1) else {
            self.healthy.store(false, Ordering::Release);
            for slot in state.slots.values_mut() {
                close_slot(slot, CloseReason::AuthorityFailed);
            }
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning: vec![],
            });
        };
        state.next_reservation = next;
        let mut delayed = Vec::new();
        for (index, item) in batch.iter().enumerate() {
            let prepared = &prepared[&(Arc::as_ptr(&item.event) as usize)];
            let slot = state
                .slots
                .get_mut(&item.recipient.session_id)
                .expect("validated complete batch");
            let charge = prepared.charge;
            self.usage.bytes.fetch_add(charge, Ordering::AcqRel);
            self.usage.messages.fetch_add(1, Ordering::AcqRel);
            slot.status.usage.bytes.fetch_add(charge, Ordering::AcqRel);
            slot.status.usage.messages.fetch_add(1, Ordering::AcqRel);
            let capacity = CapacityToken {
                global: Arc::clone(&self.usage),
                slot: Arc::clone(&slot.status.usage),
                bytes: charge,
            };
            let entry = QueueEntry {
                capacity,
                // We checked the channel against relocation_affected under
                // this same lock. The reservation's charge prevents a second
                // barrier from sealing until this event is consumed.
                admitted_seal: match slot.transition {
                    Some((id, true)) if deferred && hold_while_sealed && item.channel.is_some() => {
                        std::num::NonZeroU64::new(id)
                    }
                    _ => None,
                },
                order: 0,
                reservation,
                ready: deferred,
                recipient: item.recipient.clone(),
                context_revision: slot
                    .binding
                    .as_ref()
                    .expect("validated selected binding")
                    .context_revision,
                prepared: PreparedDelivery::Broadcast(Arc::clone(&prepared.value)),
                receipt: if index + 1 == batch.len() {
                    receipt.take()
                } else {
                    None
                },
            };
            if deferred {
                delayed.push(entry);
            } else if hold_while_sealed && slot.transition.is_some_and(|(_, sealed)| sealed) {
                slot.held_chat.push_back(entry);
            } else {
                place(slot, entry, self);
            }
        }
        if deferred {
            return Ok(Box::new(DeferredReservation {
                hub: self.own.clone(),
                entries: delayed,
                _sender_fence: None,
            }));
        }
        Ok(Box::new(Reservation {
            hub: self.own.clone(),
            id: reservation,
            sessions: ReservationTargets::from_ids(totals.keys().copied()),
            done: false,
            _sender_fence: None,
        }))
    }
}

/// A single reader independent of the message quota, so a batch can still
/// use the entire mailbox. Drop may run inside a write receipt or teardown.
pub(crate) struct SkillContext {
    status: Arc<SlotStatus>,
    usage: Arc<AtomicUsage>,
}
impl Drop for SkillContext {
    fn drop(&mut self) {
        self.status.reading_skills.store(false, Ordering::Release);
        self.status.usage.changed.notify_waiters();
        // Wake transitions even if the last callback already left the queue.
        // The revision also covers a release just before the waiter registers.
        self.usage.revision.fetch_add(1, Ordering::Release);
        self.usage.changed.notify_waiters();
    }
}

/// A bounded transition barrier; after seal, only chat may be admitted, held
/// without delivery and charged to the same global and selected capacity.
pub(crate) struct SelectedTransition {
    hub: Weak<OutboundHub>,
    drain: Arc<AtomicUsage>,
    identity: OutboundIdentity,
    old: SelectedIdentity,
    id: u64,
    finished: bool,
}
impl SelectedTransition {
    /// A context change depends only on this session's queue, receipts,
    /// skill reader and feeds. Other sessions freeing global capacity
    /// cannot drain it. Arm before rechecking, so even a final receipt
    /// arriving between the check and the first await cannot be missed.
    pub(crate) async fn seal_by(&self, deadline: tokio::time::Instant) -> Result<bool> {
        loop {
            let cleared = self.drain.changed.notified();
            tokio::pin!(cleared);
            cleared.as_mut().enable();
            if self.try_seal()? {
                return Ok(true);
            }
            if tokio::time::timeout_at(deadline, cleared).await.is_err() {
                return Ok(false);
            }
        }
    }

    pub(crate) fn verify_relocation(
        &self,
        recipient: &ChatRecipient,
        revision: u64,
        affected: &BTreeSet<ChannelId>,
    ) -> Result<()> {
        ensure!(
            self.identity.session_id == recipient.session_id
                && self.identity.client_id == recipient.client_id
                && self.old.character_id == recipient.character_id
                && self.old.context_revision == revision,
            "relocation selected identity changed"
        );
        let hub = self.hub.upgrade().context("outbound hub ended")?;
        let state = hub.lock();
        let slot = state
            .slots
            .get(&self.identity.session_id)
            .context("outbound session ended")?;
        ensure!(
            slot.identity == self.identity
                && slot_live(slot)
                && slot.transition == Some((self.id, true))
                && recipient_live(slot, recipient)
                && slot
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.context_revision == revision)
                && slot
                    .relocation_affected
                    .as_ref()
                    .is_some_and(|(id, channels, committed)| *id == self.id
                        && channels == affected
                        && !*committed),
            "relocation barrier or lease changed"
        );
        Ok(())
    }
    /// Called by the ordered chat worker after its durable CAS and membership
    /// update, before it releases the chat mutex. Precommit cancellation must
    /// no longer roll back a committed location.
    pub(crate) fn mark_relocation_committed(&self) -> Result<()> {
        let hub = self.hub.upgrade().context("outbound hub ended")?;
        let mut state = hub.lock();
        let slot = state
            .slots
            .get_mut(&self.identity.session_id)
            .context("outbound session ended")?;
        ensure!(
            slot.identity == self.identity
                && slot_live(slot)
                && slot.transition == Some((self.id, true)),
            "relocation barrier ended"
        );
        let Some((id, _, committed)) = slot.relocation_affected.as_mut() else {
            anyhow::bail!("not a relocation barrier")
        };
        ensure!(*id == self.id && !*committed, "relocation barrier changed");
        *committed = true;
        Ok(())
    }
    /// Atomically seals only once all old-generation entries and in-flight
    /// write receipts have drained. Repeated calls are nonblocking.
    pub(crate) fn try_seal(&self) -> Result<bool> {
        let hub = self
            .hub
            .upgrade()
            .ok_or_else(|| anyhow!("outbound hub ended"))?;
        let mut state = hub.lock();
        let slot = state
            .slots
            .get_mut(&self.identity.session_id)
            .ok_or_else(|| anyhow!("outbound session ended"))?;
        ensure!(
            slot.identity == self.identity
                && slot_live(slot)
                && slot.transition.is_some_and(|(id, _)| id == self.id),
            "selected transition ended"
        );
        if slot.transition == Some((self.id, true)) {
            return Ok(true);
        }
        if !slot.queue.is_empty()
            || slot.status.usage.messages.load(Ordering::Acquire) != 0
            || slot.status.reading_skills.load(Ordering::Acquire)
        {
            return Ok(false);
        }
        let sealed_at = *slot.status.feed_cutoff();
        let session = self.identity.session_id;
        let feeds = slot.status.feeds.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A feed advances its cursor only after charging the in-flight write.
        // Read usage *after* the cursors. Publishing the seal any sooner lets
        // held chat charge the very drain it must wait behind.
        if !feeds.iter().all(|feed| feed.sent_before(session, sealed_at))
            || slot.status.usage.messages.load(Ordering::Acquire) != 0
        {
            return Ok(false);
        }
        slot.transition = Some((self.id, true));
        Ok(true)
    }
    /// Charge and prepare events before SQL commit, held behind this exact
    /// sealed transition. Commit the reservation after durability; frames become
    /// visible only when the session change has completed and this barrier opens.
    pub(crate) fn reserve_after(&self,events:&[Arc<SelectedEvent>])
        -> Result<Box<dyn ChatPublication>> {
        let hub=self.hub.upgrade().context("outbound hub ended")?;
        let recipient={
            let state=hub.lock();
            let slot=state.slots.get(&self.identity.session_id).context("transition session ended")?;
            ensure!(slot.identity==self.identity && slot_live(slot)
                && slot.transition==Some((self.id,true)),"transition not sealed");
            let binding=slot.binding.as_ref().context("transition selection missing")?;
            ensure!(binding.character_id==self.old.character_id
                && binding.context_revision==self.old.context_revision
                && selection_live(&binding.lease),"transition selection changed");
            ChatRecipient{session_id:self.identity.session_id,client_id:self.identity.client_id,
                character_id:self.old.character_id,lease:binding.lease.clone()}
        };
        let batch=events.iter().map(|event|SelectedDeliveryItem{recipient:recipient.clone(),
            event:Arc::clone(event),channel:None,prepared:None}).collect::<Vec<_>>();
        // Existing held-delivery accounting is also used by chat while a
        // transition is sealed. No new queue or independently writable state.
        hub.reserve_notifications(&batch,None,true,false)
            .map_err(|_|crucysian_storage::Error::PublicationBusy.into())
    }
    pub(crate) fn commit(mut self, new: SelectedIdentity) -> Result<()> {
        ensure!(
            self.old.character_id == new.character_id
                && self.old.context_revision.checked_add(1) == Some(new.context_revision),
            "invalid selected generation"
        );
        let hub = self
            .hub
            .upgrade()
            .ok_or_else(|| anyhow!("outbound hub ended"))?;
        {
            let mut state = hub.lock();
            let slot = state
                .slots
                .get_mut(&self.identity.session_id)
                .ok_or_else(|| anyhow!("outbound session ended"))?;
            ensure!(
                slot.identity == self.identity
                    && slot_live(slot)
                    && slot.transition == Some((self.id, true))
                    && slot.queue.is_empty(),
                "selected transition not sealed"
            );
            ensure!(
                slot.relocation_affected
                    .as_ref()
                    .is_none_or(|(id, _, committed)| *id == self.id && *committed),
                "relocation authority not committed"
            );
            let binding = slot
                .binding
                .as_mut()
                .ok_or_else(|| anyhow!("selected lease unavailable"))?;
            ensure!(
                binding.character_id == self.old.character_id
                    && binding.context_revision == self.old.context_revision
                    && selection_live(&binding.lease),
                "selected lease changed"
            );
            binding.context_revision = new.context_revision;
            slot.calls.clear();
            for entry in &mut slot.held_chat {
                entry.context_revision = new.context_revision;
            }
            place_held(slot, &hub);
            slot.transition = None;
            slot.relocation_affected = None;
            *slot.status.feed_cutoff() = u64::MAX;
            slot.status.transition_pending.store(false, Ordering::Release);
            slot.status.notify.notify_one();
        }
        hub.usage.revision.fetch_add(1, Ordering::Release);
        hub.usage.changed.notify_waiters();
        hub.usage.changed.notify_one();
        self.finished = true;
        Ok(())
    }
}
impl Drop for SelectedTransition {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(hub) = self.hub.upgrade() {
            {
                let mut state = hub.lock();
                if let Some(slot) = state.slots.get_mut(&self.identity.session_id)
                    && slot.identity == self.identity
                    && slot.transition.is_some_and(|(id, _)| id == self.id)
                {
                    if slot
                        .relocation_affected
                        .as_ref()
                        .is_some_and(|(_, _, committed)| *committed)
                    {
                        close_slot(slot, CloseReason::AuthorityFailed);
                    } else {
                        place_held(slot, &hub);
                    }
                    slot.transition = None;
                    slot.relocation_affected = None;
                    *slot.status.feed_cutoff() = u64::MAX;
                    slot.status.transition_pending.store(false, Ordering::Release);
                    slot.status.notify.notify_one();
                }
            }
            hub.usage.revision.fetch_add(1, Ordering::Release);
            hub.usage.changed.notify_waiters();
            hub.usage.changed.notify_one();
        }
    }
}
impl Drop for OutboundHub {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for slot in state.slots.values_mut() {
            close_slot(slot, CloseReason::HubClosed);
        }
    }
}
impl OutboundHub {
    fn reserve_chat_batch(
        &self,
        batch: &[ChatDeliveryItem],
        deferred: bool,
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
        if batch.len() > self.limits.broadcast_recipients {
            self.fail();
            return Err(ChatBackpressure {
                slow: vec![],
                transitioning: vec![],
            });
        }
        let mut events = BTreeMap::new();
        let batch = batch
            .iter()
            .map(|item| {
                let event = events
                    .entry(Arc::as_ptr(&item.event) as usize)
                    .or_insert_with(|| {
                        Arc::new(SelectedEvent {
                            name: "OnLSC",
                            arguments: Arc::clone(&item.event.arguments),
                        })
                    });
                SelectedDeliveryItem {
                    recipient: item.recipient.clone(),
                    event: Arc::clone(event),
                    channel: Some(item.event.channel.clone()),
                    prepared: None,
                }
            })
            .collect::<Vec<_>>();
        self.reserve_notifications(&batch, None, true, deferred)
    }
}
impl ChatDelivery for OutboundHub {
    fn reserve(
        &self,
        batch: &[ChatDeliveryItem],
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
        self.reserve_chat_batch(batch, false)
    }
    fn reserve_deferred(
        &self,
        batch: &[ChatDeliveryItem],
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
        self.reserve_chat_batch(batch, true)
    }
    fn cancel_precommit_relocations(&self, recipients: &[ChatRecipient]) -> bool {
        let mut state = self.lock();
        if recipients.iter().any(|recipient| {
            state.slots.get(&recipient.session_id).is_some_and(|slot| {
                recipient_live(slot, recipient)
                    && slot
                        .relocation_affected
                        .as_ref()
                        .is_some_and(|(_, _, committed)| *committed)
            })
        }) {
            return false;
        }
        for recipient in recipients {
            if let Some(slot) = state.slots.get_mut(&recipient.session_id)
                && recipient_live(slot, recipient)
                && let Some((id, _, false)) = &slot.relocation_affected
                && slot
                    .transition
                    .is_some_and(|(transition, _)| transition == *id)
            {
                place_held(slot, self);
                slot.transition = None;
                slot.relocation_affected = None;
                *slot.status.feed_cutoff() = u64::MAX;
                slot.status.transition_pending.store(false, Ordering::Release);
                slot.status.notify.notify_one();
            }
        }
        drop(state);
        self.usage.revision.fetch_add(1, Ordering::Release);
        self.usage.changed.notify_waiters();
        self.usage.changed.notify_one();
        true
    }
    fn request_close(&self, slow: &[ChatRecipient]) {
        let mut state = self.lock();
        for recipient in slow {
            if let Some(slot) = state.slots.get_mut(&recipient.session_id)
                && matches_recipient(slot, recipient)
            {
                close_slot(slot, CloseReason::Slow);
            }
        }
    }
    fn authority_failed(&self) {
        self.fail();
    }
    fn feeds(&self) -> bool {
        true
    }
    fn feed(&self) -> Option<Arc<Feed>> {
        Some(OutboundHub::feed(self))
    }
    fn prepare_feed_event(&self, event: &crate::chat::ChatEvent) -> Result<PreparedFeedEvent> {
        OutboundHub::prepare_feed_event(
            self,
            &SelectedEvent {
                name: "OnLSC",
                arguments: Arc::clone(&event.arguments),
            },
        )
    }
}
enum ReservationTargets {
    One(u64),
    Many(Box<[u64]>),
}
impl ReservationTargets {
    fn from_ids(mut ids: impl ExactSizeIterator<Item = u64>) -> Self {
        if ids.len() == 1 {
            Self::One(ids.next().expect("one recipient"))
        } else {
            Self::Many(ids.collect())
        }
    }
    fn ids(&self) -> &[u64] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Many(ids) => ids,
        }
    }
}
struct Reservation {
    hub: Weak<OutboundHub>,
    id: u64,
    sessions: ReservationTargets,
    done: bool,
    _sender_fence: Option<CapacityToken>,
}
/// Charged capacity and prepared frames, not yet inserted into any queue.
/// This avoids blocking unrelated messages while an authority transaction is
/// waiting. Exact leases are rechecked when the frames are appended.
struct DeferredReservation {
    hub: Weak<OutboundHub>,
    entries: Vec<QueueEntry>,
    _sender_fence: Option<CapacityToken>,
}
impl ChatPublication for DeferredReservation {
    fn commit(mut self: Box<Self>) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let mut state = hub.lock();
        for mut entry in self.entries.drain(..) {
            let Some(slot) = state.slots.get_mut(&entry.recipient.session_id) else {
                continue;
            };
            if !recipient_live(slot, &entry.recipient) {
                continue;
            }
            let current = slot.binding.as_ref().expect("live recipient").context_revision;
            if let Some(seal) = entry.admitted_seal.take() {
                // A peer's Local join/leave can commit while this pilot is
                // docking or switching ships. As with ordinary held chat,
                // publish only after that pilot's own session change.
                if slot.transition == Some((seal.get(), true)) && current == entry.context_revision {
                    slot.held_chat.push_back(entry);
                    continue;
                }
                // If that barrier finished first, its commit advanced the
                // same live lease by one. Rollback leaves the revision alone.
                if entry.context_revision.checked_add(1) == Some(current) {
                    entry.context_revision = current;
                }
            }
            if current != entry.context_revision || slot.transition.is_some_and(|(_, sealed)| sealed) {
                // Exact station and gameplay frames cannot cross generations.
                close_slot(slot, CloseReason::AuthorityFailed);
                continue;
            }
            place(slot, entry, &hub);
            slot.status.notify.notify_one();
        }
    }
}
/// A no-frame selected lease fence still occupies one bounded mailbox slot,
/// so a concurrently starting transition cannot seal before its transaction.
struct SelectionFence {
    _capacity: CapacityToken,
}
impl ChatPublication for SelectionFence {
    fn commit(self: Box<Self>) {}
}
impl ChatPublication for Reservation {
    fn commit(mut self: Box<Self>) {
        if let Some(hub) = self.hub.upgrade() {
            hub.finish(self.id, &self.sessions, true);
        }
        self.done = true;
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.done
            && let Some(hub) = self.hub.upgrade()
        {
            hub.finish(self.id, &self.sessions, false);
        }
    }
}

/// Non-clone authenticated ownership. The receiver has only a weak auth marker.
pub struct OutboundSession {
    hub: Weak<OutboundHub>,
    identity: OutboundIdentity,
    auth: Arc<AuthenticationMarker>,
    status: Arc<SlotStatus>,
}
impl OutboundSession {
    pub fn identity(&self) -> OutboundIdentity {
        self.identity
    }
    pub fn take_receiver(&self) -> Result<OutboundReceiver> {
        // Closed before its session loop started (a displacement included).
        if !self.status.live.load(Ordering::Acquire) {
            return Err(self.status.closed(&self.hub, self.identity).into());
        }
        ensure!(
            self.status
                .receiver_taken
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "outbound receiver already taken"
        );
        Ok(OutboundReceiver {
            hub: self.hub.clone(),
            identity: self.identity,
            auth: Arc::downgrade(&self.auth),
            status: Arc::clone(&self.status),
            runs: Mutex::new(Vec::new()),
            head_hint: AtomicU64::new(0),
        })
    }
    pub fn bind_chat(
        &self,
        character_id: u64,
        context_revision: u64,
        lease: Weak<ChatSelectionMarker>,
    ) -> Result<()> {
        positive(context_revision)?;
        positive(character_id)?;
        ensure!(selection_live(&lease), "chat selection is not live");
        let hub = self
            .hub
            .upgrade()
            .ok_or_else(|| anyhow!("outbound hub closed"))?;
        let mut state = hub.lock();
        ensure!(hub.is_healthy(), "outbound authority unavailable");
        let slot = state
            .slots
            .get_mut(&self.identity.session_id)
            .ok_or_else(|| anyhow!("outbound session closed"))?;
        ensure!(
            slot.identity == self.identity
                && slot.auth.ptr_eq(&Arc::downgrade(&self.auth))
                && slot_live(slot),
            "outbound session changed"
        );
        if slot.binding.as_ref().is_some_and(|binding| {
            binding.character_id == character_id
                && binding.context_revision == context_revision
                && binding.lease.ptr_eq(&lease)
        }) {
            return Ok(());
        }
        ensure!(
            slot.binding
                .as_ref()
                .is_none_or(|binding| !binding.lease.ptr_eq(&lease)),
            "new selected context requires a new lease"
        );
        slot.queue.clear();
        slot.calls.clear();
        let previous = slot
            .binding
            .replace(Binding {
                character_id,
                context_revision,
                lease,
            })
            .map(|binding| binding.character_id);
        slot.status.notify.notify_one();
        let session = self.identity.session_id;
        if let Some(previous) = previous.filter(|p| *p != character_id) {
            state.unindex_binding(previous, session);
        }
        state.index_binding(character_id, session);
        Ok(())
    }
    pub fn close_reason(&self) -> Option<&'static str> {
        self.status.close_reason()
    }
}
impl Drop for OutboundSession {
    fn drop(&mut self) {
        self.auth.live.store(false, Ordering::Release);
        self.status.close(CloseReason::AuthenticationEnded);
        if let Some(hub) = self.hub.upgrade() {
            hub.close_exact(
                self.identity,
                &Arc::downgrade(&self.auth),
                CloseReason::AuthenticationEnded,
                true,
            );
        }
    }
}
pub struct OutboundReceiver {
    hub: Weak<OutboundHub>,
    identity: OutboundIdentity,
    auth: Weak<AuthenticationMarker>,
    status: Arc<SlotStatus>,
    /// Feed events taken but not yet handed to the writer, one run per feed. Only
    /// this session's writer touches them; each already counts as in flight.
    runs: Mutex<Vec<FeedRun>>,
    /// The order of the queue's head when last seen. Entries are only added at the
    /// back with later orders, and removals only make the head later, so a feed
    /// event ordered before this goes first without taking the hub's lock.
    head_hint: AtomicU64,
}
/// Events taken from one feed, waiting for their turn.
struct FeedRun {
    feed: Arc<feeds::Feed>,
    events: VecDeque<(u64, feeds::Taken, feeds::FedCharge)>,
    /// The session is no longer a member; what is left here still goes out.
    gone: bool,
    /// The feed's end when it last had nothing for this session (u64::MAX: not
    /// idle). Until the end moves there is nothing new, so its lock is not taken.
    idle_at: u64,
}
enum Receive {
    Message(OutboundMessage),
    Wait,
    Closed,
}
/// One session's view of attribute changes made by another session.
#[derive(Clone)]
pub(crate) struct ContextChanges(Arc<SlotStatus>);
impl ContextChanges {
    /// Resolves once changes are waiting. A wake that arrives while the session is
    /// busy with a call stays pending, so they apply at its next idle moment.
    pub(crate) async fn ready(&self) {
        self.0.context_wake.notified().await;
    }
    /// The waiting changes, with several to one attribute merged into one.
    pub(crate) fn take(&self) -> Vec<crate::character_session_notification::AttributeChange> {
        let waiting = match self.0.context_changes.lock() {
            Ok(mut waiting) => std::mem::take(&mut *waiting),
            Err(_) => return Vec::new(),
        };
        let mut merged: Vec<crate::character_session_notification::AttributeChange> = Vec::new();
        for (name, old, new) in waiting {
            match merged.iter_mut().find(|change| change.0 == name) {
                Some(change) => change.2 = new,
                None => merged.push((name, old, new)),
            }
        }
        merged
    }
    /// Put taken changes back ahead of any newer ones and wake the session again.
    pub(crate) fn restore(
        &self,
        mut changes: Vec<crate::character_session_notification::AttributeChange>,
    ) {
        if let Ok(mut waiting) = self.0.context_changes.lock() {
            changes.append(&mut waiting);
            *waiting = changes;
        }
        self.0.context_wake.notify_one();
    }
}

pub(crate) struct CombatLosses(Arc<SlotStatus>);
impl CombatLosses {
    pub(crate) async fn ready(&self) {
        self.0.combat_wake.notified().await;
    }

    pub(crate) fn take(&self) -> Option<crate::space::loss::LossNotice> {
        self.0.combat_loss.lock().ok()?.take()
    }
}
impl OutboundReceiver {
    pub(crate) fn combat_losses(&self) -> CombatLosses {
        CombatLosses(Arc::clone(&self.status))
    }
    pub(crate) fn context_changes(&self) -> ContextChanges {
        ContextChanges(Arc::clone(&self.status))
    }
    pub(crate) fn response_owner(&self) -> Option<(Arc<OutboundHub>, OutboundIdentity)> {
        self.hub.upgrade().map(|hub| (hub, self.identity))
    }
    pub(crate) fn has_pending_invite(&self) -> bool {
        let Some(hub) = self.hub.upgrade() else {
            return false;
        };
        let state = hub.lock();
        let Some(slot) = state.slots.get(&self.identity.session_id).filter(|slot| {
            slot.identity == self.identity && slot.auth.ptr_eq(&self.auth) && slot_live(slot)
        }) else {
            return false;
        };
        slot.calls.values().any(|call| {
            call.identity.method == client_calls::ClientMethod::ChatInvite
                && call.reentrant_channel.is_some()
                && call.queued
                && call.written.load(Ordering::Acquire)
                && selection_live(&call.lease)
                && slot.binding.as_ref().is_some_and(|b| {
                    b.lease.ptr_eq(&call.lease)
                        && b.character_id == call.selected.character_id
                        && b.context_revision == call.selected.context_revision
                })
        })
    }
    pub async fn recv(&mut self) -> Result<Option<OutboundMessage>> {
        loop {
            let notified = self.status.notify.notified();
            tokio::pin!(notified);
            // Register before inspecting the queue so commit/abort/close cannot
            // race the empty check and lose the writer's only wakeup.
            notified.as_mut().enable();
            match self.try_recv() {
                Receive::Message(message) => return Ok(Some(message)),
                Receive::Closed => return Ok(None),
                Receive::Wait => {}
            }
            notified.await;
        }
    }
    fn try_recv(&self) -> Receive {
        if !self.status.live.load(Ordering::Acquire) || !authentication_live(&self.auth) {
            return Receive::Closed;
        }
        let Some(hub) = self.hub.upgrade() else {
            return Receive::Closed;
        };
        let session = self.identity.session_id;
        let mut runs = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Feeds first, then the queue: a queued message placed after these looks
        // is ordered after every feed event they saw.
        let recheck = self.status.recheck_feeds.swap(false, Ordering::AcqRel);
        {
            let feeds = match self.status.feeds.lock() {
                Ok(feeds) => feeds,
                Err(_) => return Receive::Closed,
            };
            for feed in feeds.iter() {
                if !runs.iter().any(|run| Arc::ptr_eq(&run.feed, feed)) {
                    runs.push(FeedRun {
                        feed: Arc::clone(feed),
                        events: VecDeque::new(),
                        gone: false,
                        idle_at: u64::MAX,
                    });
                }
            }
        }
        let mut gone = Vec::new();
        for run in runs.iter_mut() {
            if run.gone || !run.events.is_empty() || (!recheck && run.idle_at == run.feed.end()) {
                continue;
            }
            run.idle_at = u64::MAX;
            match run.feed.take_run(session, &self.status, &hub) {
                feeds::Run::Empty(end) => run.idle_at = end,
                feeds::Run::Taken(taken) => run.events.extend(taken),
                feeds::Run::Gone => {
                    run.gone = true;
                    gone.push(Arc::clone(&run.feed));
                }
                feeds::Run::Held => {}
            }
        }
        runs.retain(|run| !(run.gone && run.events.is_empty()));
        if !gone.is_empty()
            && let Ok(mut list) = self.status.feeds.lock()
        {
            // A concurrent rejoin may already have installed a membership.
            list.retain(|feed| !gone.iter().any(|g| Arc::ptr_eq(g, feed))
                || feed.contains(session, &self.status));
        }
        let best = runs
            .iter()
            .enumerate()
            .filter_map(|(index, run)| run.events.front().map(|(order, ..)| (*order, index)))
            .min();
        let queue_first = self.status.queued.load(Ordering::Acquire)
            && best.is_none_or(|(order, _)| order >= self.head_hint.load(Ordering::Acquire));
        if queue_first {
            let mut state = hub.lock();
            let Some(slot) = state.slots.get_mut(&session) else {
                return Receive::Closed;
            };
            if slot.identity != self.identity || !slot.auth.ptr_eq(&self.auth) || !slot_live(slot) {
                return Receive::Closed;
            }
            let head = loop {
                let Some(front) = slot.queue.front() else {
                    break None;
                };
                if !matches_recipient(slot, &front.recipient)
                    || !selection_live(&front.recipient.lease)
                {
                    slot.queue.pop_front();
                    continue;
                }
                break Some((front.order, front.ready));
            };
            self.head_hint.store(head.map_or(0, |(order, _)| order), Ordering::Release);
            match head {
                None => slot.status.queued.store(false, Ordering::Release),
                Some((order, ready)) if best.is_none_or(|(feed, _)| order < feed) => {
                    if !ready {
                        return Receive::Wait;
                    }
                    let entry = slot.queue.pop_front().expect("checked queue head");
                    self.head_hint.store(0, Ordering::Release);
                    return Receive::Message(OutboundMessage {
                        capacity: Some(entry.capacity),
                        _fed_charge: None,
                        identity: slot.identity,
                        prepared: entry.prepared,
                        recipient: entry.recipient,
                        context_revision: entry.context_revision,
                        hub: self.hub.clone(),
                        auth: self.auth.clone(),
                        wire_limits: hub.wire_limits,
                        status: Arc::clone(&slot.status),
                        receipt: entry.receipt,
                        fed: false,
                    });
                }
                Some(_) => {}
            }
        }
        let Some((_, index)) = best else {
            return Receive::Wait;
        };
        let (_, taken, fed) = runs[index].events.pop_front().expect("checked run head");
        Receive::Message(OutboundMessage {
            capacity: None,
            _fed_charge: Some(fed),
            identity: self.identity,
            prepared: PreparedDelivery::Broadcast(taken.value),
            recipient: taken.recipient,
            context_revision: 0,
            hub: self.hub.clone(),
            auth: self.auth.clone(),
            wire_limits: hub.wire_limits,
            status: Arc::clone(&self.status),
            receipt: None,
            fed: true,
        })
    }
    /// The next message if one is ready now (never waits).
    pub fn try_take(&self) -> Option<OutboundMessage> {
        match self.try_recv() {
            Receive::Message(message) => Some(message),
            Receive::Wait | Receive::Closed => None,
        }
    }
    pub fn close_reason(&self) -> Option<&'static str> {
        self.status.close_reason()
    }
    /// Why this queue closed, which ends its session.
    pub fn closed(&self) -> OutboundClosed {
        self.status.closed(&self.hub, self.identity)
    }
}
/// Why the server ended a session through its queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCause {
    /// The account logged in again from another client.
    Displaced,
    Banned,
    Deactivated,
    SubscriptionChanged,
    /// Anything else: the server could not continue the session.
    Failed,
}
/// A session's outbound queue closed, ending the session.
#[derive(Debug)]
pub struct OutboundClosed {
    pub reason: &'static str,
    failure_site: Option<&'static std::panic::Location<'static>>,
    pub cause: CloseCause,
    /// Live sessions when it closed (the client's `loggedOnUserCount`).
    pub logged_on_users: usize,
    /// For a ban or deactivation: the notice the client is shown first (plain).
    pub notice: Option<Vec<u8>>,
}
impl std::fmt::Display for OutboundClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)?;
        if let Some(site) = self.failure_site {
            let module = site.file().rsplit(['/', '\\']).next().unwrap_or("delivery");
            write!(f, " at {module}:{}", site.line())?;
        }
        Ok(())
    }
}
impl std::error::Error for OutboundClosed {}
impl Drop for OutboundReceiver {
    fn drop(&mut self) {
        self.status.close(CloseReason::ReceiverClosed);
        if let Some(hub) = self.hub.upgrade() {
            hub.close_exact(
                self.identity,
                &self.auth,
                CloseReason::ReceiverClosed,
                false,
            );
        }
    }
}
/// Retain this object throughout blocking encoding/encryption and final socket
/// write. Queue pop never releases its capacity token. Recheck is_live immediately
/// before writing; revocation during preparation must discard the old event.
pub struct OutboundMessage {
    prepared: PreparedDelivery,
    identity: OutboundIdentity,
    recipient: ChatRecipient,
    context_revision: u64,
    hub: Weak<OutboundHub>,
    auth: Weak<AuthenticationMarker>,
    wire_limits: Limits,
    // Release retained data before accounting, and accounting before releasing
    // the final slot permit that could admit a replacement authentication.
    capacity: Option<CapacityToken>,
    /// A feed event's charge: on this session only.
    _fed_charge: Option<feeds::FedCharge>,
    status: Arc<SlotStatus>,
    receipt: Option<WriteReceipt>,
    /// Taken from a station or channel feed: live while the session and its
    /// selected lease are (the feed membership itself is checked when taken).
    fed: bool,
}
impl OutboundMessage {
    /// Roughly what encoding this will produce, to choose where it runs.
    pub(crate) fn size_estimate(&self) -> usize {
        match &self.prepared {
            PreparedDelivery::Broadcast(value) => value.retained_heap_bytes(),
            _ => usize::MAX,
        }
    }
    pub(crate) fn written(mut self) {
        if let Some(receipt) = self.receipt.take() {
            receipt.complete();
        }
    }
    pub fn identity(&self) -> OutboundIdentity {
        self.identity
    }
    pub fn is_live(&self) -> bool {
        if !self.status.live.load(Ordering::Acquire)
            || !authentication_live(&self.auth)
            || !selection_live(&self.recipient.lease)
        {
            return false;
        }
        if self.fed {
            return true;
        }
        let Some(hub) = self.hub.upgrade() else {
            return false;
        };
        let state = hub.lock();
        hub.is_healthy()
            && state
                .slots
                .get(&self.identity.session_id)
                .is_some_and(|slot| {
                    slot.identity == self.identity
                        && slot.auth.ptr_eq(&self.auth)
                        && slot.binding.as_ref().is_some_and(|binding| {
                            binding.context_revision == self.context_revision
                        })
                        && recipient_live(slot, &self.recipient)
                        && match &self.prepared {
                            PreparedDelivery::ClientCall { call_id, .. } => slot
                                .calls
                                .get(call_id)
                                .is_some_and(|call| call.queued && selection_live(&call.lease)),
                            PreparedDelivery::Broadcast(_) => true,
                        }
                })
    }
    pub fn encode(&self, limits: Limits) -> Result<Vec<u8>> {
        ensure!(self.is_live(), "outbound message selection revoked");
        let limits = Limits {
            bytes: limits.bytes.min(self.wire_limits.bytes),
            nodes: limits.nodes.min(self.wire_limits.nodes),
            depth: limits.depth.min(self.wire_limits.depth),
            container_items: limits.container_items.min(self.wire_limits.container_items),
            shared: limits.shared.min(self.wire_limits.shared),
        };
        let bytes = match &self.prepared {
            PreparedDelivery::Broadcast(value) => {
                value.encode(self.identity.client_id, self.identity.account_id, limits)?
            }
            PreparedDelivery::ClientCall { bytes, .. } => {
                ensure!(bytes.len() <= limits.bytes, "client-call frame limit");
                bytes.to_vec()
            }
        };
        ensure!(self.is_live(), "outbound message selection revoked");
        Ok(bytes)
    }
    pub fn reserved_bytes(&self) -> usize {
        self.capacity.as_ref().map_or(0, |capacity| capacity.bytes)
    }
}
fn positive(value: u64) -> Result<()> {
    ensure!(
        value > 0 && value <= i64::MAX as u64,
        "invalid outbound identity"
    );
    Ok(())
}
fn authentication_live(marker: &Weak<AuthenticationMarker>) -> bool {
    marker
        .upgrade()
        .is_some_and(|marker| marker.live.load(Ordering::Acquire))
}
fn selection_live(marker: &Weak<ChatSelectionMarker>) -> bool {
    marker.upgrade().is_some_and(|marker| marker.is_live())
}
fn slot_live(slot: &Slot) -> bool {
    slot.status.live.load(Ordering::Acquire) && authentication_live(&slot.auth)
}
fn matches_recipient(slot: &Slot, recipient: &ChatRecipient) -> bool {
    slot.identity.session_id == recipient.session_id
        && slot.identity.client_id == recipient.client_id
        && slot.binding.as_ref().is_some_and(|binding| {
            binding.character_id == recipient.character_id && binding.lease.ptr_eq(&recipient.lease)
        })
}
fn recipient_live(slot: &Slot, recipient: &ChatRecipient) -> bool {
    slot_live(slot) && matches_recipient(slot, recipient) && selection_live(&recipient.lease)
}
#[track_caller]
fn close_slot(slot: &mut Slot, reason: CloseReason) {
    slot.status.close(reason);
    slot.queue.clear();
    slot.held_chat.clear();
    slot.calls.clear();
    if let Ok(mut feeds) = slot.status.feeds.lock() {
        for feed in feeds.drain(..) {
            feed.remove(slot.identity.session_id);
        }
    }
}
/// Place an entry at the end of a session's queue, at the next order.
fn place(slot: &mut Slot, mut entry: QueueEntry, hub: &OutboundHub) {
    entry.order = hub.next_order();
    slot.queue.push_back(entry);
    slot.status.queued.store(true, Ordering::Release);
}
/// Release chat held behind a transition into the queue, in its order.
fn place_held(slot: &mut Slot, hub: &OutboundHub) {
    while let Some(entry) = slot.held_chat.pop_front() {
        place(slot, entry, hub);
    }
}
fn add_slow(slow: &mut Vec<ChatRecipient>, recipient: &ChatRecipient) {
    if !slow.iter().any(|item| {
        item.session_id == recipient.session_id
            && item.client_id == recipient.client_id
            && item.character_id == recipient.character_id
            && item.lease.ptr_eq(&recipient.lease)
    }) {
        slow.push(recipient.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChannelId, ChatEvent};
    use crucysian_protocol::{
        Graph, Value, decode,
        macho::{Body, Packet},
    };
    use std::{
        future::Future,
        pin::Pin,
        task::{Context, Poll, Wake, Waker},
    };

    fn hub(capacity: usize) -> Arc<OutboundHub> {
        OutboundHub::new(42, capacity, Arc::from([]), Limits::default()).unwrap()
    }
    fn selected(
        hub: &OutboundHub,
        id: u64,
    ) -> (
        OutboundSession,
        OutboundReceiver,
        Arc<ChatSelectionMarker>,
        ChatRecipient,
    ) {
        let identity = OutboundIdentity {
            session_id: id,
            client_id: id * CLIENT_STRIDE + 42,
            account_id: id,
        };
        let session = hub.register(identity).unwrap();
        let receiver = session.take_receiver().unwrap();
        let marker = ChatSelectionMarker::test_new();
        let recipient = ChatRecipient {
            session_id: id,
            client_id: identity.client_id,
            character_id: 90_000_000 + id,
            lease: Arc::downgrade(&marker),
        };
        session
            .bind_chat(recipient.character_id, 1, recipient.lease.clone())
            .unwrap();
        (session, receiver, marker, recipient)
    }
    fn event(sequence: u64) -> Arc<ChatEvent> {
        Arc::new(ChatEvent {
            channel: ChannelId::Numeric(1),
            sequence,
            arguments: Arc::new(Graph {
                root: 1,
                nodes: vec![Value::Int(sequence as i64), Value::Tuple(vec![0])],
            }),
        })
    }
    fn batch(recipient: &ChatRecipient, sequence: u64) -> Vec<ChatDeliveryItem> {
        vec![ChatDeliveryItem {
            recipient: recipient.clone(),
            event: event(sequence),
        }]
    }

    #[tokio::test]
    async fn selected_transition_drains_old_frames_holds_only_chat_and_releases_fifo() -> Result<()>
    {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let identity = session.identity();
        let old = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let new = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 2,
        };
        ChatDelivery::reserve(&*hub, &batch(&recipient, 1))
            .map_err(|_| anyhow!("old chat admission failed"))?
            .commit();
        let barrier = hub.begin_selected_transition(identity, old)?;
        assert!(!barrier.try_seal()?);
        receiver.recv().await?.unwrap().written();
        assert!(barrier.try_seal()?);
        ChatDelivery::reserve(&*hub, &batch(&recipient, 2))
            .map_err(|_| anyhow!("held chat admission failed"))?
            .commit();
        let event = Arc::new(SelectedEvent {
            name: "OnItemChange",
            arguments: Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Tuple(vec![])],
            }),
        });
        assert!(matches!(
            hub.try_reserve_selected_at(identity, old, &[event]),
            Err(SelectedReserveError::Transition)
        ));
        assert!(matches!(receiver.try_recv(), Receive::Wait));
        barrier.commit(new)?;
        assert_eq!(hub.live_selected(identity), Some(new));
        let held = receiver.recv().await?.unwrap();
        assert!(held.is_live());
        held.written();
        let aborted = hub.begin_selected_transition(identity, new)?;
        assert!(aborted.try_seal()?);
        ChatDelivery::reserve(&*hub, &batch(&recipient, 3))
            .map_err(|_| anyhow!("aborted chat admission failed"))?
            .commit();
        drop(aborted);
        assert_eq!(hub.live_selected(identity), Some(new));
        receiver.recv().await?.unwrap().written();
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[tokio::test]
    async fn relocation_blocks_only_old_scope_and_cleanup_can_abort_before_commit() -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let old = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let local = ChannelId::Scoped(ChannelScope::Local, 7);
        let corp = ChannelId::Scoped(ChannelScope::Corporation, 5);
        let make = |channel: ChannelId, seq| {
            vec![ChatDeliveryItem {
                recipient: recipient.clone(),
                event: Arc::new(ChatEvent {
                    channel,
                    sequence: seq,
                    arguments: Arc::clone(&event(seq).arguments),
                }),
            }]
        };
        let barrier = hub.begin_selected_relocation(
            session.identity(),
            old,
            BTreeSet::from([local.clone()]),
        )?;
        let denied = match hub.reserve(&make(local.clone(), 1)) {
            Err(error) => error,
            Ok(_) => anyhow::bail!("old Local was admitted"),
        };
        assert!(denied.slow.is_empty());
        assert_eq!(denied.transitioning.len(), 1);
        assert!(barrier.try_seal()?);
        let held = reserve(&hub, &make(corp, 2));
        held.commit();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
        assert!(hub.cancel_precommit_relocations(&denied.transitioning));
        assert!(barrier.try_seal().is_err());
        assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 2);
        reserve(&hub, &make(local.clone(), 3)).commit();
        assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 3);
        let committed = hub.begin_selected_relocation(
            session.identity(),
            old,
            BTreeSet::from([local.clone()]),
        )?;
        assert!(committed.try_seal()?);
        committed.mark_relocation_committed()?;
        let denied = match hub.reserve(&make(local, 4)) {
            Err(error) => error,
            Ok(_) => anyhow::bail!("committed old Local admitted"),
        };
        assert!(!hub.cancel_precommit_relocations(&denied.transitioning));
        committed.commit(SelectedIdentity {
            context_revision: 2,
            ..old
        })?;
        Ok(())
    }
    #[tokio::test]
    async fn receipt_fails_under_backpressure_then_recovers_when_capacity_returns() -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let identity = session.identity();
        let selected = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let event = Arc::new(SelectedEvent {
            name: "OnAdminSkillChange",
            arguments: Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Tuple(vec![])],
            }),
        });
        let events = [event];
        let mut admitted = 0;
        loop {
            match hub.try_reserve_selected_at(identity, selected, &events) {
                Ok(reservation) => {
                    reservation.commit();
                    admitted += 1;
                }
                Err(SelectedReserveError::Full) => break,
                Err(error) => return Err(error.into()),
            }
        }
        assert!(admitted > 0);
        let (send, receive) = tokio::sync::oneshot::channel();
        assert!(matches!(
            hub.try_reserve_selected_with_receipt(
                identity,
                selected,
                &events,
                WriteReceipt::new(move |ok| {
                    let _ = send.send(ok);
                })
            ),
            Err(SelectedReserveError::Full)
        ));
        assert!(!receive.await?);
        drop(receiver.recv().await?.unwrap());
        let (send, receive) = tokio::sync::oneshot::channel();
        let reservation = hub.try_reserve_selected_with_receipt(
            identity,
            selected,
            &events,
            WriteReceipt::new(move |ok| {
                let _ = send.send(ok);
            }),
        )?;
        drop(reservation);
        assert!(!receive.await?);
        Ok(())
    }
    fn reserve(hub: &OutboundHub, batch: &[ChatDeliveryItem]) -> Box<dyn ChatPublication> {
        hub.reserve(batch).unwrap_or_else(|error| {
            panic!(
                "unexpected backpressure for {} recipients",
                error.slow.len()
            )
        })
    }
    fn sequence(message: &OutboundMessage) -> Result<i64> {
        let bytes = message.encode(Limits::default())?;
        let outer = decode(&bytes, Limits::default())?;
        let packet = Packet::view(&outer, outer.root, &[])?;
        let Body::Notification {
            payload: Some(payload),
        } = packet.body
        else {
            panic!("notification")
        };
        let Value::Tuple(envelope) = &outer.nodes[payload] else {
            panic!("envelope")
        };
        let Value::Stream(bytes) = &outer.nodes[envelope[1]] else {
            panic!("stream")
        };
        let inner = decode(bytes, Limits::default())?;
        let Value::Tuple(service) = &inner.nodes[inner.root] else {
            panic!("service")
        };
        let Value::Tuple(broadcast) = &inner.nodes[service[1]] else {
            panic!("broadcast")
        };
        let Value::Tuple(args) = &inner.nodes[broadcast[1]] else {
            panic!("args")
        };
        let Value::Int(sequence) = inner.nodes[args[0]] else {
            panic!("sequence")
        };
        Ok(sequence)
    }
    #[derive(Default)]
    struct WakeCounter(AtomicUsize);
    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }
    fn poll_once<F: Future>(future: Pin<&mut F>, counter: &Arc<WakeCounter>) -> Poll<F::Output> {
        let waker = Waker::from(Arc::clone(counter));
        future.poll(&mut Context::from_waker(&waker))
    }

    #[tokio::test]
    async fn transition_wakes_only_when_its_own_delivery_can_clear() -> Result<()> {
        let hub = hub(2);
        let (a, mut rx, _a_marker, pilot) = selected(&hub, 1);
        let (_b, mut other, _b_marker, peer) = selected(&hub, 2);
        ChatDelivery::reserve(&*hub, &batch(&pilot, 1)).map_err(|_| anyhow!("old frame"))?.commit();
        let id = a.identity();
        let movement = hub.begin_selected_transition(id, hub.live_selected(id).unwrap())?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let counter = Arc::new(WakeCounter::default());
        let mut waiting = Box::pin(movement.seal_by(deadline));
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        for seq in 1..=64 {
            ChatDelivery::reserve(&*hub, &batch(&peer, seq)).map_err(|_| anyhow!("peer frame"))?.commit();
            other.recv().await?.unwrap().written();
        }
        assert_eq!(counter.0.load(Ordering::Acquire), 0);
        let old = rx.recv().await?.unwrap();
        assert_eq!(counter.0.load(Ordering::Acquire), 0);
        old.written();
        assert_eq!(counter.0.load(Ordering::Acquire), 1);
        assert!(waiting.await?);
        assert!(movement.try_seal()?);
        Ok(())
    }
    #[tokio::test]
    async fn transition_reregisters_for_last_feed_write_then_skill_ack() -> Result<()> {
        let hub = hub(1);
        let (session, receiver, _marker, recipient) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let feed = hub.feed();
        feed.subscribe(&recipient)?;
        feed.append(&ChatDelivery::prepare_feed_event(&*hub, &event(1))?)?;
        let skill = hub.pin_skill_context(id, old)?;
        let movement = hub.begin_selected_transition(id, old)?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let counter = Arc::new(WakeCounter::default());
        let mut waiting = Box::pin(movement.seal_by(deadline));
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        let first = receiver.try_take().unwrap();
        assert_eq!(sequence(&first)?, 1);
        first.written();
        assert_eq!(counter.0.load(Ordering::Acquire), 1);
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        drop(skill);
        assert_eq!(counter.0.load(Ordering::Acquire), 2);
        assert!(waiting.await?);
        Ok(())
    }
    #[tokio::test]
    async fn multi_character_reservation_is_hidden_atomic_and_requires_sender() -> Result<()> {
        let hub = hub(3);
        let (sender, _sender_rx, _sender_marker, source) = selected(&hub, 1);
        let (_a, mut a_rx, _a_marker, a) = selected(&hub, 2);
        let (_b, mut b_rx, _b_marker, b) = selected(&hub, 3);
        let required = (
            sender.identity(),
            SelectedIdentity {
                character_id: source.character_id,
                context_revision: 1,
            },
        );
        let recipients = [a.character_id, b.character_id, 90_000_999];
        let build = |_: SelectedIdentity| {
            Ok(Arc::new(SelectedEvent {
                name: "OnSkillTrained",
                arguments: Arc::clone(&event(42).arguments),
            }))
        };
        let pending = hub.try_reserve_characters_selected(&recipients, required, build)?;
        assert_eq!(hub.usage().messages, 3);
        let transition = hub.begin_selected_transition(required.0, required.1)?;
        assert!(!transition.try_seal()?);
        drop(transition);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), a_rx.recv())
                .await
                .is_err()
        );
        drop(pending);
        assert_eq!(hub.usage().messages, 0);
        let stale = (
            required.0,
            SelectedIdentity {
                context_revision: 2,
                ..required.1
            },
        );
        assert!(matches!(
            hub.try_reserve_characters_selected(&recipients, stale, build),
            Err(SelectedReserveError::Stale)
        ));
        assert_eq!(hub.usage().messages, 0);
        hub.try_reserve_characters_selected(&recipients, required, build)?
            .commit();
        assert_eq!(sequence(&a_rx.recv().await?.unwrap())?, 42);
        assert_eq!(sequence(&b_rx.recv().await?.unwrap())?, 42);
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[test]
    fn skill_preparation_waits_for_publish_and_recovers_after_a_cancelled_move() -> Result<()> {
        let hub = hub(1);
        let (session, _rx, _marker, _) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let next = SelectedIdentity { context_revision: 2, ..old };
        for committed in [false, true] {
            let movement = hub.begin_selected_transition(id, old)?;
            assert!(movement.try_seal()?);
            // The socket still presents the old identity even after SQL
            // moves to the next revision. Neither may begin a new skill read.
            assert_eq!(hub.live_selected(id), Some(old));
            assert!(matches!(hub.pin_skill_context(id, old), Err(SelectedReserveError::Transition)));
            assert!(matches!(hub.pin_skill_context(id, next), Err(SelectedReserveError::Stale)));
            if committed {
                movement.commit(next)?;
                assert!(matches!(hub.pin_skill_context(id, old), Err(SelectedReserveError::Stale)));
                drop(hub.pin_skill_context(id, next)?);
            } else {
                drop(movement);
                drop(hub.pin_skill_context(id, old)?);
            }
        }
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_move_waits_for_the_skill_ack_even_after_the_last_write() -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, _) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let pin = hub.pin_skill_context(id, old)?;
        assert!(matches!(hub.pin_skill_context(id, old), Err(SelectedReserveError::Transition)));
        let movement = hub.begin_selected_transition(id, old)?;
        assert!(!movement.try_seal()?);
        let frame = Arc::new(SelectedEvent {
            name: "OnSkillTrained",
            arguments: Arc::clone(&event(1).arguments),
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        let receipt = WriteReceipt::new(move |ok| {
            if ok {
                let _ = tx.send(pin);
            }
        });
        hub.try_reserve_selected_with_receipt(id, old, &[frame], receipt)?.commit();
        assert_eq!(hub.usage().messages, 1);
        receiver.recv().await?.unwrap().written();
        let ack = rx.await?;
        assert_eq!(hub.usage().messages, 0);
        let observed = hub.capacity_revision();
        assert!(!movement.try_seal()?);
        drop(ack);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            hub.wait_capacity_change(observed),
        ).await?;
        assert!(movement.try_seal()?);
        movement.commit(SelectedIdentity { context_revision: 2, ..old })?;
        Ok(())
    }

    #[test]
    fn empty_selected_fence_blocks_transition_until_transaction_finishes() -> Result<()> {
        let hub = hub(1);
        let (session, _rx, _marker, recipient) = selected(&hub, 1);
        let selected = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let fence = hub.try_reserve_selected_at(session.identity(), selected, &[])?;
        let transition = hub.begin_selected_transition(session.identity(), selected)?;
        assert!(!transition.try_seal()?);
        assert!(matches!(
            hub.try_reserve_selected_at(session.identity(), selected, &[]),
            Err(SelectedReserveError::Transition)
        ));
        fence.commit();
        assert!(transition.try_seal()?);
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }
    #[tokio::test]
    async fn exact_group_rejects_missing_selection_and_fences_all_live_peers() -> Result<()> {
        let hub = hub(2);
        let (a, mut a_rx, _a_marker, a_recipient) = selected(&hub, 1);
        let (b, mut b_rx, _b_marker, b_recipient) = selected(&hub, 2);
        let a_selected = SelectedIdentity {
            character_id: a_recipient.character_id,
            context_revision: 1,
        };
        let b_selected = SelectedIdentity {
            character_id: b_recipient.character_id,
            context_revision: 1,
        };
        let build = |_: SelectedIdentity| {
            Ok(Arc::new(SelectedEvent {
                name: "OnSkillTrained",
                arguments: Arc::clone(&event(7).arguments),
            }))
        };
        let wrong = SelectedIdentity {
            context_revision: 2,
            ..b_selected
        };
        assert!(matches!(
            hub.try_reserve_exact_selected(
                &[(a.identity(), a_selected), (b.identity(), wrong)],
                build
            ),
            Err(SelectedReserveError::Stale)
        ));
        assert_eq!(hub.usage().messages, 0);
        assert!(matches!(
            hub.try_reserve_exact_selected(
                &[(a.identity(), a_selected), (a.identity(), a_selected)],
                build
            ),
            Err(SelectedReserveError::InvalidBatch)
        ));
        let publication = hub.try_reserve_exact_selected(
            &[(a.identity(), a_selected), (b.identity(), b_selected)],
            build,
        )?;
        let transition = hub.begin_selected_transition(b.identity(), b_selected)?;
        assert!(!transition.try_seal()?);
        publication.commit();
        assert_eq!(sequence(&a_rx.recv().await?.unwrap())?, 7);
        assert_eq!(sequence(&b_rx.recv().await?.unwrap())?, 7);
        assert!(transition.try_seal()?);
        Ok(())
    }
    #[tokio::test]
    async fn draining_a_feed_with_unaffected_chat_does_not_block_relocation() -> Result<()> {
        use anyhow::Context as _;
        let hub = hub(1);
        let (session, receiver, _marker, recipient) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let feed = hub.feed();
        feed.subscribe(&recipient)?;
        feed.append(&ChatDelivery::prepare_feed_event(&*hub, &event(1))?)?;
        let barrier = hub.begin_selected_relocation(id, old, BTreeSet::new())?;
        assert!(!barrier.try_seal()?);
        hub.reserve_deferred(&batch(&recipient, 2))
            .map_err(|_| anyhow!("unaffected channel"))?.commit();
        let first = receiver.try_take().context("missing old feed")?;
        assert_eq!(sequence(&first)?, 1);
        assert!(!barrier.try_seal()?);
        first.written();
        // Whether held or already queued, this peer must arrive exactly once.
        let before = receiver.try_take();
        let wrote_before = before.is_some();
        if let Some(message) = before {
            assert_eq!(sequence(&message)?, 2);
            message.written();
        }
        assert!(barrier.try_seal()?, "post-seal chat counted as an old frame");
        barrier.mark_relocation_committed()?;
        barrier.commit(SelectedIdentity { context_revision: 2, ..old })?;
        if !wrote_before {
            let message = receiver.try_take().context("missing held peer")?;
            assert_eq!(sequence(&message)?, 2);
            message.written();
        }
        assert!(receiver.try_take().is_none());
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }
    #[test]
    fn personal_update_follows_the_same_lease_only() -> Result<()> {
        let hub = hub(1);
        let (session, receiver, _marker, recipient) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let update = crate::wallet_transfer_service::balance_event(
            old.character_id, 12_345, Limits::default())?;
        let prepared = hub.prepare_event(&update)?;
        let barrier = hub.begin_selected_transition(id, old)?;
        assert!(barrier.try_seal()?);
        let next = SelectedIdentity { context_revision: 2, ..old };
        barrier.commit(next)?;
        assert!(hub.deliver_personal(recipient.clone(), &update, &prepared));
        let frame = receiver.try_take().expect("same character after transfer");
        assert!(frame.is_live());
        frame.written();
        let replacement = ChatSelectionMarker::test_new();
        session.bind_chat(next.character_id, next.context_revision, Arc::downgrade(&replacement))?;
        assert!(!hub.deliver_personal(recipient, &update, &prepared));
        assert_eq!(hub.live_selected(id), Some(next));
        assert!(matches!(receiver.try_recv(), Receive::Wait));
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }
    #[test]
    fn interleaved_publications_touch_only_their_original_sessions() -> Result<()> {
        let hub = hub(3);
        let (_a, left, _ma, one) = selected(&hub, 1);
        let (_b, middle, _mb, two) = selected(&hub, 2);
        let (_c, right, _mc, three) = selected(&hub, 3);
        let first = reserve(&hub, &batch(&one, 1));
        let cancelled = reserve(&hub, &batch(&two, 2));
        let mut both = batch(&one, 3);
        both.extend(batch(&three, 3));
        reserve(&hub, &both).commit();
        assert!(left.try_take().is_none());
        assert_eq!(sequence(&right.try_take().unwrap())?, 3);
        drop(cancelled);
        assert!(middle.try_take().is_none());
        first.commit();
        for n in [1, 3] {
            let frame = left.try_take().expect("ordered left recipient");
            assert_eq!(sequence(&frame)?, n);
            frame.written();
        }
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }
    #[test]
    fn personal_wallet_and_order_updates_survive_move_and_rollback_once() -> Result<()> {
        for commit in [true, false] {
            let hub = hub(1);
            let (session, receiver, _marker, recipient) = selected(&hub, 1);
            let id = session.identity();
            let old = hub.live_selected(id).unwrap();
            let barrier = hub.begin_selected_transition(id, old)?;
            assert!(barrier.try_seal()?);
            let wallet = crate::wallet_transfer_service::balance_event(
                old.character_id, 12_345, Limits::default())?;
            let order = Arc::new(SelectedEvent {
                name: "OnOwnOrderChanged",
                arguments: Arc::new(Graph {
                    root: 3, nodes: vec![Value::None, Value::Bytes(b"Expiry".to_vec()),
                        Value::Bool(false), Value::Tuple(vec![0, 1, 2])],
                }),
            });
            let mut admitted = Vec::new();
            for event in [&wallet, &order] {
                hub.notify_online_tracked(&[recipient.character_id], event, &mut |c| admitted.push(c));
            }
            assert!(receiver.try_take().is_none());
            assert_eq!(admitted, [old.character_id, old.character_id]);
            // Location-bound frames and someone else's account cannot follow.
            let other = crate::wallet_transfer_service::balance_event(
                old.character_id + 1, 10_000, Limits::default())?;
            hub.notify_online(&[recipient.character_id], &other);
            hub.notify_online(&[recipient.character_id], &Arc::new(SelectedEvent {
                name: "OnItemChange", arguments: event(3).arguments.clone(),
            }));
            if commit {
                barrier.commit(SelectedIdentity { context_revision: 2, ..old })?;
            } else {
                drop(barrier);
            }
            for expected in ["OnAccountChange", "OnOwnOrderChanged"] {
                let message = receiver.try_take().expect("missing personal update");
                assert!(message.is_live());
                let bytes = message.encode(Limits::default())?;
                assert!(bytes.windows(expected.len()).any(|v| v == expected.as_bytes()));
                message.written();
            }
            assert!(receiver.try_take().is_none());
            assert_eq!(hub.usage().messages, 0);
        }
        Ok(())
    }
    #[test]
    fn feed_cursor_and_receipt_are_taken_together_across_a_move() -> Result<()> {
        let hub = hub(1);
        let (session, receiver, _marker, recipient) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let feed = hub.feed();
        feed.subscribe(&recipient)?;
        feed.append(&ChatDelivery::prepare_feed_event(&*hub, &event(1))?)?;
        let barrier = hub.begin_selected_transition(id, old)?;
        feed.append(&ChatDelivery::prepare_feed_event(&*hub, &event(2))?)?;
        let feeds::Run::Taken(in_flight) = feed.take_run(id.session_id, &receiver.status, &hub) else {
            panic!("missing old feed run")
        };
        assert_eq!(in_flight.len(), 1);
        assert!(!barrier.try_seal()?);
        drop(in_flight);
        assert!(barrier.try_seal()?);
        assert!(matches!(receiver.try_recv(), Receive::Wait));
        barrier.commit(SelectedIdentity { context_revision: 2, ..old })?;
        let after = receiver.try_take().expect("post-move frame");
        assert_eq!(sequence(&after)?, 2);
        after.written();
        assert!(matches!(receiver.try_recv(), Receive::Wait));
        Ok(())
    }
    #[test]
    fn leaving_an_idle_feed_releases_it_without_another_append() -> Result<()> {
        let hub = hub(1);
        let (_session, receiver, _marker, recipient) = selected(&hub, 1);
        for _ in 0..16 {
            let feed = hub.feed();
            feed.subscribe(&recipient)?;
            assert!(matches!(receiver.try_recv(), Receive::Wait));
            feed.unsubscribe(recipient.session_id);
            assert!(matches!(receiver.try_recv(), Receive::Wait));
            assert_eq!(feed.members(), 0);
            assert!(receiver.status.feeds.lock().unwrap().is_empty());
            assert!(receiver.runs.lock().unwrap().is_empty());
        }
        Ok(())
    }
    #[tokio::test]
    async fn deferred_chat_committed_during_a_sealed_move_waits_for_the_new_context() -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let id = session.identity();
        let old = hub.live_selected(id).unwrap();
        let next = SelectedIdentity { context_revision: 2, ..old };
        let barrier = hub.begin_selected_relocation(id, old, BTreeSet::new())?;
        assert!(barrier.try_seal()?);
        barrier.mark_relocation_committed()?;
        let peer = hub.reserve_deferred(&batch(&recipient, 1)).map_err(|_| anyhow!("deferred peer"))?;
        peer.commit();
        assert_eq!(hub.live_selected(id), Some(old));
        assert!(matches!(receiver.try_recv(), Receive::Wait));
        reserve(&hub, &batch(&recipient, 2)).commit();
        barrier.commit(next)?;
        assert_eq!(hub.live_selected(id), Some(next));
        for expected in [1, 2] {
            let frame = receiver.recv().await?.unwrap();
            assert!(frame.is_live());
            assert_eq!(sequence(&frame)?, expected);
            frame.written();
        }
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[tokio::test]
    async fn deferred_chat_held_across_a_move_or_rollback_keeps_the_same_lease() -> Result<()> {
        for committed in [false, true] {
            let hub = hub(1);
            let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
            let id = session.identity();
            let old = hub.live_selected(id).unwrap();
            let next = SelectedIdentity { context_revision: 2, ..old };
            let barrier = hub.begin_selected_relocation(id, old, BTreeSet::new())?;
            assert!(barrier.try_seal()?);
            let delayed = hub.reserve_deferred(&batch(&recipient, 3)).map_err(|_| anyhow!("deferred peer"))?;
            let aborted = hub.reserve_deferred(&batch(&recipient, 4)).map_err(|_| anyhow!("aborted peer"))?;
            let current = if committed {
                barrier.mark_relocation_committed()?;
                barrier.commit(next)?;
                next
            } else {
                drop(barrier);
                old
            };
            drop(aborted);
            assert_eq!(hub.usage().messages, 1);
            let following = hub.begin_selected_transition(id, current)?;
            assert!(!following.try_seal()?);
            delayed.commit();
            assert_eq!(hub.live_selected(id), Some(current));
            assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 3);
            assert!(following.try_seal()?);
            assert_eq!(hub.usage().messages, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn deferred_exact_reservation_keeps_unrelated_traffic_flowing() -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let selected = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let deferred =
            hub.try_reserve_exact_selected_deferred(&[(session.identity(), selected)], |_| {
                Ok(Arc::new(SelectedEvent {
                    name: "OnSkillTrained",
                    arguments: Arc::clone(&event(20).arguments),
                }))
            })?;
        reserve(&hub, &batch(&recipient, 10)).commit();
        assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 10);
        let transition = hub.begin_selected_transition(session.identity(), selected)?;
        assert!(!transition.try_seal()?);
        deferred.commit();
        assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 20);
        assert!(transition.try_seal()?);
        Ok(())
    }

    #[tokio::test]
    async fn deferred_exact_group_supports_configured_station_capacity() -> Result<()> {
        let hub = hub(101);
        let mut sessions = Vec::new();
        let mut recipients = Vec::new();
        for id in 1..=101 {
            let (session, receiver, marker, recipient) = selected(&hub, id);
            recipients.push((
                session.identity(),
                SelectedIdentity {
                    character_id: recipient.character_id,
                    context_revision: 1,
                },
            ));
            sessions.push((session, receiver, marker));
        }
        let shared = Arc::new(SelectedEvent {
            name: "OnSkillTrained",
            arguments: Arc::clone(&event(20).arguments),
        });
        let publication =
            hub.try_reserve_exact_selected_deferred(&recipients, |_| Ok(Arc::clone(&shared)))?;
        assert_eq!(hub.usage().messages, 101);
        publication.commit();
        for (_, receiver, _) in &mut sessions {
            assert_eq!(sequence(&receiver.recv().await?.unwrap())?, 20);
        }
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[tokio::test]
    async fn client_call_requires_completed_write_and_exact_reply_then_cleans_up() -> Result<()> {
        use crucysian_protocol::{macho::Address, rpc::build_service_response_payload};
        let hub = hub(1);
        let (session, mut receiver, marker, target) = selected(&hub, 1);
        let ticket = hub.begin_client_call(
            target.character_id,
            client_calls::ClientMethod::ChatInvite,
            Some(17),
        )?;
        assert!(ticket.matches_recipient(&target));
        let replacement_marker = ChatSelectionMarker::test_new();
        let replaced = ChatRecipient {
            lease: Arc::downgrade(&replacement_marker),
            ..target.clone()
        };
        assert!(!ticket.matches_recipient(&replaced));
        let id = ticket.identity();
        let args = Graph {
            root: 0,
            nodes: vec![Value::Tuple(vec![])],
        };
        let reservation = hub.queue_client_call(
            &ticket,
            client_calls::request(id, args, &[], Limits::default())?,
            true,
        )?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
        let publication = Box::new(Reservation {
            hub: Arc::downgrade(&hub),
            id: reservation,
            sessions: ReservationTargets::One(ticket.target.session_id),
            done: false,
            _sender_fence: None,
        });
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Int(id.client as i64),
                Value::Bytes(b"LSC".to_vec()),
                Value::Int(id.proxy as i64),
                Value::Int(id.call_id as i64),
                Value::Int(id.account as i64),
            ],
        };
        let payload = build_service_response_payload(&graph, 0, Limits::default())?;
        let payload_root = payload.root;
        graph.nodes.extend(payload.nodes);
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
            body: Body::CallResponse {
                payload: payload_root,
            },
            oob: 0,
            context_key: 0,
        }
        .append(&mut graph, &[], Limits::default())?;
        let wire = crucysian_protocol::encode_legacy(&graph, Limits::default())?;
        assert!(
            hub.accept_client_response(session.identity(), &wire)
                .is_err()
        );
        publication.commit();
        let message = receiver.recv().await?.unwrap();
        assert!(message.is_live());
        message.written();
        assert!(hub.accept_client_response(session.identity(), &wire)?);
        assert!(matches!(
            ticket.wait(std::time::Duration::from_secs(1)).await?,
            client_calls::Response::Value(_)
        ));
        assert_eq!(hub.pending_calls.load(Ordering::Acquire), 0);
        let cancelled = hub.begin_client_call(
            target.character_id,
            client_calls::ClientMethod::ChatInvite,
            Some(17),
        )?;
        hub.enqueue_client_call(&cancelled, vec![1])?;
        drop(cancelled);
        assert_eq!(hub.usage().messages, 0);
        assert_eq!(hub.pending_calls.load(Ordering::Acquire), 0);
        marker.test_revoke();
        assert!(
            hub.begin_client_call(
                target.character_id,
                client_calls::ClientMethod::ChatInvite,
                Some(17)
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_batches_have_exact_charges_capacity_wakes_and_context_fenced_failures()
    -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let current = SelectedIdentity {
            character_id: recipient.character_id,
            context_revision: 1,
        };
        let next = SelectedIdentity {
            context_revision: 2,
            ..current
        };
        let events = vec![Arc::new(SelectedEvent {
            name: "OnSkillTrained",
            arguments: Arc::clone(&event(1).arguments),
        })];
        let (bytes, messages) = hub.selected_batch_charge(&events)?;
        assert!(matches!(
            hub.try_reserve_selected_at(session.identity(), next, &events),
            Err(SelectedReserveError::Stale)
        ));
        assert_eq!(hub.usage().messages, 0);
        hub.try_reserve_selected_at(session.identity(), current, &events)?
            .commit();
        assert_eq!(
            (hub.usage().reserved_bytes, hub.usage().messages),
            (bytes, messages)
        );
        let message = receiver.recv().await?.unwrap();
        assert_eq!(message.reserved_bytes(), bytes);
        drop(message);
        hub.capacity_changed().await; // consume the previous actual release
        loop {
            match hub.try_reserve_selected_at(session.identity(), current, &events) {
                Ok(reservation) => reservation.commit(),
                Err(SelectedReserveError::Full) => break,
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(hub.live_selected(session.identity()), Some(current));
        let counter = Arc::new(WakeCounter::default());
        let mut changed = Box::pin(hub.capacity_changed());
        assert!(poll_once(changed.as_mut(), &counter).is_pending());
        let message = receiver.recv().await?.unwrap();
        assert!(
            poll_once(changed.as_mut(), &counter).is_pending(),
            "pop retains the actual write capacity"
        );
        drop(message);
        assert!(poll_once(changed.as_mut(), &counter).is_ready());
        drop(changed);
        let stale = receiver.recv().await?.unwrap();
        let replacement = ChatSelectionMarker::test_new();
        session.bind_chat(
            current.character_id,
            next.context_revision,
            Arc::downgrade(&replacement),
        )?;
        assert!(!stale.is_live());
        hub.close_selected_at(session.identity(), current);
        assert_eq!(hub.live_selected(session.identity()), Some(next));
        drop(stale);
        hub.close_selected_at(session.identity(), next);
        assert!(receiver.recv().await?.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hidden_reservations_hold_order_abort_releases_and_fanout_is_all_or_none() -> Result<()>
    {
        let hub = hub(2);
        let (_one, mut first, _marker, recipient) = selected(&hub, 1);
        let (_two, mut second, _other_marker, other) = selected(&hub, 2);
        let shared = event(0);
        reserve(
            &hub,
            &[
                ChatDeliveryItem {
                    recipient: recipient.clone(),
                    event: Arc::clone(&shared),
                },
                ChatDeliveryItem {
                    recipient: other.clone(),
                    event: shared,
                },
            ],
        )
        .commit();
        let first_copy = first.recv().await?.unwrap();
        let second_copy = second.recv().await?.unwrap();
        assert!(
            matches!((&first_copy.prepared,&second_copy.prepared),(PreparedDelivery::Broadcast(a),PreparedDelivery::Broadcast(b)) if Arc::ptr_eq(a,b)),
            "fanout must share one prepared event"
        );
        assert_eq!(hub.usage().messages, 2);
        drop((first_copy, second_copy));
        let older = reserve(&hub, &batch(&recipient, 1));
        let newer = reserve(&hub, &batch(&recipient, 2));
        newer.commit();
        let counter = Arc::new(WakeCounter::default());
        let mut waiting = Box::pin(first.recv());
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        assert_eq!(hub.usage().messages, 2);
        drop(older);
        let Poll::Ready(Ok(Some(message))) = poll_once(waiting.as_mut(), &counter) else {
            panic!("abort must reveal next committed event")
        };
        drop(waiting);
        assert_eq!(sequence(&message)?, 2);
        assert_eq!(
            hub.usage().messages,
            1,
            "pop must retain in-flight capacity"
        );
        drop(message);
        assert_eq!(hub.usage().messages, 0);
        let older = reserve(&hub, &batch(&recipient, 3));
        let newer = reserve(&hub, &batch(&recipient, 4));
        newer.commit();
        older.commit();
        let one = first.recv().await?.unwrap();
        let two = first.recv().await?.unwrap();
        assert_eq!((sequence(&one)?, sequence(&two)?), (3, 4));
        drop((one, two));
        // Fill by actual retained-byte/message charges, then prove a fanout
        // failure never places the healthy recipient's half of that batch.
        loop {
            match hub.reserve(&batch(&recipient, 5)) {
                Ok(reservation) => reservation.commit(),
                Err(error) => {
                    assert_eq!(error.slow.len(), 1);
                    break;
                }
            }
        }
        let before = hub.usage();
        let shared = event(6);
        let items = [
            ChatDeliveryItem {
                recipient: recipient.clone(),
                event: Arc::clone(&shared),
            },
            ChatDeliveryItem {
                recipient: other.clone(),
                event: shared,
            },
        ];
        let Err(error) = hub.reserve(&items) else {
            panic!("full fanout accepted")
        };
        assert_eq!(error.slow.len(), 1);
        assert_eq!(error.slow[0].session_id, recipient.session_id);
        assert_eq!(hub.usage(), before);
        let mut empty = Box::pin(second.recv());
        assert!(poll_once(empty.as_mut(), &counter).is_pending());
        drop(empty);
        hub.request_close(&error.slow);
        assert!(first.recv().await?.is_none());
        reserve(&hub, &batch(&other, 7)).commit();
        let healthy = second.recv().await?.unwrap();
        assert_eq!(sequence(&healthy)?, 7);
        drop(healthy);
        assert!(hub.is_healthy());
        assert_eq!(hub.usage().messages, 0);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exact_selection_revocation_receiver_close_and_retiring_tokens_never_leak_or_double_free()
    -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, marker, recipient) = selected(&hub, 1);
        assert!(session.take_receiver().is_err());
        reserve(&hub, &batch(&recipient, 1)).commit();
        let message = receiver.recv().await?.unwrap();
        let charge = message.reserved_bytes();
        assert_eq!(hub.usage().reserved_bytes, charge);
        let replacement = ChatSelectionMarker::test_new();
        session.bind_chat(91_000_001, 2, Arc::downgrade(&replacement))?;
        assert!(!message.is_live());
        assert!(message.encode(Limits::default()).is_err());
        let Err(stale) = hub.reserve(&batch(&recipient, 2)) else {
            panic!("stale lease accepted")
        };
        hub.request_close(&stale.slow);
        assert_eq!(
            session.close_reason(),
            None,
            "old selection cannot close replacement"
        );
        let current = ChatRecipient {
            character_id: 91_000_001,
            lease: Arc::downgrade(&replacement),
            ..recipient.clone()
        };
        let pending = reserve(&hub, &batch(&current, 3));
        replacement.test_revoke();
        pending.commit();
        assert_eq!(
            hub.usage().messages,
            1,
            "revoked queue token released but in-flight token retained"
        );
        marker.test_revoke();
        drop(session);
        assert!(!message.is_live());
        assert!(receiver.recv().await?.is_none());
        assert_eq!(hub.usage().messages, 1);
        let next = OutboundIdentity {
            session_id: 2,
            client_id: 2 * CLIENT_STRIDE + 42,
            account_id: 2,
        };
        assert!(
            hub.register(next).is_err(),
            "retiring write retains its slot capacity"
        );
        drop(receiver);
        assert!(hub.register(next).is_err());
        drop(message);
        assert_eq!(
            hub.usage(),
            OutboundUsage {
                reserved_bytes: 0,
                messages: 0,
                session_slots: 0
            }
        );
        let (session, receiver, _marker, recipient) = selected(&hub, 2);
        let pending = reserve(&hub, &batch(&recipient, 4));
        drop(receiver);
        assert_eq!(session.close_reason(), Some("outbound receiver closed"));
        assert_eq!(hub.usage().messages, 0);
        pending.commit();
        assert!(hub.reserve(&batch(&recipient, 5)).is_err());
        drop(session);
        assert_eq!(hub.usage().session_slots, 0);
        // A delayed receiver from an ended authentication cannot close a fresh
        // registration even if the caller reuses the numeric routing identity.
        let replacement_hub = OutboundHub::new(42, 2, Arc::from([]), Limits::default())?;
        let (old, old_receiver, _old_marker, _old_recipient) = selected(&replacement_hub, 1);
        drop(old);
        let (fresh, mut fresh_receiver, _fresh_marker, fresh_recipient) =
            selected(&replacement_hub, 1);
        drop(old_receiver);
        assert_eq!(fresh.close_reason(), None);
        reserve(&replacement_hub, &batch(&fresh_recipient, 9)).commit();
        let fresh_message = fresh_receiver.recv().await?.unwrap();
        assert_eq!(sequence(&fresh_message)?, 9);
        drop(fresh_message);
        drop(fresh_receiver);
        drop(fresh);
        assert_eq!(replacement_hub.usage().session_slots, 0);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn quiet_receivers_register_before_check_and_only_wake_for_publish_abort_or_close()
    -> Result<()> {
        let hub = hub(1);
        let (session, mut receiver, _marker, recipient) = selected(&hub, 1);
        let counter = Arc::new(WakeCounter::default());
        let mut waiting = Box::pin(receiver.recv());
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        let initial = counter.0.load(Ordering::Acquire);
        tokio::task::yield_now().await;
        assert_eq!(
            counter.0.load(Ordering::Acquire),
            initial,
            "quiet receive must not self-wake or poll a timer"
        );
        let pending = reserve(&hub, &batch(&recipient, 1));
        assert_eq!(
            counter.0.load(Ordering::Acquire),
            initial,
            "hidden reservation is not visible work"
        );
        pending.commit();
        assert!(counter.0.load(Ordering::Acquire) > initial);
        let Poll::Ready(Ok(Some(message))) = poll_once(waiting.as_mut(), &counter) else {
            panic!("commit wake lost")
        };
        drop(waiting);
        drop(message);
        let mut waiting = Box::pin(receiver.recv());
        assert!(poll_once(waiting.as_mut(), &counter).is_pending());
        // Invalid preparation is an authority failure, never an ordinary full
        // mailbox result naming an unrelated healthy user as slow.
        let invalid = Arc::new(ChatEvent {
            channel: ChannelId::Numeric(1),
            sequence: 2,
            arguments: Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            }),
        });
        let Err(error) = hub.reserve(&[ChatDeliveryItem {
            recipient,
            event: invalid,
        }]) else {
            panic!("invalid event accepted")
        };
        assert!(error.slow.is_empty());
        assert!(!hub.is_healthy());
        assert_eq!(session.close_reason(), Some("outbound authority failed"));
        assert!(matches!(
            poll_once(waiting.as_mut(), &counter),
            Poll::Ready(Ok(None))
        ));
        drop(waiting);
        let reason = receiver.closed().to_string();
        assert!(reason.starts_with("outbound authority failed at outbound.rs:"));
        assert!(!reason.contains(['/', '\\']));
        drop(receiver);
        drop(session);
        assert_eq!(
            hub.usage(),
            OutboundUsage {
                reserved_bytes: 0,
                messages: 0,
                session_slots: 0
            }
        );
        assert!(
            hub.register(OutboundIdentity {
                session_id: 3,
                client_id: 3 * CLIENT_STRIDE + 42,
                account_id: 3
            })
            .is_err()
        );
        Ok(())
    }
}
