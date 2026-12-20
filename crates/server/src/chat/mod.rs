//! Bounded one-process LSC authority. Socket publication belongs to the session
//! writer; only complete delivery batches cross this explicit interface.
mod cspa;
mod wire;
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use crucysian_domain::{
    compatibility::matches_target_marshal_table,
    roles::{ROLE_CHTADMINISTRATOR, ROLE_GMH},
};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    chat::{
        ChatAcl, ChatChannel, ChatSnapshot, NamedChatAclChange, NamedChatCreate, NamedChatPatch,
        ScopedChatMotd,
    },
};
pub use cspa::{CHAT_CSPA_METHODS, ChatCspaService};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::Instant,
};

#[derive(Debug)]
struct ChatRejected(PublicError);
impl std::fmt::Display for ChatRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chat request rejected")
    }
}
impl std::error::Error for ChatRejected {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChannelScope {
    Global,
    Corporation,
    Alliance,
    Militia,
    Local,
    Constellation,
    Region,
}
impl ChannelScope {
    fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Corporation => "corpid",
            Self::Alliance => "allianceid",
            Self::Militia => "warfactionid",
            Self::Local => "solarsystemid2",
            Self::Constellation => "constellationid",
            Self::Region => "regionid",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChannelId {
    Numeric(u64),
    Scoped(ChannelScope, u64),
}

#[derive(Debug, Clone)]
pub struct ChatRecipient {
    pub session_id: u64,
    pub client_id: u64,
    pub character_id: u64,
    /// Root mailboxes must verify that this exact selected lease is still live.
    pub lease: Weak<ChatSelectionMarker>,
}
/// Selection liveness is independent of outstanding references or cleanup.
pub struct ChatSelectionMarker {
    live: AtomicBool,
    revoked: tokio::sync::Notify,
}
impl ChatSelectionMarker {
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    fn revoke(&self) {
        self.live.store(false, Ordering::Release);
        self.revoked.notify_waiters();
    }
    pub(crate) async fn wait_revoked(&self) {
        loop {
            let notified = self.revoked.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_live() {
                return;
            }
            notified.await;
        }
    }
    #[cfg(test)]
    pub(crate) fn test_new() -> Arc<Self> {
        Arc::new(Self {
            live: AtomicBool::new(true),
            revoked: tokio::sync::Notify::new(),
        })
    }
    #[cfg(test)]
    pub(crate) fn test_revoke(&self) {
        self.revoke();
    }
}
impl std::fmt::Debug for ChatSelectionMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatSelectionMarker")
            .field("live", &self.is_live())
            .finish()
    }
}
pub struct ChatEvent {
    pub channel: ChannelId,
    pub sequence: u64,
    /// Exact five OnLSC arguments. The writer wraps them as the authenticated
    /// client-addressed notification; this module never creates a socket writer.
    pub arguments: Arc<Graph>,
}
#[derive(Clone)]
pub struct ChatDeliveryItem {
    pub recipient: ChatRecipient,
    pub event: Arc<ChatEvent>,
}
pub struct ChatBackpressure {
    pub slow: Vec<ChatRecipient>,
    /// Exact recipients whose old scoped membership is being relocated.
    pub transitioning: Vec<ChatRecipient>,
}
/// Dropping a reservation aborts all unpublished items. Commit is nonblocking
/// and cannot fail; disconnected recipients may discard their reserved items.
pub trait ChatPublication: Send {
    fn commit(self: Box<Self>);
}
pub trait ChatDelivery: Send + Sync + 'static {
    /// Reserve the complete batch without exposing it. On failure name ONLY
    /// full/closing recipients. Drop aborts and commit publishes in order.
    fn reserve(
        &self,
        batch: &[ChatDeliveryItem],
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure>;
    /// Reserve capacity and encoded payloads without placing a queue head;
    /// commit appends them at the actual authority transition boundary.
    fn reserve_deferred(
        &self,
        batch: &[ChatDeliveryItem],
    ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
        self.reserve(batch)
    }
    /// Only mark closure/wake writers. Never drop a lease or call this authority
    /// synchronously: publication holds its ordering mutex.
    fn request_close(&self, slow: &[ChatRecipient]);
    /// Invalidate only precommit relocations for the named exact leases.
    /// Called from the ordered cleanup worker, never from a socket writer.
    fn cancel_precommit_relocations(&self, _recipients: &[ChatRecipient]) -> bool {
        false
    }
    /// Wake the session owner and stop chat admission after an internal cleanup
    /// failure. This must never synchronously call back into chat.
    fn authority_failed(&self);
    /// Whether channel broadcasts go through shared ordered feeds (the hub does).
    fn feeds(&self) -> bool {
        false
    }
    /// A new shared ordered feed for one channel's members.
    fn feed(&self) -> Option<Arc<crate::outbound::Feed>> {
        None
    }
    /// Encode a channel event once for its feed.
    fn prepare_feed_event(&self, _event: &ChatEvent) -> Result<crate::outbound::PreparedFeedEvent> {
        bail!("this chat delivery has no feeds")
    }
}
/// One channel event appended to its feed when the change it reports commits.
struct FeedAppend {
    feed: Arc<crate::outbound::Feed>,
    event: crate::outbound::PreparedFeedEvent,
}
impl ChatPublication for FeedAppend {
    fn commit(self: Box<Self>) {
        if let Err(error) = self.feed.append(&self.event) {
            eprintln!("chat feed append failed: {error:#}");
        }
    }
}
#[derive(Debug)]
struct ChatRelocationBusy(Vec<ChatRecipient>);
impl std::fmt::Display for ChatRelocationBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chat relocation in progress")
    }
}
impl std::error::Error for ChatRelocationBusy {}
#[derive(Clone, Copy)]
pub struct ChatLimits {
    pub sessions: usize,
    pub channels: usize,
    pub channels_per_session: usize,
    /// Members of one Local, constellation, region or corporation channel.
    pub channel_members: usize,
    /// Members of one player-made channel.
    pub player_channel_members: usize,
    pub history_per_channel: usize,
    /// The client's own longest chat line (Crucible: 256 UTF-16 units).
    pub message_utf16_units: usize,
    pub rate_burst: u32,
    pub messages_per_second: f64,
}
/// Crucible's longest chat line, in UTF-16 units: a client rule, not a capacity.
pub const MESSAGE_UTF16_UNITS: usize = 256;
impl ChatLimits {
    pub fn from_config(limits: &crucysian_tools::ServerLimits, sessions: usize) -> Self {
        Self {
            sessions,
            channels: limits.chat_channels_for(sessions),
            channels_per_session: limits.chat_channels_per_session,
            channel_members: limits.channel_members_for(sessions),
            player_channel_members: limits.player_channel_members,
            history_per_channel: limits.chat_history,
            message_utf16_units: MESSAGE_UTF16_UNITS,
            rate_burst: limits.chat_rate_burst,
            messages_per_second: limits.chat_messages_per_second,
        }
    }
}
impl Default for ChatLimits {
    /// The configuration's defaults for a small server (tests).
    fn default() -> Self {
        Self::from_config(&crucysian_tools::ServerLimits::default(), 100)
    }
}
#[derive(Clone)]
struct Actor {
    character: u64,
    corporation: u64,
    alliance: Option<u64>,
    war_faction: Option<u64>,
    roles: u64,
    corporation_roles: u64,
}
struct Participant {
    recipient: ChatRecipient,
    actor: Actor,
    selected: Arc<CharacterStateSnapshot>,
    channels: BTreeSet<ChannelId>,
    tokens: f64,
    last: Instant,
}
struct LiveChannel {
    sequence: u64,
    members: BTreeSet<u64>,
    history: VecDeque<Arc<ChatEvent>>,
    /// Joins, leaves and lines for every member, in one order (None: no feeds).
    feed: Option<Arc<crate::outbound::Feed>>,
}
struct State {
    next_sequence: u64,
    sessions: BTreeMap<u64, Participant>,
    channels: BTreeMap<ChannelId, LiveChannel>,
    temporary: BTreeMap<u64, ChatChannel>,
    scoped_reads: BTreeMap<ChannelId, Arc<AtomicUsize>>,
    scoped_relocations: BTreeMap<ChannelId, Arc<RelocationToken>>,
    moving: BTreeMap<u64, Arc<RelocationToken>>,
    invites: BTreeMap<u64, Weak<InviteGrant>>,
    /// Feed holds a command took for the member lists in its reply.
    holds: Vec<crate::outbound::FeedHold>,
    /// While set, a join leaves its member rows to be built after the chat lock is
    /// released (the snapshot and its hold are taken under it): `deferred_rows`
    /// holds each placeholder node and the members it stands for.
    defer_rows: bool,
    deferred_rows: Vec<(usize, Vec<Actor>)>,
}
const INVITE_PENDING: u8 = 0;
const INVITE_CLAIMED: u8 = 1;
const INVITE_CANCELED: u8 = 2;
struct InviteGrant {
    phase: Arc<AtomicU8>,
    issuer: ChatRecipient,
    target: ChatRecipient,
    selected: Arc<CharacterStateSnapshot>,
    actor: Actor,
    channel: u64,
    expected_acl: Vec<ChatAcl>,
    temporary: bool,
    needs_grant: bool,
}
struct InviteGrantLease(Arc<InviteGrant>);
impl Drop for InviteGrantLease {
    fn drop(&mut self) {
        let _ = self.0.phase.compare_exchange(
            INVITE_PENDING,
            INVITE_CANCELED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}
struct ScopeReadHold(Vec<Arc<AtomicUsize>>);
impl Drop for ScopeReadHold {
    fn drop(&mut self) {
        for count in &self.0 {
            let previous = count.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous > 0);
        }
    }
}
struct ChatReply {
    graph: Arc<Graph>,
    reads: ScopeReadHold,
    /// Keeps every later event behind this reply's member lists until it is written.
    feeds: Vec<crate::outbound::FeedHold>,
}
struct ScopeMove {
    old: ChannelId,
    new: ChannelId,
    old_sequence: u64,
    new_sequence: u64,
}
struct RelocationToken {
    phase: AtomicU8,
    completion: Mutex<bool>,
    changed: std::sync::Condvar,
    moving: ChatRecipient,
}
pub(crate) struct ChatContextTransition {
    pub session_id: u64,
    pub client_id: u64,
    pub roles: u64,
    pub selected: Arc<CharacterStateSnapshot>,
}
/// Scope facts shared by docked relocation and future movement authorities.
#[derive(Clone, Copy)]
pub(crate) struct ChatContextScopes {
    pub solar_system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
}
pub(crate) struct ChatTransitionAdmission {
    token: Arc<RelocationToken>,
    selected: Arc<CharacterStateSnapshot>,
    target: ChatContextScopes,
    departure: Option<Box<dyn ChatPublication>>,
    arrival: Option<Box<dyn ChatPublication>>,
}
pub(crate) struct ChatTransitionPublication<P> {
    inner: P,
    token: Arc<RelocationToken>,
    selected: Arc<CharacterStateSnapshot>,
    departure: Option<Box<dyn ChatPublication>>,
    arrival: Option<Box<dyn ChatPublication>>,
    committed: bool,
}
impl ChatTransitionAdmission {
    /// Invoke inside the movement transaction's prepare callback. `build` must
    /// be bounded pure preparation: no I/O, SQL, or chat/registry locks.
    pub(crate) fn prepare<P, F>(
        self,
        profile: &CharacterStateSnapshot,
        build: F,
    ) -> crucysian_storage::Result<ChatTransitionPublication<P>>
    where
        P: crucysian_storage::docked_ship_transitions::BoardingPublication,
        F: FnOnce(Arc<CharacterStateSnapshot>) -> crucysian_storage::Result<P>,
    {
        if !context_profile_matches(&self.selected, self.target, profile) {
            return Err(crucysian_storage::Error::Conflict(
                "chat transition profile changed",
            ));
        }
        if self
            .token
            .phase
            .compare_exchange(
                RELOCATION_PREPARED,
                RELOCATION_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(crucysian_storage::Error::PublicationBusy);
        }
        let selected = Arc::new(profile.clone());
        Ok(ChatTransitionPublication {
            inner: build(Arc::clone(&selected))?,
            token: self.token,
            selected,
            departure: self.departure,
            arrival: self.arrival,
            committed: false,
        })
    }
}
impl<P: crucysian_storage::docked_ship_transitions::BoardingPublication>
    crucysian_storage::docked_ship_transitions::BoardingPublication
    for ChatTransitionPublication<P>
{
    fn committed(&mut self) {
        self.committed = true;
        self.inner.committed();
    }
}
struct PendingRelocationGuard<'a> {
    authority: &'a ChatAuthority,
    token: Arc<RelocationToken>,
    active: bool,
}
impl Drop for PendingRelocationGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut state) = self.authority.state.lock() {
            state
                .scoped_relocations
                .retain(|_, value| !Arc::ptr_eq(value, &self.token));
            state
                .moving
                .retain(|_, value| !Arc::ptr_eq(value, &self.token));
        } else {
            self.authority.fail_cleanup();
        }
        if !self
            .authority
            .delivery
            .cancel_precommit_relocations(std::slice::from_ref(&self.token.moving))
        {
            self.authority.fail_cleanup();
        }
        self.token.finish();
    }
}
const RELOCATION_PREPARED: u8 = 0;
const RELOCATION_CLAIMED: u8 = 1;
const RELOCATION_FINISHED: u8 = 2;
const RELOCATION_CANCELED: u8 = 3;
impl RelocationToken {
    fn finish(&self) {
        self.phase.store(RELOCATION_FINISHED, Ordering::Release);
        let mut done = self
            .completion
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *done = true;
        self.changed.notify_all();
    }
    fn wait_finished(&self) {
        let mut done = self
            .completion
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while !*done {
            done = self
                .changed
                .wait(done)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}
enum CleanupCommand {
    Detach(u64, Weak<ChatSelectionMarker>),
    #[cfg(test)]
    Barrier(mpsc::Sender<()>),
}
pub struct ChatAuthority {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    delivery: Arc<dyn ChatDelivery>,
    limits: ChatLimits,
    wire_limits: Limits,
    state: Mutex<State>,
    cleanup: SyncSender<CleanupCommand>,
    cleanup_failed: AtomicBool,
    client_calls: OnceLock<Arc<crate::outbound::OutboundHub>>,
    invites_enabled: AtomicBool,
}
/// Root must retain exactly this lease through the selected login lifetime.
/// A stale drop cannot remove a newer selected registration.
pub struct ChatSessionLease {
    authority: Weak<ChatAuthority>,
    session: u64,
    marker: Arc<ChatSelectionMarker>,
}
impl ChatSessionLease {
    /// Identifies this exact selected registration without extending its lifetime.
    pub fn marker(&self) -> Weak<ChatSelectionMarker> {
        Arc::downgrade(&self.marker)
    }
}
impl Drop for ChatSessionLease {
    fn drop(&mut self) {
        self.marker.revoke();
        if let Some(authority) = self.authority.upgrade()
            && authority
                .cleanup
                .try_send(CleanupCommand::Detach(
                    self.session,
                    Arc::downgrade(&self.marker),
                ))
                .is_err()
        {
            authority.fail_cleanup();
        }
    }
}
pub struct ChatService {
    authority: Arc<ChatAuthority>,
}
impl ChatService {
    pub fn new(authority: Arc<ChatAuthority>) -> Self {
        Self { authority }
    }
}

impl ChatAuthority {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        delivery: Arc<dyn ChatDelivery>,
        limits: ChatLimits,
        wire_limits: Limits,
    ) -> Result<Arc<Self>> {
        ensure!(
            matches_target_marshal_table(&strings),
            "chat marshal table mismatch"
        );
        Self::construct(storage, work, strings, delivery, limits, wire_limits)
    }
    fn construct(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        delivery: Arc<dyn ChatDelivery>,
        limits: ChatLimits,
        wire_limits: Limits,
    ) -> Result<Arc<Self>> {
        ensure!(
            limits.sessions > 0
                && limits.channels > 0
                && limits.channels_per_session > 0
                && limits.channel_members > 0
                && limits.player_channel_members > 0
                && (1..=256).contains(&limits.message_utf16_units)
                && limits.rate_burst > 0
                && limits.messages_per_second.is_finite()
                && limits.messages_per_second > 0.0,
            "invalid chat limits"
        );
        ensure!(
            wire_limits.nodes >= 128
                && wire_limits.container_items >= 64
                && wire_limits.bytes >= 4096
                && wire_limits.depth >= 16,
            "invalid chat wire limits"
        );
        let (cleanup, receiver) = mpsc::sync_channel(limits.sessions);
        let authority = Arc::new(Self {
            storage,
            work,
            strings,
            delivery,
            limits,
            wire_limits,
            state: Mutex::new(State {
                next_sequence: 0,
                sessions: BTreeMap::new(),
                channels: BTreeMap::new(),
                temporary: BTreeMap::new(),
                scoped_reads: BTreeMap::new(),
                scoped_relocations: BTreeMap::new(),
                moving: BTreeMap::new(),
                invites: BTreeMap::new(),
                holds: Vec::new(),
                defer_rows: false,
                deferred_rows: Vec::new(),
            }),
            cleanup,
            cleanup_failed: AtomicBool::new(false),
            client_calls: OnceLock::new(),
            invites_enabled: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&authority);
        std::thread::Builder::new()
            .name("chat-cleanup".into())
            .spawn(move || {
                while let Ok(command) = receiver.recv() {
                    let Some(authority) = weak.upgrade() else {
                        break;
                    };
                    match command {
                        CleanupCommand::Detach(session, marker) => {
                            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                authority.detach(session, &marker)
                            }))
                            .is_err()
                            {
                                authority.fail_cleanup();
                                break;
                            }
                        }
                        #[cfg(test)]
                        CleanupCommand::Barrier(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            })?;
        Ok(authority)
    }
    /// Private chat invitations (and each account's contact cost), installed before
    /// selected sessions.
    pub fn enable_invites(&self, hub: Arc<crate::outbound::OutboundHub>) -> Result<()> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow!("chat authority unavailable"))?;
        ensure!(
            state.sessions.is_empty(),
            "invite setup requires no selected sessions"
        );
        self.client_calls
            .set(hub)
            .map_err(|_| anyhow!("invite support already installed"))?;
        self.invites_enabled.store(true, Ordering::Release);
        Ok(())
    }
    pub async fn attach_selected(
        self: &Arc<Self>,
        session: &LoginSession,
    ) -> Result<ChatSessionLease> {
        ensure!(
            session.uses_storage(&self.storage),
            "chat authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("chat requires selected character")?;
        let db = self.storage.clone();
        let expected = Arc::clone(&selected);
        let initialize_contact_cost = self.invites_enabled.load(Ordering::Acquire);
        let inherited_fence = session
            .character_control()
            .selection_attachment_fenced(&selected)?;
        let (snapshot, guard) = self
            .work
            .submit(move || -> Result<_> {
                let guard = if inherited_fence {
                    None
                } else {
                    let (fenced, guard) = db.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &fenced),
                        "chat attachment context changed"
                    );
                    Some(guard)
                };
                let snapshot = db.chat_snapshot_docked(
                    expected.account_id,
                    expected.character_id,
                    expected.context_revision,
                    vec![],
                )?;
                if initialize_contact_cost {
                    db.initialize_chat_contact_cost(expected.account_id)?;
                }
                Ok((snapshot, guard))
            })?
            .await??;
        ensure!(
            same_inventory_context(&selected, &snapshot.profile),
            "chat selected context changed"
        );
        let current = session
            .selected_character()?
            .context("chat selection ended")?;
        ensure!(Arc::ptr_eq(&selected, &current), "chat selection changed");
        let marker = Arc::new(ChatSelectionMarker {
            live: AtomicBool::new(true),
            revoked: tokio::sync::Notify::new(),
        });
        let recipient = ChatRecipient {
            session_id: session.session_id(),
            client_id: session.client_id(),
            character_id: selected.character_id,
            lease: Arc::downgrade(&marker),
        };
        let actor = actor(&snapshot, session.roles().bits());
        let authority = Arc::clone(self);
        let expected = Arc::clone(&selected);
        let session_id = session.session_id();
        let lease = self
            .work
            .submit(move || -> Result<_> {
                let _guard = guard;
                authority.insert(recipient, expected, actor)?;
                Ok(ChatSessionLease {
                    authority: Arc::downgrade(&authority),
                    session: session_id,
                    marker,
                })
            })?
            .await??;
        let current = session
            .selected_character()?
            .context("chat selection ended")?;
        ensure!(Arc::ptr_eq(&selected, &current), "chat selection changed");
        Ok(lease)
    }
    fn insert(
        &self,
        recipient: ChatRecipient,
        selected: Arc<CharacterStateSnapshot>,
        actor: Actor,
    ) -> Result<()> {
        ensure!(
            !self.cleanup_failed.load(Ordering::Acquire),
            "chat cleanup unavailable"
        );
        ensure!(
            actor.roles <= i64::MAX as u64,
            "chat role mask exceeds descriptor range"
        );
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("chat authority unavailable"))?;
        ensure!(
            state.sessions.len() < self.limits.sessions
                && !state.sessions.contains_key(&recipient.session_id)
                && !state
                    .sessions
                    .values()
                    .any(|p| p.actor.character == actor.character),
            "chat selected registration conflict/capacity"
        );
        state.sessions.insert(
            recipient.session_id,
            Participant {
                recipient,
                actor,
                selected,
                channels: BTreeSet::new(),
                tokens: f64::from(self.limits.rate_burst),
                last: Instant::now(),
            },
        );
        Ok(())
    }
    fn participant<'a>(
        &self,
        state: &'a mut State,
        session_id: u64,
        client_id: u64,
        roles: u64,
        selected: &Arc<CharacterStateSnapshot>,
        snapshot: &ChatSnapshot,
    ) -> Result<&'a mut Participant> {
        let participant = state
            .sessions
            .get_mut(&session_id)
            .context("chat lease not attached")?;
        ensure!(
            !self.cleanup_failed.load(Ordering::Acquire)
                && participant
                    .recipient
                    .lease
                    .upgrade()
                    .is_some_and(|marker| marker.is_live())
                && participant.recipient.client_id == client_id
                && same_inventory_context(selected, &snapshot.profile),
            "chat selected lease/context mismatch"
        );
        if !Arc::ptr_eq(&participant.selected, selected) {
            // A completed ship switch or corporation change replaces the selected
            // profile Arc but retains the exact chat lease. The client itself leaves
            // the old corporation's channels and joins the new one's when its session
            // changes (00340:281,307). Permit only that same-character, same-location
            // forward generation; relocation requires a separate ordered membership
            // transition.
            let old = &participant.selected;
            ensure!(
                **old == **selected
                    || (old.account_id == selected.account_id
                        && old.character_id == selected.character_id
                        && old.name == selected.name
                        && old.station_id == selected.station_id
                        && old.solar_system_id == selected.solar_system_id
                        && old.constellation_id == selected.constellation_id
                        && old.region_id == selected.region_id
                        && old.context_revision < selected.context_revision
                        && old.data_revision < selected.data_revision),
                "chat selected scope changed without a membership transition"
            );
            participant.selected = Arc::clone(selected);
        }
        participant.actor = actor(snapshot, roles);
        Ok(participant)
    }
    /// Membership may change while a client is silent in chat. Before its
    /// next move, advance the same selected lease and unsubscribe it from
    /// channels it has lost. Joining new channels remains a client request.
    pub(crate) fn change_membership(
        &self,
        identity: crate::outbound::OutboundIdentity,
        selected: &CharacterStateSnapshot,
        guest: crate::docked_services::StationGuest,
        roles: u64,
    ) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| anyhow!("chat authority unavailable"))?;
        let session = identity.session_id;
        let participant = state.sessions.get(&session).context("chat lease not attached")?;
        let old = &participant.selected;
        ensure!(
            live_session(&state, session)
                && !state.moving.contains_key(&session)
                && participant.recipient.client_id == identity.client_id
                && identity.account_id == selected.account_id
                && old.account_id == selected.account_id
                && old.character_id == selected.character_id
                && old.name == selected.name
                && guest.character_id == selected.character_id
                && guest.corporation_id == selected.corporation_id
                && !crate::character_control::place_changed(old, selected)
                && old.region_id == selected.region_id
                && old.constellation_id == selected.constellation_id
                && (same_inventory_context(old, selected)
                    || (old.context_revision < selected.context_revision
                        && old.data_revision < selected.data_revision)),
            "chat membership lease changed"
        );
        let lost: Vec<_> = participant.channels.iter().filter(|channel| match channel {
            ChannelId::Scoped(ChannelScope::Corporation, id) => *id != guest.corporation_id,
            ChannelId::Scoped(ChannelScope::Alliance, id) => Some(*id) != guest.alliance_id,
            ChannelId::Scoped(ChannelScope::Militia, id) => Some(*id) != guest.war_faction_id,
            _ => false,
        }).cloned().collect();
        if !lost.is_empty() {
            self.leave(&mut state, session, &lost, &lost.iter().cloned().collect(), || Ok(()))?;
        }
        let participant = state.sessions.get_mut(&session).context("chat lease ended")?;
        participant.selected = Arc::new(selected.clone());
        participant.actor.corporation = guest.corporation_id;
        participant.actor.corporation_roles = roles;
        participant.actor.alliance = guest.alliance_id;
        participant.actor.war_faction = guest.war_faction_id;
        Ok(())
    }

    fn reserve(&self, batch: Vec<ChatDeliveryItem>) -> Result<Option<Box<dyn ChatPublication>>> {
        self.reserve_mode(batch, false)
    }
    fn reserve_mode(
        &self,
        mut batch: Vec<ChatDeliveryItem>,
        deferred: bool,
    ) -> Result<Option<Box<dyn ChatPublication>>> {
        // Each failed iteration removes at least one identified slow recipient;
        // healthy recipients are never closed because another queue is full.
        while !batch.is_empty() {
            let result = if deferred {
                self.delivery.reserve_deferred(&batch)
            } else {
                self.delivery.reserve(&batch)
            };
            match result {
                Ok(publication) => return Ok(Some(publication)),
                Err(failure) => {
                    if !failure.transitioning.is_empty() {
                        ensure!(
                            failure.transitioning.iter().all(|recipient| batch
                                .iter()
                                .any(|item| same_recipient(&item.recipient, recipient))),
                            "chat delivery named unrelated transition"
                        );
                        return Err(ChatRelocationBusy(failure.transitioning).into());
                    }
                    ensure!(
                        !failure.slow.is_empty(),
                        "chat delivery returned empty backpressure"
                    );
                    let mut slow = BTreeMap::new();
                    for recipient in failure.slow {
                        ensure!(
                            batch
                                .iter()
                                .any(|item| same_recipient(&item.recipient, &recipient)),
                            "chat delivery named unrelated recipient"
                        );
                        slow.insert(recipient.session_id, recipient);
                    }
                    let slow = slow.into_values().collect::<Vec<_>>();
                    self.delivery.request_close(&slow);
                    batch.retain(|item| !slow.iter().any(|p| same_recipient(p, &item.recipient)));
                }
            }
        }
        Ok(None)
    }
    fn event(
        &self,
        id: &ChannelId,
        sequence: u64,
        count: usize,
        method: &str,
        who: &Actor,
        message: Option<&str>,
    ) -> Result<Arc<ChatEvent>> {
        Ok(Arc::new(ChatEvent {
            channel: id.clone(),
            sequence,
            arguments: Arc::new(wire::event(
                id,
                count,
                method,
                who,
                message,
                self.wire_limits,
            )?),
        }))
    }
    fn detach(&self, session: u64, marker: &Weak<ChatSelectionMarker>) {
        let mut state = loop {
            let Ok(mut state) = self.state.lock() else {
                self.fail_cleanup();
                return;
            };
            let Some(leaving) = state
                .sessions
                .get(&session)
                .filter(|p| p.recipient.lease.ptr_eq(marker))
            else {
                return;
            };
            let pending = state.moving.get(&session).cloned().or_else(|| {
                leaving
                    .channels
                    .iter()
                    .find_map(|id| state.scoped_relocations.get(id).cloned())
            });
            let Some(token) = pending else {
                break state;
            };
            match token.phase.load(Ordering::Acquire) {
                RELOCATION_PREPARED => {
                    if token
                        .phase
                        .compare_exchange(
                            RELOCATION_PREPARED,
                            RELOCATION_CANCELED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        if !self
                            .delivery
                            .cancel_precommit_relocations(std::slice::from_ref(&token.moving))
                        {
                            self.fail_cleanup();
                            return;
                        }
                        state
                            .scoped_relocations
                            .retain(|_, value| !Arc::ptr_eq(value, &token));
                        state.moving.retain(|_, value| !Arc::ptr_eq(value, &token));
                    }
                }
                RELOCATION_CLAIMED => {
                    // The SQLite callback claimed the transition. Release the
                    // chat mutex before waiting for its commit/rollback; this
                    // dedicated bounded cleanup worker never polls or performs
                    // I/O and the transaction owner always signals completion.
                    drop(state);
                    token.wait_finished();
                }
                RELOCATION_FINISHED | RELOCATION_CANCELED => {
                    state
                        .scoped_relocations
                        .retain(|_, value| !Arc::ptr_eq(value, &token));
                    state.moving.retain(|_, value| !Arc::ptr_eq(value, &token));
                }
                _ => {
                    self.fail_cleanup();
                    return;
                }
            }
        };
        let Some(leaving) = state.sessions.remove(&session) else {
            return;
        };
        let mut batch = Vec::new();
        let mut affected = Vec::new();
        for id in &leaving.channels {
            let sequence = state.next_sequence.checked_add(1);
            if let Some(sequence) = sequence {
                state.next_sequence = sequence;
            }
            if let Some(channel) = state.channels.get_mut(id) {
                channel.members.remove(&session);
                if let Some(feed) = &channel.feed {
                    feed.remove(session);
                }
                if let Some(sequence) = sequence {
                    channel.sequence = sequence;
                    affected.push((
                        id.clone(),
                        sequence,
                        channel.members.iter().copied().collect::<Vec<_>>(),
                        channel.feed.clone(),
                    ));
                }
            }
        }
        let mut fed = Vec::new();
        let character = leaving.recipient.character_id;
        for (id, sequence, members, feed) in affected {
            // A pilot who logged in again is still in the channel through the
            // newer session: the old one leaving is not a departure.
            if members.iter().any(|member| {
                state
                    .sessions
                    .get(member)
                    .is_some_and(|p| p.recipient.character_id == character)
            }) {
                continue;
            }
            match self.event(
                &id,
                sequence,
                members.len(),
                "LeaveChannel",
                &leaving.actor,
                None,
            ) {
                Ok(event) if feed.is_some() => {
                    match self.delivery.prepare_feed_event(&event) {
                        Ok(prepared) => fed.push((feed.expect("checked"), prepared)),
                        Err(error) => eprintln!("chat departure could not be prepared: {error:#}"),
                    }
                }
                Ok(event) => {
                    for member in members {
                        if let Some(p) = state.sessions.get(&member) {
                            batch.push(ChatDeliveryItem {
                                recipient: p.recipient.clone(),
                                event: Arc::clone(&event),
                            });
                        }
                    }
                }
                Err(_) => {
                    let slow = members
                        .iter()
                        .filter_map(|id| state.sessions.get(id).map(|p| p.recipient.clone()))
                        .collect::<Vec<_>>();
                    self.delivery.request_close(&slow);
                }
            }
        }
        let mut attempts = 0usize;
        let publication = loop {
            let result = self.reserve(batch.clone());
            if let Err(error) = &result
                && let Some(busy) = error.downcast_ref::<ChatRelocationBusy>()
            {
                attempts += 1;
                if attempts <= self.limits.sessions
                    && self.delivery.cancel_precommit_relocations(&busy.0)
                {
                    continue;
                }
                self.fail_cleanup();
                return;
            }
            break result;
        };
        if publication.is_err() {
            let recipients = batch
                .into_iter()
                .map(|item| item.recipient)
                .collect::<Vec<_>>();
            self.delivery.request_close(&recipients);
        }
        state.channels.retain(|_, c| !c.members.is_empty());
        prune_temporary(&mut state);
        if let Ok(Some(publication)) = publication {
            publication.commit();
        }
        for (feed, event) in fed {
            if let Err(error) = feed.append(&event) {
                eprintln!("chat departure feed append failed: {error:#}");
            }
        }
    }
    fn join(
        &self,
        state: &mut State,
        session: u64,
        ids: &[ChannelId],
        snapshot: &ChatSnapshot,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<Graph> {
        self.join_with_invite(state, session, ids, snapshot, None, commit)
    }
    fn join_with_invite(
        &self,
        state: &mut State,
        session: u64,
        ids: &[ChannelId],
        snapshot: &ChatSnapshot,
        invite: Option<&InviteGrant>,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<Graph> {
        let participant = state.sessions.get(&session).context("missing chat lease")?;
        let who = participant.actor.clone();
        let unique = ids.iter().cloned().collect::<BTreeSet<_>>();
        ensure!(unique.len() == ids.len(), "duplicate chat join");
        let new = ids
            .iter()
            .filter(|id| allowed(id, snapshot, &who, 1) && !participant.channels.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        ensure!(
            participant.channels.len() + new.len() <= self.limits.channels_per_session,
            "chat per-session channel capacity"
        );
        ensure!(
            state.channels.len()
                + new
                    .iter()
                    .filter(|id| !state.channels.contains_key(*id))
                    .count()
                <= self.limits.channels,
            "chat channel capacity"
        );
        let mut graph = Graph {
            root: 0,
            nodes: vec![],
        };
        let mut results = Vec::new();
        let mut changes = Vec::new();
        let mut batch = Vec::new();
        let mut next_sequence = state.next_sequence;
        if let Some(invite) = invite.filter(|permit| permit.needs_grant) {
            let id = ChannelId::Numeric(invite.channel);
            ensure!(
                ids == [id.clone()],
                "invite join must target exactly its channel"
            );
            let members = state
                .channels
                .get(&id)
                .context("invite channel is no longer live")?
                .members
                .iter()
                .filter(|id| live_session(state, **id))
                .copied()
                .collect::<Vec<_>>();
            next_sequence = next_sequence
                .checked_add(1)
                .context("chat sequence exhausted")?;
            let arguments = wire::event_args(
                &id,
                members.len(),
                "AccessControl",
                &invite.actor,
                vec![
                    wire::optional(Some(invite.target.character_id)),
                    Value::Int(3),
                    wire::optional(None),
                    Value::Int(3),
                    Value::Unicode(String::new()),
                    Value::Unicode(invite.selected.name.clone()),
                ],
                self.wire_limits,
            )?;
            let event = Arc::new(ChatEvent {
                channel: id,
                sequence: next_sequence,
                arguments: Arc::new(arguments),
            });
            batch.extend(members.iter().map(|member| ChatDeliveryItem {
                recipient: state.sessions[member].recipient.clone(),
                event: Arc::clone(&event),
            }));
        }
        let mut fed_joins = Vec::new();
        let mut listed = Vec::new();
        let mut deferred = Vec::new();
        for id in ids {
            if !allowed(id, snapshot, &who, 1) {
                results.push(denied_join_row(&mut graph, id));
                continue;
            }
            let mut members = state
                .channels
                .get(id)
                .map_or_else(BTreeSet::new, |c| c.members.clone());
            let inserted = members.insert(session);
            // One row per pilot, even while a pilot who logged in again has its
            // old session still leaving.
            let mut listed_pilots = BTreeSet::new();
            let actors = members
                .iter()
                .filter(|id| live_session(state, **id))
                .filter_map(|id| state.sessions.get(id).map(|p| p.actor.clone()))
                .filter(|actor| listed_pilots.insert(actor.character))
                .collect::<Vec<_>>();
            let crowd = if numeric(id, &snapshot.channels).is_some_and(|c| !c.mailing_list) {
                self.limits.player_channel_members
            } else {
                self.limits.channel_members
            };
            if actors.len() > crowd {
                return Err(ChatRejected(PublicError::Busy).into());
            }
            let cid = wire::channel(&mut graph, id);
            let ok = wire::push(&mut graph, Value::Bool(true));
            let catalog = numeric(id, &snapshot.channels);
            let motd = match id {
                ChannelId::Scoped(scope, key) => snapshot
                    .scoped_motds
                    .get(&(scope.name().to_owned(), *key))
                    .map_or("", String::as_str),
                ChannelId::Numeric(_) => catalog.map_or("", |c| c.motd.as_str()),
            };
            let info = wire::info(&mut graph, id, catalog, motd);
            let acl = wire::acl(&mut graph, catalog, self.wire_limits)?;
            let rows = if state.defer_rows {
                let placeholder = wire::push(&mut graph, Value::None);
                deferred.push((placeholder, actors.clone()));
                placeholder
            } else {
                wire::members(&mut graph, &actors, self.wire_limits)?
            };
            let payload = wire::push(&mut graph, Value::Tuple(vec![info, acl, rows]));
            results.push(wire::push(&mut graph, Value::Tuple(vec![cid, ok, payload])));
            if inserted {
                next_sequence = next_sequence
                    .checked_add(1)
                    .context("chat sequence exhausted")?;
                let sequence = next_sequence;
                let event = self.event(id, sequence, actors.len(), "JoinChannel", &who, None)?;
                if self.delivery.feeds() {
                    fed_joins.push((id.clone(), self.delivery.prepare_feed_event(&event)?));
                } else {
                    for member in members
                        .iter()
                        .filter(|member| live_session(state, **member))
                    {
                        batch.push(ChatDeliveryItem {
                            recipient: state.sessions[member].recipient.clone(),
                            event: Arc::clone(&event),
                        });
                    }
                }
                changes.push((id.clone(), sequence, members));
            }
            listed.push(id.clone());
        }
        graph.root = wire::push(&mut graph, Value::List(results));
        if deferred.is_empty() {
            encode_legacy(&graph, self.wire_limits)?;
        }
        let publication = self.reserve(batch)?;
        if let Err(error) = commit() {
            if let Some(invite) = invite
                && error.downcast_ref::<ChatRejected>().is_some()
            {
                return denied_join_result(&ChannelId::Numeric(invite.channel), self.wire_limits);
            }
            return Err(error);
        }
        ensure!(live_session(state, session), "chat selection revoked");
        if let Some(invite) = invite {
            if invite.needs_grant && invite.temporary {
                let channel = numeric(&ChannelId::Numeric(invite.channel), &snapshot.channels)
                    .context("temporary invite channel ended")?;
                state.temporary.insert(invite.channel, channel.clone());
            }
            state.invites.remove(&session);
            if invite.needs_grant {
                invalidate_invites_for_channel(state, invite.channel);
            }
        }
        state.next_sequence = next_sequence;
        for (id, sequence, members) in changes {
            let channel = state
                .channels
                .entry(id.clone())
                .or_insert_with(|| LiveChannel {
                    sequence: 0,
                    members: BTreeSet::new(),
                    history: VecDeque::with_capacity(self.limits.history_per_channel),
                    feed: self.delivery.feed(),
                });
            channel.sequence = sequence;
            channel.members = members;
            state
                .sessions
                .get_mut(&session)
                .expect("validated")
                .channels
                .insert(id);
        }
        if let Some(publication) = publication {
            publication.commit();
        }
        // The joiner joins each feed just before its own join (which it is sent),
        // then everything later waits behind this reply's member lists.
        let joiner = state.sessions[&session].recipient.clone();
        for (id, event) in fed_joins {
            if let Some(feed) = state.channels.get(&id).and_then(|c| c.feed.clone()) {
                feed.subscribe(&joiner)?;
                feed.append(&event)?;
            }
        }
        for id in listed {
            if let Some(feed) = state.channels.get(&id).and_then(|c| c.feed.clone()) {
                let hold = feed.hold(session)?;
                state.holds.push(hold);
            }
        }
        state.deferred_rows.extend(deferred);
        Ok(graph)
    }
    fn leave(
        &self,
        state: &mut State,
        session: u64,
        ids: &[ChannelId],
        announce: &BTreeSet<ChannelId>,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<Graph> {
        let who = state
            .sessions
            .get(&session)
            .context("missing chat lease")?
            .actor
            .clone();
        let mut changes = Vec::new();
        let mut batch = Vec::new();
        let mut fed_leaves = Vec::new();
        for id in ids.iter().cloned().collect::<BTreeSet<_>>() {
            if let Some(channel) = state.channels.get(&id)
                && channel.members.contains(&session)
            {
                let mut members = channel.members.clone();
                members.remove(&session);
                let sequence = state
                    .next_sequence
                    .checked_add(changes.len() as u64 + 1)
                    .context("chat sequence exhausted")?;
                let fed = channel.feed.clone();
                if announce.contains(&id) {
                    let event =
                        self.event(&id, sequence, members.len(), "LeaveChannel", &who, None)?;
                    if let Some(feed) = &fed {
                        fed_leaves.push((Arc::clone(feed), Some(self.delivery.prepare_feed_event(&event)?)));
                    } else {
                        for member in &members {
                            batch.push(ChatDeliveryItem {
                                recipient: state.sessions[member].recipient.clone(),
                                event: Arc::clone(&event),
                            });
                        }
                    }
                } else if let Some(feed) = &fed {
                    fed_leaves.push((Arc::clone(feed), None));
                }
                changes.push((id, sequence, members));
            }
        }
        let publication = self.reserve(batch)?;
        commit()?;
        ensure!(live_session(state, session), "chat selection revoked");
        for (id, sequence, members) in changes {
            state.next_sequence = sequence;
            if let Some(c) = state.channels.get_mut(&id) {
                c.sequence = sequence;
                c.members = members;
            }
            state
                .sessions
                .get_mut(&session)
                .expect("validated")
                .channels
                .remove(&id);
        }
        // The leaver's membership ends before its own leave, which it is not sent.
        for (feed, event) in fed_leaves {
            feed.unsubscribe(session);
            if let Some(event) = event {
                feed.append(&event)?;
            }
        }
        state.channels.retain(|_, c| !c.members.is_empty());
        prune_temporary(state);
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }
    fn send(
        &self,
        state: &mut State,
        session: u64,
        id: &ChannelId,
        text: &str,
        snapshot: &ChatSnapshot,
    ) -> Result<Graph> {
        ensure!(
            numeric(id, &snapshot.channels).is_none_or(|channel| !channel.mailing_list),
            "mailing channels do not accept live chat messages"
        );
        let participant = state
            .sessions
            .get_mut(&session)
            .context("missing chat lease")?;
        if !(participant.channels.contains(id) && allowed(id, snapshot, &participant.actor, 2)) {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        ensure!(
            !text.is_empty()
                && text.len() <= self.limits.message_utf16_units * 4
                && text.encode_utf16().count() <= self.limits.message_utf16_units,
            "chat message size policy"
        );
        let now = Instant::now();
        let tokens = (participant.tokens
            + now.duration_since(participant.last).as_secs_f64() * self.limits.messages_per_second)
            .min(f64::from(self.limits.rate_burst));
        if tokens < 1.0 {
            return Err(ChatRejected(PublicError::Busy).into());
        }
        let who = participant.actor.clone();
        let channel = state
            .channels
            .get(id)
            .context("missing joined chat channel")?;
        let sequence = state
            .next_sequence
            .checked_add(1)
            .context("chat sequence exhausted")?;
        let members = channel
            .members
            .iter()
            .filter(|member| live_session(state, **member))
            .copied()
            .collect::<Vec<_>>();
        let event = self.event(id, sequence, members.len(), "SendMessage", &who, Some(text))?;
        let publication: Option<Box<dyn ChatPublication>> = match &channel.feed {
            Some(feed) => Some(Box::new(FeedAppend {
                feed: Arc::clone(feed),
                event: self.delivery.prepare_feed_event(&event)?,
            })),
            None => {
                let batch = members
                    .iter()
                    .map(|member| ChatDeliveryItem {
                        recipient: state.sessions[member].recipient.clone(),
                        event: Arc::clone(&event),
                    })
                    .collect();
                self.reserve(batch)?
            }
        };
        ensure!(live_session(state, session), "chat selection revoked");
        let participant = state.sessions.get_mut(&session).expect("validated");
        participant.tokens = tokens - 1.0;
        participant.last = now;
        let channel = state.channels.get_mut(id).expect("validated");
        channel.sequence = sequence;
        state.next_sequence = sequence;
        if self.limits.history_per_channel > 0 {
            if channel.history.len() == self.limits.history_per_channel {
                channel.history.pop_front();
            }
            channel.history.push_back(event);
        }
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }

    fn set_motd(
        &self,
        state: &mut State,
        session: u64,
        id: &ChannelId,
        text: &str,
        snapshot: &ChatSnapshot,
    ) -> Result<Graph> {
        ensure!(
            text.len() <= 16000 && text.chars().count() <= 4000 && !text.contains('\0'),
            "invalid channel MOTD"
        );
        let participant = state.sessions.get(&session).context("missing chat lease")?;
        let who = participant.actor.clone();
        let administrator = who.roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
        const CORP_ROLE_CHAT_MANAGER: u64 = 36_028_797_018_963_968;
        if !(participant.channels.contains(id) && allowed(id, snapshot, &who, 1)) {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        let expected = match id {
            ChannelId::Scoped(scope, scope_id) => {
                if !(administrator
                    || (*scope == ChannelScope::Corporation
                        && who.corporation_roles & CORP_ROLE_CHAT_MANAGER != 0))
                {
                    return Err(ChatRejected(PublicError::PermissionDenied).into());
                }
                snapshot
                    .scoped_motds
                    .get(&(scope.name().to_owned(), *scope_id))
                    .map_or("", String::as_str)
            }
            ChannelId::Numeric(_) => {
                let channel = numeric(id, &snapshot.channels).context("unknown named channel")?;
                if channel.mailing_list || channel.temporary || !allowed(id, snapshot, &who, 7) {
                    return Err(ChatRejected(PublicError::PermissionDenied).into());
                }
                channel.motd.as_str()
            }
        };
        if expected == text {
            return Ok(wire::empty());
        }
        let channel = state
            .channels
            .get(id)
            .context("missing joined chat channel")?;
        let sequence = state
            .next_sequence
            .checked_add(1)
            .context("chat sequence exhausted")?;
        let recipients = channel
            .members
            .iter()
            .filter(|member| live_session(state, **member))
            .copied()
            .collect::<Vec<_>>();
        let event = self.event(
            id,
            sequence,
            recipients.len(),
            "SetChannelMOTD",
            &who,
            Some(text),
        )?;
        let batch = recipients
            .iter()
            .map(|member| ChatDeliveryItem {
                recipient: state.sessions[member].recipient.clone(),
                event: Arc::clone(&event),
            })
            .collect();
        let publication = self.reserve(batch)?;
        ensure!(live_session(state, session), "chat selection revoked");
        match id {
            ChannelId::Scoped(scope, scope_id) => {
                let changed = self.storage.set_scoped_chat_motd(ScopedChatMotd {
                    account_id: snapshot.profile.account_id,
                    character_id: snapshot.profile.character_id,
                    expected_context_revision: snapshot.profile.context_revision,
                    scope: scope.name().to_owned(),
                    scope_id: *scope_id,
                    motd: text.to_owned(),
                    administrator,
                })?;
                ensure!(changed, "channel MOTD changed outside ordered authority");
            }
            ChannelId::Numeric(channel_id) => {
                let current = numeric(id, &snapshot.channels).expect("validated named channel");
                self.storage.patch_named_chat_channel(NamedChatPatch {
                    account_id: snapshot.profile.account_id,
                    character_id: snapshot.profile.character_id,
                    expected_context: snapshot.profile.context_revision,
                    channel_id: *channel_id,
                    expected_name: current.display_name.clone(),
                    expected_motd: expected.to_owned(),
                    name: None,
                    motd: Some(text.to_owned()),
                    administrator,
                })?;
            }
        }
        let channel = state.channels.get_mut(id).expect("validated");
        channel.sequence = sequence;
        state.next_sequence = sequence;
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }

    fn destroy_named(
        &self,
        state: &mut State,
        session: u64,
        id: &ChannelId,
        snapshot: &ChatSnapshot,
    ) -> Result<Graph> {
        let ChannelId::Numeric(channel_id) = id else {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        };
        let channel = numeric(id, &snapshot.channels).context("unknown named channel")?;
        if channel.mailing_list {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        let participant = state.sessions.get(&session).context("missing chat lease")?;
        let who = participant.actor.clone();
        let administrator = who.roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
        if !(administrator || who.character == channel.owner_id) {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        let sequence = state
            .next_sequence
            .checked_add(1)
            .context("chat sequence exhausted")?;
        let recipients = state
            .channels
            .get(id)
            .map(|channel| {
                channel
                    .members
                    .iter()
                    .filter(|member| live_session(state, **member))
                    .copied()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let event = self.event(id, sequence, recipients.len(), "DestroyChannel", &who, None)?;
        let batch = recipients
            .iter()
            .map(|member| ChatDeliveryItem {
                recipient: state.sessions[member].recipient.clone(),
                event: Arc::clone(&event),
            })
            .collect();
        let publication = self.reserve(batch)?;
        ensure!(live_session(state, session), "chat selection revoked");
        if channel.temporary {
            state.temporary.remove(channel_id);
        } else {
            self.storage.destroy_named_chat_channel(
                snapshot.profile.account_id,
                snapshot.profile.character_id,
                snapshot.profile.context_revision,
                *channel_id,
                channel.owner_id,
                administrator,
            )?;
        }
        if let Some(removed) = state.channels.remove(id) {
            for member in removed.members {
                if let Some(participant) = state.sessions.get_mut(&member) {
                    participant.channels.remove(id);
                }
            }
        }
        state.next_sequence = sequence;
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }

    fn configure_named(
        &self,
        state: &mut State,
        session: u64,
        id: &ChannelId,
        name: Option<String>,
        motd: Option<String>,
        snapshot: &ChatSnapshot,
    ) -> Result<Graph> {
        let ChannelId::Numeric(channel_id) = id else {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        };
        let channel = numeric(id, &snapshot.channels).context("unknown named chat")?;
        let participant = state.sessions.get(&session).context("missing chat lease")?;
        let who = participant.actor.clone();
        let administrator = who.roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
        if channel.mailing_list
            || channel.temporary
            || !participant.channels.contains(id)
            || !allowed(id, snapshot, &who, 7)
        {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        let name = name
            .filter(|value| value != &channel.display_name)
            .map(|value| -> Result<_> { Ok((named_key(&value)?, value)) })
            .transpose()?;
        if let Some((key, _)) = &name
            && snapshot
                .channels
                .iter()
                .any(|c| c.id != *channel_id && c.name_key.as_ref() == Some(key))
        {
            return Err(ChatRejected(PublicError::BadRequest).into());
        }
        let motd = motd.filter(|value| value != &channel.motd);
        if name.is_none() && motd.is_none() {
            return Ok(wire::empty());
        }
        let members = state
            .channels
            .get(id)
            .context("missing joined chat channel")?
            .members
            .iter()
            .filter(|member| live_session(state, **member))
            .copied()
            .collect::<Vec<_>>();
        let mut sequence = state.next_sequence;
        let mut batch = Vec::new();
        for (method, text) in [
            ("RenameChannel", name.as_ref().map(|(_, v)| v.as_str())),
            ("SetChannelMOTD", motd.as_deref()),
        ] {
            if let Some(text) = text {
                sequence = sequence.checked_add(1).context("chat sequence exhausted")?;
                let event = self.event(id, sequence, members.len(), method, &who, Some(text))?;
                for member in &members {
                    batch.push(ChatDeliveryItem {
                        recipient: state.sessions[member].recipient.clone(),
                        event: Arc::clone(&event),
                    });
                }
            }
        }
        let publication = self.reserve(batch)?;
        ensure!(live_session(state, session), "chat selection revoked");
        self.storage.patch_named_chat_channel(NamedChatPatch {
            account_id: snapshot.profile.account_id,
            character_id: snapshot.profile.character_id,
            expected_context: snapshot.profile.context_revision,
            channel_id: *channel_id,
            expected_name: channel.display_name.clone(),
            expected_motd: channel.motd.clone(),
            name: name.map(|(key, value)| (value, key)),
            motd,
            administrator,
        })?;
        state.next_sequence = sequence;
        state.channels.get_mut(id).expect("validated").sequence = sequence;
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }
    fn access_named(
        &self,
        state: &mut State,
        session: u64,
        request: AccessRequest,
        snapshot: &ChatSnapshot,
    ) -> Result<Graph> {
        let AccessRequest {
            id,
            accessor,
            mode,
            until,
            reason,
        } = request;
        let id = &id;
        let ChannelId::Numeric(channel_id) = id else {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        };
        let channel = numeric(id, &snapshot.channels).context("unknown named chat")?;
        let participant = state.sessions.get(&session).context("missing chat lease")?;
        let who = participant.actor.clone();
        let administrator = who.roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
        if channel.mailing_list
            || !participant.channels.contains(id)
            || !allowed(id, snapshot, &who, 7)
            || accessor == Some(channel.owner_id)
        {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        if let Some(accessor) = accessor
            && !self.storage.known_chat_accessor(
                snapshot.profile.account_id,
                snapshot.profile.character_id,
                snapshot.profile.context_revision,
                accessor,
            )?
        {
            return Err(ChatRejected(PublicError::Unavailable).into());
        }
        let expected = channel
            .acl
            .iter()
            .find(|entry| entry.accessor == accessor)
            .cloned();
        // A temporary override must restore an existing explicit rule after
        // expiry. That lifecycle is not yet backed by a durable timer/outbox;
        // reject it rather than silently discard the old authority.
        if mode != -1 && until.is_some() && expected.is_some() {
            return Err(ChatRejected(PublicError::Unavailable).into());
        }
        if !administrator
            && who.character != channel.owner_id
            && (mode == 7 || expected.as_ref().is_some_and(|entry| entry.mode >= 7))
        {
            return Err(ChatRejected(PublicError::PermissionDenied).into());
        }
        if mode == -1 && expected.is_none() {
            return Ok(wire::empty());
        }
        let original = if until.is_some() {
            expected.as_ref().map_or(-1, |entry| entry.mode)
        } else {
            mode
        };
        let replacement = (mode != -1).then(|| ChatAcl {
            accessor,
            mode,
            until_filetime: until,
            original_mode: original,
            reason: reason.clone(),
            admin: snapshot.profile.name.clone(),
        });
        let mut revised = channel.clone();
        revised.acl.retain(|entry| entry.accessor != accessor);
        if let Some(entry) = &replacement {
            revised.acl.push(entry.clone());
        }
        let members = state
            .channels
            .get(id)
            .context("missing joined chat channel")?
            .members
            .iter()
            .filter(|member| live_session(state, **member))
            .copied()
            .collect::<Vec<_>>();
        let removed = members
            .iter()
            .copied()
            .filter(|member| !numeric_allowed(&revised, &state.sessions[member].actor, 1))
            .collect::<Vec<_>>();
        let mut sequence = state.next_sequence;
        let mut batch = Vec::new();
        // The target client removes a kicked member and displays the reason
        // only on KickUser. Emit those real removals before AccessControl so
        // every recipient still has the member in its roster when processing
        // the event. Reserve the complete batch before changing authority.
        for (index, removed_session) in removed.iter().enumerate() {
            sequence = sequence.checked_add(1).context("chat sequence exhausted")?;
            let target = state.sessions[removed_session].actor.character;
            let arguments = wire::event_args(
                id,
                members.len().saturating_sub(index + 1),
                "KickUser",
                &who,
                vec![
                    wire::number(target),
                    wire::optional(until),
                    Value::Unicode(reason.clone()),
                ],
                self.wire_limits,
            )?;
            let event = Arc::new(ChatEvent {
                channel: id.clone(),
                sequence,
                arguments: Arc::new(arguments),
            });
            for member in &members {
                batch.push(ChatDeliveryItem {
                    recipient: state.sessions[member].recipient.clone(),
                    event: Arc::clone(&event),
                });
            }
        }
        sequence = sequence.checked_add(1).context("chat sequence exhausted")?;
        let arguments = wire::event_args(
            id,
            members.len(),
            "AccessControl",
            &who,
            vec![
                wire::optional(accessor),
                Value::Int(i64::from(mode)),
                wire::optional(until),
                Value::Int(i64::from(original)),
                Value::Unicode(reason),
                Value::Unicode(snapshot.profile.name.clone()),
            ],
            self.wire_limits,
        )?;
        let event = Arc::new(ChatEvent {
            channel: id.clone(),
            sequence,
            arguments: Arc::new(arguments),
        });
        batch.extend(members.iter().map(|member| ChatDeliveryItem {
            recipient: state.sessions[member].recipient.clone(),
            event: Arc::clone(&event),
        }));
        let publication = self.reserve(batch)?;
        ensure!(live_session(state, session), "chat selection revoked");
        if channel.temporary {
            state.temporary.insert(*channel_id, revised);
        } else {
            self.storage.change_named_chat_acl(NamedChatAclChange {
                account_id: snapshot.profile.account_id,
                character_id: snapshot.profile.character_id,
                expected_context: snapshot.profile.context_revision,
                channel_id: *channel_id,
                accessor,
                expected,
                replacement,
                administrator,
            })?;
        }
        // Even an administrator writing the same values invalidates permits
        // observed before that operation; they must not overwrite its intent.
        invalidate_invites_for_channel(state, *channel_id);
        if let Some(live) = state.channels.get_mut(id) {
            live.sequence = sequence;
            for member in &removed {
                live.members.remove(member);
            }
        }
        for member in removed {
            if let Some(participant) = state.sessions.get_mut(&member) {
                participant.channels.remove(id);
            }
        }
        state
            .channels
            .retain(|_, channel| !channel.members.is_empty());
        prune_temporary(state);
        state.next_sequence = sequence;
        if let Some(publication) = publication {
            publication.commit();
        }
        Ok(wire::empty())
    }
}
fn invalidate_invites_for_channel(state: &mut State, channel_id: u64) {
    state.invites.retain(|_, weak| {
        let Some(invite) = weak.upgrade() else {
            return false;
        };
        if invite.channel == channel_id {
            let _ = invite.phase.compare_exchange(
                INVITE_PENDING,
                INVITE_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        true
    });
}
fn same_recipient(a: &ChatRecipient, b: &ChatRecipient) -> bool {
    a.session_id == b.session_id
        && a.client_id == b.client_id
        && a.character_id == b.character_id
        && a.lease.ptr_eq(&b.lease)
}
fn live_session(state: &State, session: u64) -> bool {
    state
        .sessions
        .get(&session)
        .and_then(|p| p.recipient.lease.upgrade())
        .is_some_and(|marker| marker.is_live())
}
fn actor(snapshot: &ChatSnapshot, roles: u64) -> Actor {
    Actor {
        character: snapshot.profile.character_id,
        corporation: snapshot.profile.corporation_id,
        alliance: snapshot.alliance_id,
        war_faction: snapshot.war_faction_id,
        corporation_roles: snapshot.corporation_roles,
        roles,
    }
}
fn merge_temporary(state: &State, session: u64, snapshot: &mut ChatSnapshot) {
    let participant = state.sessions.get(&session);
    snapshot
        .channels
        .extend(state.temporary.values().cloned().map(|mut channel| {
            channel.known =
                participant.is_some_and(|p| p.channels.contains(&ChannelId::Numeric(channel.id)));
            channel.subscribed = false;
            channel
        }));
}
fn prune_temporary(state: &mut State) {
    let live = &state.channels;
    state
        .temporary
        .retain(|id, _| live.contains_key(&ChannelId::Numeric(*id)));
}
fn numeric<'a>(id: &ChannelId, channels: &'a [ChatChannel]) -> Option<&'a ChatChannel> {
    if let ChannelId::Numeric(id) = id {
        channels.iter().find(|c| c.id == *id)
    } else {
        None
    }
}
fn allowed(id: &ChannelId, snapshot: &ChatSnapshot, actor: &Actor, minimum: i32) -> bool {
    match id {
        ChannelId::Scoped(scope, id) => match scope {
            ChannelScope::Global => *id == 0,
            ChannelScope::Corporation => *id == actor.corporation,
            ChannelScope::Alliance => actor.alliance == Some(*id),
            ChannelScope::Militia => actor.war_faction == Some(*id),
            ChannelScope::Local => *id == snapshot.profile.solar_system_id,
            ChannelScope::Constellation => *id == snapshot.profile.constellation_id,
            ChannelScope::Region => *id == snapshot.profile.region_id,
        },
        ChannelId::Numeric(_) => {
            let Some(channel) = numeric(id, &snapshot.channels) else {
                return false;
            };
            numeric_allowed(channel, actor, minimum)
        }
    }
}
fn numeric_allowed(channel: &ChatChannel, actor: &Actor, minimum: i32) -> bool {
    if actor.roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0
        || (!channel.mailing_list && channel.owner_id == actor.character)
    {
        return true;
    }
    let Ok(now) = crucysian_domain::clock::filetime_now() else {
        return false;
    };
    let mut public = -1;
    let mut group = None;
    for acl in &channel.acl {
        if acl.until_filetime.is_some_and(|n| n > 0 && n < now) {
            continue;
        }
        match acl.accessor {
            Some(id) if id == actor.character => return acl.mode >= minimum,
            Some(id) if id == actor.corporation || Some(id) == actor.alliance => {
                group = Some(group.map_or(acl.mode, |n: i32| n.min(acl.mode)))
            }
            None => public = acl.mode,
            _ => {}
        }
    }
    group.unwrap_or(public) >= minimum
}

enum Command {
    Join(Vec<ChannelId>),
    JoinSingle(ChannelId),
    CreateNamed {
        name: String,
        name_key: Vec<u8>,
        join_existing: bool,
        create: bool,
        temporary: bool,
    },
    Catalog,
    Members(ChannelId),
    Send(ChannelId, String),
    Leave(Vec<ChannelId>, BTreeSet<ChannelId>, bool),
    LeaveSingle(ChannelId, bool),
    DestroyNamed(ChannelId),
    ForgetNamed(ChannelId),
    ConfigureNamed(ChannelId, Option<String>, Option<String>),
    Access(AccessRequest),
    SetMotd(ChannelId, String),
    Invite(InviteRequest),
}
struct InviteRequest {
    target: u64,
    id: ChannelId,
    add_allowed: bool,
    approved_cost: Option<u64>,
}
struct AccessRequest {
    id: ChannelId,
    accessor: Option<u64>,
    mode: i32,
    until: Option<u64>,
    reason: String,
}
fn scoped_relocation_channel(id: &ChannelId) -> bool {
    matches!(
        id,
        ChannelId::Scoped(
            ChannelScope::Local | ChannelScope::Constellation | ChannelScope::Region,
            _
        )
    )
}
pub(crate) fn context_transition_affected(
    selected: &CharacterStateSnapshot,
    target: ChatContextScopes,
) -> BTreeSet<ChannelId> {
    [
        (
            ChannelScope::Local,
            selected.solar_system_id,
            target.solar_system_id,
        ),
        (
            ChannelScope::Constellation,
            selected.constellation_id,
            target.constellation_id,
        ),
        (ChannelScope::Region, selected.region_id, target.region_id),
    ]
    .into_iter()
    .filter_map(|(scope, old, new)| (old != new).then_some(ChannelId::Scoped(scope, old)))
    .collect()
}
fn context_profile_matches(
    old: &CharacterStateSnapshot,
    target: ChatContextScopes,
    profile: &CharacterStateSnapshot,
) -> bool {
    profile.account_id == old.account_id
        && profile.character_id == old.character_id
        && profile.name == old.name
        && profile.corporation_id == old.corporation_id
        && profile.solar_system_id == target.solar_system_id
        && profile.constellation_id == target.constellation_id
        && profile.region_id == target.region_id
        && old.context_revision.checked_add(1) == Some(profile.context_revision)
        && profile.data_revision > old.data_revision
}
fn command_channels(command: &Command) -> Vec<ChannelId> {
    match command {
        Command::Join(ids) | Command::Leave(ids, _, _) => ids.clone(),
        Command::JoinSingle(id)
        | Command::Members(id)
        | Command::Send(id, _)
        | Command::LeaveSingle(id, _)
        | Command::DestroyNamed(id)
        | Command::ForgetNamed(id)
        | Command::ConfigureNamed(id, _, _)
        | Command::SetMotd(id, _) => vec![id.clone()],
        Command::Access(request) => vec![request.id.clone()],
        _ => vec![],
    }
}
fn acquire_scope_reads(
    state: &mut State,
    command: &Command,
    limit: usize,
) -> Result<ScopeReadHold> {
    let touched = command_channels(command)
        .into_iter()
        .filter(scoped_relocation_channel)
        .collect::<BTreeSet<_>>();
    if touched
        .iter()
        .any(|id| state.scoped_relocations.contains_key(id))
    {
        return Err(ChatRejected(PublicError::Busy).into());
    }
    let reads = if matches!(
        command,
        Command::Join(_) | Command::JoinSingle(_) | Command::Members(_)
    ) {
        touched
    } else {
        BTreeSet::new()
    };
    let live = &state.channels;
    let pending = &state.scoped_relocations;
    state.scoped_reads.retain(|id, counter| {
        counter.load(Ordering::Acquire) != 0 || live.contains_key(id) || pending.contains_key(id)
    });
    let missing = reads
        .iter()
        .filter(|id| !state.scoped_reads.contains_key(*id))
        .count();
    if state
        .scoped_reads
        .len()
        .checked_add(missing)
        .is_none_or(|count| count > limit)
    {
        return Err(ChatRejected(PublicError::Busy).into());
    }
    let mut hold = Vec::with_capacity(reads.len());
    for id in reads {
        let counter = Arc::clone(
            state
                .scoped_reads
                .entry(id)
                .or_insert_with(|| Arc::new(AtomicUsize::new(0))),
        );
        counter.fetch_add(1, Ordering::AcqRel);
        hold.push(counter);
    }
    Ok(ScopeReadHold(hold))
}

fn named_key(name: &str) -> Result<Vec<u8>> {
    ensure!(
        !name.is_empty() && name == name.trim() && !name.chars().any(char::is_control),
        "invalid named channel name"
    );
    let units = name.encode_utf16().collect::<Vec<_>>();
    ensure!(
        !units.is_empty() && units.len() <= 60,
        "named channel name size"
    );
    python27_name_key(name)
}

/// Target `util.CaseFold`, without channel-specific validation. Callers must
/// apply any whitespace or hierarchy normalization required by their UI.
pub(crate) fn python27_name_key(name: &str) -> Result<Vec<u8>> {
    let units = name.encode_utf16().collect::<Vec<_>>();
    ensure!(units.len() <= 1024, "normalized name budget");
    // The client's own fold (shared with GPS). Store the complete folded
    // units, not a lossy hash or SQLite NOCASE result.
    let mut key = Vec::with_capacity(units.len() * 2);
    for unit in units {
        key.extend_from_slice(&crucysian_domain::text::fold_unit(unit).to_le_bytes());
    }
    Ok(key)
}

fn named_status(code: i64, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let status = wire::push(&mut g, Value::Int(code));
    let none = wire::push(&mut g, Value::None);
    g.root = wire::push(&mut g, Value::Tuple(vec![status, none, none]));
    encode_legacy(&g, limits)?;
    Ok(g)
}

/// Build the member rows a join left for after the chat lock.
fn fill_member_rows(
    mut graph: Graph,
    deferred: Vec<(usize, Vec<Actor>)>,
    limits: Limits,
) -> Result<Graph> {
    if deferred.is_empty() {
        return Ok(graph);
    }
    for (placeholder, actors) in deferred {
        let rows = wire::members(&mut graph, &actors, limits)?;
        graph.nodes[placeholder] = graph.nodes[rows].clone();
    }
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn direct_join_result(mut graph: Graph) -> Graph {
    let Value::List(rows) = &graph.nodes[graph.root] else {
        unreachable!("join list")
    };
    let Value::Tuple(row) = &graph.nodes[rows[0]] else {
        unreachable!("join row")
    };
    graph.root = if matches!(graph.nodes[row[1]], Value::Bool(true)) {
        row[2]
    } else {
        wire::push(&mut graph, Value::None)
    };
    graph
}
fn denied_join_row(graph: &mut Graph, id: &ChannelId) -> usize {
    let channel = wire::channel(graph, id);
    let ok = wire::push(graph, Value::Bool(false));
    let message = wire::push(graph, Value::Bytes(b"CustomError".to_vec()));
    let key = wire::push(graph, Value::Bytes(b"error".to_vec()));
    let description = wire::push(
        graph,
        Value::Unicode("Channel is unavailable or access was denied.".into()),
    );
    let details = wire::push(graph, Value::Dict(vec![(key, description)]));
    let failure = wire::push(graph, Value::Tuple(vec![message, details]));
    wire::push(graph, Value::Tuple(vec![channel, ok, failure]))
}
fn denied_join_result(id: &ChannelId, limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let row = denied_join_row(&mut graph, id);
    graph.root = wire::push(&mut graph, Value::List(vec![row]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
impl ChatAuthority {
    fn fail_cleanup(&self) {
        if !self.cleanup_failed.swap(true, Ordering::AcqRel) {
            self.delivery.authority_failed();
        }
    }
    fn parse_channel(&self, g: &Graph, id: usize) -> Result<ChannelId> {
        let value = g.nodes.get(id).context("missing chat channel")?;
        if let Value::Int(_) | Value::Long(_) = value {
            let number = crate::bulk_service::integer(value)?;
            ensure!(
                (1..=i64::from(i32::MAX)).contains(&number),
                "invalid numeric chat channel"
            );
            return Ok(ChannelId::Numeric(number as u64));
        }
        let Value::Tuple(items) = value else {
            bail!("invalid chat channel identity")
        };
        ensure!(items.len() == 1, "unsupported composite chat channel");
        let Some(Value::Tuple(pair)) = g.nodes.get(items[0]) else {
            bail!("invalid chat channel pair")
        };
        ensure!(pair.len() == 2, "invalid chat channel pair");
        let tag = match g.nodes.get(pair[0]) {
            Some(Value::Unicode(s)) => s.as_bytes(),
            _ => resolve_bytes(g, pair[0], &self.strings)?,
        };
        let scope = wire::scope(tag).context("unsupported chat channel scope")?;
        let value = crate::bulk_service::integer(
            g.nodes.get(pair[1]).context("missing chat channel value")?,
        )?;
        ensure!(
            value >= 0 && (value > 0 || scope == ChannelScope::Global),
            "invalid scoped chat channel"
        );
        Ok(ChannelId::Scoped(scope, value as u64))
    }
    fn parse(&self, request: &ServiceRequest, roles: u64) -> Result<Command> {
        let g = request.graph();
        let name = match g.nodes.get(request.method()) {
            Some(Value::Unicode(v)) => v.as_bytes(),
            _ => resolve_bytes(g, request.method(), &self.strings)?,
        };
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("invalid chat arguments")
        };
        if name != b"Configure"
            && name != b"JoinChannel"
            && name != b"CreateChannel"
            && name != b"Invite"
            && let Some(kwargs) = request.kwargs()
        {
            ensure!(
                matches!(g.nodes.get(kwargs),Some(Value::Dict(v))if v.is_empty()),
                "chat keyword arguments unsupported"
            );
        }
        let text = |node: usize| -> Result<String> {
            let result = crate::wire::client_text(g, node, &self.strings)?;
            ensure!(
                result.len() <= 16000 && result.chars().count() <= 4000 && !result.contains('\0'),
                "invalid chat text size"
            );
            Ok(result)
        };
        let sequence = |node: usize| -> Result<&[usize]> {
            match g.nodes.get(node) {
                Some(Value::List(v) | Value::Tuple(v))
                    if v.len() <= self.limits.channels_per_session =>
                {
                    Ok(v)
                }
                _ => bail!("chat channel list budget"),
            }
        };
        let role = |node: usize| -> Result<()> {
            let value =
                crate::bulk_service::integer(g.nodes.get(node).context("missing chat role")?)?;
            ensure!(
                value >= 0 && value as u64 == roles,
                "forged chat role argument"
            );
            Ok(())
        };
        match name {
            b"JoinChannels" => {
                ensure!(args.len() == 2, "JoinChannels arity");
                role(args[1])?;
                Ok(Command::Join(
                    sequence(args[0])?
                        .iter()
                        .map(|n| self.parse_channel(g, *n))
                        .collect::<Result<_>>()?,
                ))
            }
            b"JoinChannel" => {
                ensure!(args.len() == 1, "JoinChannel arity");
                if let Some(kwargs) = request.kwargs() {
                    let Some(Value::Dict(entries)) = g.nodes.get(kwargs) else {
                        bail!("invalid JoinChannel keywords")
                    };
                    ensure!(entries.len() <= 1, "unsupported JoinChannel keywords");
                    for (key, value) in entries {
                        let key = match g.nodes.get(*key) {
                            Some(Value::Unicode(s)) => s.as_bytes(),
                            _ => resolve_bytes(g, *key, &self.strings)?,
                        };
                        ensure!(key == b"password", "unsupported JoinChannel keyword");
                        if !matches!(g.nodes.get(*value), Some(Value::None)) {
                            let password = text(*value)?;
                            ensure!(password.encode_utf16().count() <= 50, "chat password size");
                        }
                    }
                }
                Ok(Command::JoinSingle(self.parse_channel(g, args[0])?))
            }
            b"CreateChannel" => {
                ensure!(args.len() == 1, "CreateChannel arity");
                let display = text(args[0])?;
                let admin = roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
                ensure!(
                    display.bytes().filter(|byte| *byte == b'\\').count() <= usize::from(admin),
                    "named channel separator policy"
                );
                let name_key = named_key(&display)?;
                let mut join_existing = false;
                let mut create = true;
                let mut temporary = false;
                let mut seen = BTreeSet::new();
                if let Some(kwargs) = request.kwargs() {
                    let Some(Value::Dict(entries)) = g.nodes.get(kwargs) else {
                        bail!("invalid CreateChannel keywords")
                    };
                    ensure!(entries.len() <= 5, "too many CreateChannel keywords");
                    for (key, value) in entries {
                        let key = match g.nodes.get(*key) {
                            Some(Value::Unicode(s)) => s.as_bytes(),
                            _ => resolve_bytes(g, *key, &self.strings)?,
                        };
                        ensure!(seen.insert(key.to_vec()), "duplicate CreateChannel keyword");
                        match key {
                            b"joinExisting" => join_existing = boolean(g, *value)?,
                            b"create" => create = boolean(g, *value)?,
                            b"noCallThrottling" => {
                                // Client-side remote-call scheduling hint, not
                                // a channel property or authority change.
                                let _ = boolean(g, *value)?;
                            }
                            b"temporary" => temporary = boolean(g, *value)?,
                            b"memberless" => {
                                if boolean(g, *value)? {
                                    return Err(ChatRejected(PublicError::Unavailable).into());
                                }
                            }
                            _ => bail!("unsupported CreateChannel keyword"),
                        }
                    }
                }
                ensure!(
                    create != join_existing && (!temporary || (create && !join_existing)),
                    "unsupported named channel create/join combination"
                );
                Ok(Command::CreateNamed {
                    name: display,
                    name_key,
                    join_existing,
                    create,
                    temporary,
                })
            }
            b"GetChannels" => {
                ensure!(args.is_empty(), "GetChannels arity");
                Ok(Command::Catalog)
            }
            b"SetChannelMOTD" => {
                ensure!(args.len() == 2, "SetChannelMOTD arity");
                Ok(Command::SetMotd(
                    self.parse_channel(g, args[0])?,
                    text(args[1])?,
                ))
            }
            b"Configure" => {
                ensure!(args.len() == 1, "Configure arity");
                let kwargs = request.kwargs().context("Configure requires fields")?;
                let Some(Value::Dict(entries)) = g.nodes.get(kwargs) else {
                    bail!("invalid Configure keywords")
                };
                ensure!(
                    !entries.is_empty() && entries.len() <= 2,
                    "unsupported Configure fields"
                );
                let mut name = None;
                let mut motd = None;
                for (key, value) in entries {
                    let key = match g.nodes.get(*key) {
                        Some(Value::Unicode(s)) => s.as_bytes(),
                        _ => resolve_bytes(g, *key, &self.strings)?,
                    };
                    match key {
                        b"displayName" if name.is_none() => {
                            let value = text(*value)?;
                            named_key(&value)?;
                            let admin =
                                roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
                            ensure!(
                                value.bytes().filter(|byte| *byte == b'\\').count()
                                    <= usize::from(admin),
                                "named channel separator policy"
                            );
                            name = Some(value);
                        }
                        b"motd" if motd.is_none() => motd = Some(text(*value)?),
                        _ => bail!("unsupported or duplicate Configure field"),
                    }
                }
                let channel = self.parse_channel(g, args[0])?;
                if name.is_none() {
                    Ok(Command::SetMotd(channel, motd.expect("nonempty fields")))
                } else {
                    Ok(Command::ConfigureNamed(channel, name, motd))
                }
            }
            b"RenameChannel" => {
                ensure!(args.len() == 2, "RenameChannel arity");
                let name = text(args[1])?;
                named_key(&name)?;
                let admin = roles & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits()) != 0;
                ensure!(
                    name.bytes().filter(|byte| *byte == b'\\').count() <= usize::from(admin),
                    "named channel separator policy"
                );
                Ok(Command::ConfigureNamed(
                    self.parse_channel(g, args[0])?,
                    Some(name),
                    None,
                ))
            }
            b"AccessControl" => {
                ensure!((3..=5).contains(&args.len()), "AccessControl arity");
                let accessor = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    None
                } else {
                    let n = crate::bulk_service::integer(
                        g.nodes.get(args[1]).context("missing accessor")?,
                    )?;
                    ensure!(
                        (1..=i64::from(i32::MAX)).contains(&n),
                        "invalid ACL accessor"
                    );
                    Some(n as u64)
                };
                let mode = crate::bulk_service::integer(
                    g.nodes.get(args[2]).context("missing ACL mode")?,
                )?;
                ensure!(
                    [-2, -1, 1, 2, 3, 7].contains(&mode) && !(accessor.is_none() && mode == 7),
                    "unsupported ACL mode"
                );
                let until = if args.len() < 4 || matches!(g.nodes.get(args[3]), Some(Value::None)) {
                    None
                } else {
                    let n = crate::bulk_service::integer(
                        g.nodes.get(args[3]).context("missing ACL expiry")?,
                    )?;
                    ensure!(n >= 0, "invalid ACL expiry");
                    (n > 0).then_some(n as u64)
                };
                let reason = if args.len() < 5 {
                    String::new()
                } else {
                    text(args[4])?
                };
                ensure!(reason.encode_utf16().count() <= 255, "ACL reason too long");
                Ok(Command::Access(AccessRequest {
                    id: self.parse_channel(g, args[0])?,
                    accessor,
                    mode: mode as i32,
                    until,
                    reason,
                }))
            }
            b"Invite" => {
                ensure!(args.len() == 4, "Invite arity");
                let target = crate::bulk_service::integer(
                    g.nodes.get(args[0]).context("missing invite target")?,
                )?;
                ensure!(
                    (1..=i64::from(i32::MAX)).contains(&target),
                    "invalid invite target"
                );
                let _label = text(args[2])?;
                let mut approved_cost = None;
                if let Some(kwargs) = request.kwargs() {
                    let Some(Value::Dict(entries)) = g.nodes.get(kwargs) else {
                        bail!("invalid Invite keywords")
                    };
                    ensure!(entries.len() <= 1, "invalid Invite keywords");
                    for (key, value) in entries {
                        let key = match g.nodes.get(*key) {
                            Some(Value::Unicode(v)) => v.as_bytes(),
                            _ => resolve_bytes(g, *key, &self.strings)?,
                        };
                        ensure!(key == b"approvedCost", "unknown Invite keyword");
                        let cost = crate::bulk_service::integer(
                            g.nodes.get(*value).context("missing approved cost")?,
                        )?;
                        ensure!(cost >= 0, "invalid approved cost");
                        approved_cost = Some(cost as u64);
                    }
                }
                Ok(Command::Invite(InviteRequest {
                    target: target as u64,
                    id: self.parse_channel(g, args[1])?,
                    add_allowed: boolean(g, args[3])?,
                    approved_cost,
                }))
            }
            b"GetMembers" => {
                ensure!(args.len() == 1, "GetMembers arity");
                Ok(Command::Members(self.parse_channel(g, args[0])?))
            }
            b"SendMessage" => {
                ensure!(args.len() == 2, "SendMessage arity");
                let text = crate::wire::client_text(g, args[1], &self.strings)?;
                Ok(Command::Send(self.parse_channel(g, args[0])?, text))
            }
            b"LeaveChannels" => {
                ensure!(args.len() == 3, "LeaveChannels arity");
                role(args[2])?;
                let unsubscribe = boolean(g, args[1])?;
                let mut ids = Vec::new();
                let mut announce = BTreeSet::new();
                for node in sequence(args[0])? {
                    let Some(Value::Tuple(pair)) = g.nodes.get(*node) else {
                        bail!("invalid leave entry")
                    };
                    ensure!(pair.len() == 2, "invalid leave entry");
                    let id = self.parse_channel(g, pair[0])?;
                    if boolean(g, pair[1])? {
                        announce.insert(id.clone());
                    }
                    ids.push(id);
                }
                Ok(Command::Leave(ids, announce, unsubscribe))
            }
            b"LeaveChannel" => {
                ensure!(args.len() == 2, "LeaveChannel arity");
                Ok(Command::LeaveSingle(
                    self.parse_channel(g, args[0])?,
                    boolean(g, args[1])?,
                ))
            }
            b"DestroyChannel" => {
                ensure!(args.len() == 1, "DestroyChannel arity");
                Ok(Command::DestroyNamed(self.parse_channel(g, args[0])?))
            }
            b"ForgetChannel" => {
                ensure!(args.len() == 1, "ForgetChannel arity");
                Ok(Command::ForgetNamed(self.parse_channel(g, args[0])?))
            }
            _ => bail!("unsupported LSC operation"),
        }
    }
    /// Shared old-context/new-context membership transition. Invoke on the
    /// bounded worker, never an async socket writer. The supplied commit closure
    /// must call `ChatTransitionAdmission::prepare` from its own SQLite
    /// transaction callback before committing, and must not call back into chat.
    pub(crate) fn with_context_transition<P, G, F, H>(
        self: &Arc<Self>,
        context: ChatContextTransition,
        target: ChatContextScopes,
        barrier: &crate::outbound::SelectedTransition,
        commit: F,
        post_commit: H,
    ) -> Result<(P, G)>
    where
        P: crucysian_storage::docked_ship_transitions::BoardingPublication,
        F: FnOnce(ChatTransitionAdmission) -> Result<(ChatTransitionPublication<P>, G)>,
        H: FnOnce(&mut P, &mut G) -> Result<()>,
    {
        ensure!(
            target.solar_system_id > 0 && target.constellation_id > 0 && target.region_id > 0,
            "invalid destination scopes"
        );
        let old = Arc::clone(&context.selected);
        let affected = context_transition_affected(&old, target);
        let (token, moves, admission) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow!("chat authority unavailable"))?;
            let participant = state
                .sessions
                .get(&context.session_id)
                .context("chat lease not attached")?;
            ensure!(
                participant.recipient.client_id == context.client_id
                    && participant.actor.roles == context.roles
                    && participant.actor.character == old.character_id
                    && participant.selected.account_id == old.account_id
                    && participant.selected.character_id == old.character_id
                    && participant.selected.corporation_id == old.corporation_id
                    && participant.selected.station_id == old.station_id
                    && participant.selected.solar_system_id == old.solar_system_id
                    && participant.selected.constellation_id == old.constellation_id
                    && participant.selected.region_id == old.region_id
                    && participant.selected.context_revision <= old.context_revision
                    && participant
                        .recipient
                        .lease
                        .upgrade()
                        .is_some_and(|marker| marker.is_live()),
                "chat selected context changed"
            );
            let moving = participant.recipient.clone();
            let who = participant.actor.clone();
            let joined = participant.channels.clone();
            barrier
                .verify_relocation(&moving, old.context_revision, &affected)
                .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
            if state.moving.contains_key(&context.session_id) {
                return Err(crucysian_storage::Error::PublicationBusy.into());
            }
            let pairs = [
                (
                    ChannelScope::Local,
                    old.solar_system_id,
                    target.solar_system_id,
                ),
                (
                    ChannelScope::Constellation,
                    old.constellation_id,
                    target.constellation_id,
                ),
                (ChannelScope::Region, old.region_id, target.region_id),
            ];
            let mut locks = BTreeSet::new();
            let mut moves = Vec::new();
            let mut departure = Vec::new();
            let mut arrival = Vec::new();
            let mut sequence = state.next_sequence;
            for (scope, before, after) in pairs {
                let old_id = ChannelId::Scoped(scope, before);
                if before == after || !joined.contains(&old_id) {
                    continue;
                }
                let new_id = ChannelId::Scoped(scope, after);
                ensure!(
                    !joined.contains(&new_id),
                    "destination scope already joined"
                );
                locks.insert(old_id.clone());
                locks.insert(new_id.clone());
                let old_channel = state
                    .channels
                    .get(&old_id)
                    .context("old scoped channel missing")?;
                ensure!(
                    old_channel.members.contains(&context.session_id),
                    "old scoped membership changed"
                );
                let old_members = old_channel
                    .members
                    .iter()
                    .filter(|member| {
                        **member != context.session_id && live_session(&state, **member)
                    })
                    .copied()
                    .collect::<Vec<_>>();
                let new_members = state
                    .channels
                    .get(&new_id)
                    .map_or_else(Vec::new, |channel| {
                        channel
                            .members
                            .iter()
                            .filter(|member| live_session(&state, **member))
                            .copied()
                            .collect::<Vec<_>>()
                    });
                sequence = sequence.checked_add(1).context("chat sequence exhausted")?;
                let old_sequence = sequence;
                let old_event = self.event(
                    &old_id,
                    old_sequence,
                    old_members.len(),
                    "LeaveChannel",
                    &who,
                    None,
                )?;
                departure.extend(old_members.iter().map(|member| ChatDeliveryItem {
                    recipient: state.sessions[member].recipient.clone(),
                    event: Arc::clone(&old_event),
                }));
                sequence = sequence.checked_add(1).context("chat sequence exhausted")?;
                let new_sequence = sequence;
                let new_event = self.event(
                    &new_id,
                    new_sequence,
                    new_members.len() + 1,
                    "JoinChannel",
                    &who,
                    None,
                )?;
                arrival.extend(new_members.iter().map(|member| ChatDeliveryItem {
                    recipient: state.sessions[member].recipient.clone(),
                    event: Arc::clone(&new_event),
                }));
                moves.push(ScopeMove {
                    old: old_id,
                    new: new_id,
                    old_sequence,
                    new_sequence,
                });
            }
            if locks.iter().any(|id| {
                state.scoped_relocations.contains_key(id)
                    || state
                        .scoped_reads
                        .get(id)
                        .is_some_and(|count| count.load(Ordering::Acquire) != 0)
            }) {
                return Err(crucysian_storage::Error::PublicationBusy.into());
            }
            let new_channels = moves
                .iter()
                .filter(|item| !state.channels.contains_key(&item.new))
                .count();
            let emptied = moves
                .iter()
                .filter(|item| {
                    state
                        .channels
                        .get(&item.old)
                        .is_some_and(|channel| channel.members.len() == 1)
                })
                .count();
            if state.channels.len() + new_channels > self.limits.channels + emptied {
                return Err(crucysian_storage::Error::PublicationBusy.into());
            }
            let map_relocation_busy = |error: anyhow::Error| {
                if error.downcast_ref::<ChatRelocationBusy>().is_some() {
                    anyhow::Error::new(crucysian_storage::Error::PublicationBusy)
                } else {
                    error
                }
            };
            let departure = self
                .reserve_mode(departure, true)
                .map_err(map_relocation_busy)?;
            let arrival = self
                .reserve_mode(arrival, true)
                .map_err(map_relocation_busy)?;
            barrier
                .verify_relocation(&moving, old.context_revision, &affected)
                .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
            let token = Arc::new(RelocationToken {
                phase: AtomicU8::new(RELOCATION_PREPARED),
                completion: Mutex::new(false),
                changed: std::sync::Condvar::new(),
                moving,
            });
            for id in locks {
                state.scoped_relocations.insert(id, Arc::clone(&token));
            }
            state.moving.insert(context.session_id, Arc::clone(&token));
            // Sequence IDs are reserved now; aborted transitions may leave gaps.
            state.next_sequence = sequence;
            let admission = ChatTransitionAdmission {
                token: Arc::clone(&token),
                selected: old,
                target,
                departure,
                arrival,
            };
            (token, moves, admission)
        };
        let mut guard = PendingRelocationGuard {
            authority: self,
            token: Arc::clone(&token),
            active: true,
        };
        let (mut publication, mut other) = commit(admission)?;
        ensure!(
            publication.committed
                && Arc::ptr_eq(&publication.token, &token)
                && token.phase.load(Ordering::Acquire) == RELOCATION_CLAIMED,
            "chat transition did not commit its admission"
        );
        // Install the same committed presence projection before releasing
        // scoped chat reads. This callback must not perform SQL or call chat.
        post_commit(&mut publication.inner, &mut other)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("chat authority unavailable"))?;
        ensure!(
            state
                .moving
                .get(&context.session_id)
                .is_some_and(|current| Arc::ptr_eq(current, &token)),
            "chat transition marker changed"
        );
        let marked = barrier.mark_relocation_committed().is_ok();
        let live = marked && live_session(&state, context.session_id);
        let mover = state
            .sessions
            .get(&context.session_id)
            .map(|participant| participant.recipient.clone());
        for item in &moves {
            if let Some(channel) = state.channels.get_mut(&item.old) {
                channel.members.remove(&context.session_id);
                channel.sequence = item.old_sequence;
                // Its old channel's feed ends at its sealed transition.
                if let Some(feed) = &channel.feed {
                    feed.unsubscribe(context.session_id);
                }
            }
            if live {
                let channel =
                    state
                        .channels
                        .entry(item.new.clone())
                        .or_insert_with(|| LiveChannel {
                            sequence: 0,
                            members: BTreeSet::new(),
                            history: VecDeque::with_capacity(self.limits.history_per_channel),
                            feed: self.delivery.feed(),
                        });
                channel.members.insert(context.session_id);
                channel.sequence = item.new_sequence;
                // The new one's starts now, held until its session change.
                if let (Some(feed), Some(mover)) = (&channel.feed, &mover) {
                    feed.subscribe(mover)?;
                }
            }
            if let Some(participant) = state.sessions.get_mut(&context.session_id) {
                participant.channels.remove(&item.old);
                if live {
                    participant.channels.insert(item.new.clone());
                }
            }
        }
        if let Some(participant) = state.sessions.get_mut(&context.session_id) {
            participant.selected = Arc::clone(&publication.selected);
        }
        state
            .channels
            .retain(|_, channel| !channel.members.is_empty());
        prune_temporary(&mut state);
        state
            .scoped_relocations
            .retain(|_, value| !Arc::ptr_eq(value, &token));
        state.moving.remove(&context.session_id);
        if let Some(departure) = publication.departure.take() {
            departure.commit();
        }
        if live {
            if let Some(arrival) = publication.arrival.take() {
                arrival.commit();
            }
        }
        guard.active = false;
        token.finish();
        drop(state);
        if !live {
            return Err(anyhow!("selected session ended after chat transition"));
        }
        Ok((publication.inner, other))
    }
    async fn invite(
        self: &Arc<Self>,
        session: &LoginSession,
        selected: Arc<CharacterStateSnapshot>,
        request: InviteRequest,
    ) -> Result<Arc<Graph>> {
        use crate::outbound::client_calls::{ClientMethod, Response};
        let hub = self
            .client_calls
            .get()
            .cloned()
            .ok_or(ChatRejected(PublicError::Unavailable))?;
        if !self.invites_enabled.load(Ordering::Acquire)
            || request.approved_cost.is_some_and(|n| n != 0)
        {
            return Err(ChatRejected(PublicError::Unavailable).into());
        }
        let ChannelId::Numeric(channel_id) = request.id else {
            return Err(ChatRejected(PublicError::Unavailable).into());
        };
        if request.target == selected.character_id {
            return Ok(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Bool(false)],
            }));
        }
        let authority = Arc::clone(self);
        let expected = Arc::clone(&selected);
        let session_id = session.session_id();
        let client_id = session.client_id();
        let roles = session.roles().bits();
        let target = request.target;
        let add_allowed = request.add_allowed;
        let (args, grant_access, invited) = self
            .work
            .submit(move || {
                let (profile, _guard) = authority
                    .storage
                    .reserve_character_publication(expected.account_id, expected.character_id)?;
                ensure!(
                    same_inventory_context(&expected, &profile),
                    "invite context changed"
                );
                let mut state = authority
                    .state
                    .lock()
                    .map_err(|_| anyhow!("chat authority unavailable"))?;
                let mut snapshot = authority.storage.chat_snapshot_docked(
                    expected.account_id,
                    expected.character_id,
                    expected.context_revision,
                    vec![],
                )?;
                merge_temporary(&state, session_id, &mut snapshot);
                authority.participant(
                    &mut state, session_id, client_id, roles, &expected, &snapshot,
                )?;
                let id = ChannelId::Numeric(channel_id);
                if !state.sessions[&session_id].channels.contains(&id) {
                    return Err(ChatRejected(PublicError::PermissionDenied).into());
                }
                let recipient = state
                    .sessions
                    .values()
                    .find(|p| {
                        p.actor.character == target
                            && p.recipient
                                .lease
                                .upgrade()
                                .is_some_and(|lease| lease.is_live())
                    })
                    .ok_or(ChatRejected(PublicError::Unavailable))?;
                let temporary =
                    numeric(&id, &snapshot.channels).is_some_and(|channel| channel.temporary);
                let grant_access = add_allowed || temporary;
                if !allowed(&id, &snapshot, &recipient.actor, 1) && !grant_access {
                    return Err(ChatRejected(PublicError::PermissionDenied).into());
                }
                if grant_access && !allowed(&id, &snapshot, &state.sessions[&session_id].actor, 7) {
                    return Err(ChatRejected(PublicError::PermissionDenied).into());
                }
                let policy = authority
                    .storage
                    .chat_invite_policy(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        target,
                    )
                    .map_err(|_| ChatRejected(PublicError::Unavailable))?;
                match policy.access {
                    crucysian_storage::contact_bookmarks::ContactAccess::Blocked => {
                        return Err(ChatRejected(PublicError::PermissionDenied).into());
                    }
                    crucysian_storage::contact_bookmarks::ContactAccess::Contact => {}
                    crucysian_storage::contact_bookmarks::ContactAccess::Unknown
                        if policy.cost == Some(0) => {}
                    crucysian_storage::contact_bookmarks::ContactAccess::Unknown => {
                        return Err(ChatRejected(PublicError::Unavailable).into());
                    }
                }
                let mut graph = Graph {
                    root: 0,
                    nodes: vec![],
                };
                let character = wire::push(&mut graph, Value::Int(expected.character_id as i64));
                let name = wire::push(&mut graph, Value::Unicode(expected.name.clone()));
                let gender = wire::push(&mut graph, Value::Int(i64::from(expected.gender_id)));
                let channel = wire::push(&mut graph, Value::Int(channel_id as i64));
                let uberdude = wire::push(&mut graph, Value::Int(0));
                graph.root = wire::push(
                    &mut graph,
                    Value::Tuple(vec![character, name, gender, channel, uberdude]),
                );
                Ok((graph, grant_access, recipient.recipient.clone()))
            })?
            .await??;
        // Reserve the recipient's actual queue slot before any ACL change.
        // The call remains hidden until the transaction and its event commit.
        let (ticket, publication) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            hub.prepare_client_call(
                target,
                ClientMethod::ChatInvite,
                args,
                Some(channel_id),
                &self.work,
            ),
        )
        .await
        .map_err(|_| ChatRejected(PublicError::Unavailable))?
        .map_err(|_| ChatRejected(PublicError::Unavailable))?;
        if !ticket.matches_recipient(&invited) {
            return Err(ChatRejected(PublicError::Unavailable).into());
        }
        let (ticket, _invite_lease) = {
            let authority = Arc::clone(self);
            let expected = Arc::clone(&selected);
            let grant_recipient = invited.clone();
            self.work
                .submit(move || {
                    let (profile, _guard) = authority.storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &profile),
                        "invite context changed"
                    );
                    let mut state = authority
                        .state
                        .lock()
                        .map_err(|_| anyhow!("chat authority unavailable"))?;
                    let mut snapshot = authority.storage.chat_snapshot_docked(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        vec![],
                    )?;
                    merge_temporary(&state, session_id, &mut snapshot);
                    authority.participant(
                        &mut state, session_id, client_id, roles, &expected, &snapshot,
                    )?;
                    let id = ChannelId::Numeric(channel_id);
                    let recipient = state
                        .sessions
                        .values()
                        .find(|p| {
                            same_recipient(&p.recipient, &grant_recipient)
                                && p.actor.character == target
                                && p.recipient
                                    .lease
                                    .upgrade()
                                    .is_some_and(|lease| lease.is_live())
                        })
                        .ok_or(ChatRejected(PublicError::Unavailable))?;
                    let already_allowed = allowed(&id, &snapshot, &recipient.actor, 1);
                    let recipient = recipient.recipient.clone();
                    let issuer = state
                        .sessions
                        .get(&session_id)
                        .context("invite issuer ended")?;
                    if !issuer.channels.contains(&id)
                        || (grant_access && !allowed(&id, &snapshot, &issuer.actor, 7))
                        || (!already_allowed && !grant_access)
                    {
                        return Err(ChatRejected(PublicError::PermissionDenied).into());
                    }
                    state.invites.retain(|_, weak| weak.strong_count() > 0);
                    if state.invites.contains_key(&recipient.session_id) {
                        return Err(ChatRejected(PublicError::Busy).into());
                    }
                    let channel =
                        numeric(&id, &snapshot.channels).context("invite channel disappeared")?;
                    let issuer = state
                        .sessions
                        .get(&session_id)
                        .context("invite issuer ended")?;
                    let permit = Arc::new(InviteGrant {
                        phase: Arc::new(AtomicU8::new(INVITE_PENDING)),
                        issuer: issuer.recipient.clone(),
                        target: recipient.clone(),
                        selected: Arc::clone(&expected),
                        actor: issuer.actor.clone(),
                        channel: channel_id,
                        expected_acl: channel.acl.clone(),
                        temporary: channel.temporary,
                        needs_grant: !already_allowed,
                    });
                    state
                        .invites
                        .insert(recipient.session_id, Arc::downgrade(&permit));
                    publication.commit();
                    Ok((ticket, InviteGrantLease(permit)))
                })?
                .await??
        };
        let caller = session.outbound_identity();
        let response = tokio::select! {
            biased;
            _ = hub.wait_session_closed(caller) => return Err(ChatRejected(PublicError::Unavailable).into()),
            result = ticket.wait(std::time::Duration::from_secs(110)) => result.map_err(|_| ChatRejected(PublicError::Unavailable))?,
        };
        let still_selected = session
            .selected_character()?
            .is_some_and(|current| Arc::ptr_eq(&current, &selected));
        if !still_selected {
            return Err(ChatRejected(PublicError::Unavailable).into());
        }
        let accepted = match response {
            Response::Value(graph) => matches!(graph.nodes.get(graph.root), Some(Value::None)),
            Response::RemoteError => return Err(ChatRejected(PublicError::Unavailable).into()),
        };
        let accepted = if accepted {
            let authority = Arc::clone(self);
            self.work
                .submit(move || -> Result<bool> {
                    let state = authority
                        .state
                        .lock()
                        .map_err(|_| anyhow!("chat authority unavailable"))?;
                    Ok(state
                        .sessions
                        .get(&invited.session_id)
                        .is_some_and(|participant| {
                            same_recipient(&participant.recipient, &invited)
                                && live_session(&state, invited.session_id)
                                && state
                                    .channels
                                    .get(&ChannelId::Numeric(channel_id))
                                    .is_some_and(|channel| {
                                        channel.members.contains(&invited.session_id)
                                    })
                        }))
                })?
                .await??
        } else {
            false
        };
        Ok(Arc::new(Graph {
            root: 0,
            nodes: vec![Value::Bool(accepted)],
        }))
    }
    async fn handle(
        self: &Arc<Self>,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ChatReply> {
        ensure!(
            session.uses_storage(&self.storage),
            "chat session authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("chat requires selected character")?;
        let command = self
            .parse(request, session.roles().bits())
            .map_err(|error| {
                if error.downcast_ref::<ChatRejected>().is_some() {
                    error
                } else {
                    ChatRejected(PublicError::BadRequest).into()
                }
            })?;
        let command = match command {
            Command::Invite(request) => {
                return Ok(ChatReply {
                    graph: self.invite(session, selected, request).await?,
                    reads: ScopeReadHold(vec![]),
                    feeds: Vec::new(),
                });
            }
            command => command,
        };
        let mut changes = match &command {
            Command::Join(ids) => ids
                .iter()
                .filter_map(|id| {
                    if let ChannelId::Numeric(id) = id {
                        Some((*id, true))
                    } else {
                        None
                    }
                })
                .collect(),
            Command::JoinSingle(ChannelId::Numeric(id)) => vec![(*id, true)],
            Command::Leave(ids, _, true) => ids
                .iter()
                .filter_map(|id| {
                    if let ChannelId::Numeric(id) = id {
                        Some((*id, false))
                    } else {
                        None
                    }
                })
                .collect(),
            Command::LeaveSingle(ChannelId::Numeric(id), true) => vec![(*id, false)],
            _ => vec![],
        };
        let authority = Arc::clone(self);
        let session_id = session.session_id();
        let client_id = session.client_id();
        let roles = session.roles().bits();
        self.work
            .submit(move || {
                // Keep the caller's persisted context unchanged until the
                // ordered membership/event publication has committed.
                let (fenced, _guard) = authority
                    .storage
                    .reserve_character_publication(selected.account_id, selected.character_id)?;
                ensure!(
                    same_inventory_context(&selected, &fenced),
                    "chat selected context changed"
                );
                let mut state = authority
                    .state
                    .lock()
                    .map_err(|_| anyhow!("chat authority unavailable"))?;
                state.defer_rows = true;
                state.deferred_rows.clear();
                let mut snapshot = authority.storage.chat_snapshot_docked(
                    selected.account_id,
                    selected.character_id,
                    selected.context_revision,
                    vec![],
                )?;
                merge_temporary(&state, session_id, &mut snapshot);
                // Temporary subscriptions are live roster state, never rows in
                // the durable named-channel subscription table.
                changes.retain(|(id, _)| !state.temporary.contains_key(id));
                // A stock client may send a direct leave after its local
                // channel was already removed. It is an idempotent release.
                if matches!(command, Command::LeaveSingle(_, _)) {
                    changes.retain(|(id, _)| snapshot.channels.iter().any(|c| c.id == *id));
                }
                authority.participant(
                    &mut state, session_id, client_id, roles, &selected, &snapshot,
                )?;
                // A stock ChatInvite calls JoinChannel before returning its
                // callback. A live permit authorizes only this selected lease;
                // no durable ACL exists until that nested join commits.
                let invite_channel = match &command {
                    Command::JoinSingle(ChannelId::Numeric(id)) => Some(*id),
                    Command::Join(ids) => match ids.as_slice() {
                        [ChannelId::Numeric(id)] => Some(*id),
                        _ => None,
                    },
                    _ => None,
                };
                let candidate = if let Some(channel_id) = invite_channel {
                    state
                        .invites
                        .get(&session_id)
                        .and_then(Weak::upgrade)
                        .filter(|permit| permit.channel == channel_id)
                } else {
                    None
                };
                let invite = if let Some(permit) = candidate {
                    let channel_id = permit.channel;
                    if !(permit.phase.load(Ordering::Acquire) == INVITE_PENDING
                        && same_recipient(&permit.target, &state.sessions[&session_id].recipient)
                        && state
                            .sessions
                            .get(&permit.issuer.session_id)
                            .is_some_and(|p| {
                                same_recipient(&p.recipient, &permit.issuer)
                                    && live_session(&state, permit.issuer.session_id)
                                    && same_inventory_context(&permit.selected, &p.selected)
                                    && p.channels.contains(&ChannelId::Numeric(channel_id))
                                    && (!permit.needs_grant
                                        || allowed(
                                            &ChannelId::Numeric(channel_id),
                                            &snapshot,
                                            &p.actor,
                                            7,
                                        ))
                            })
                        && numeric(&ChannelId::Numeric(channel_id), &snapshot.channels)
                            .is_some_and(|c| {
                                c.acl == permit.expected_acl && c.temporary == permit.temporary
                            })
                        && (permit.needs_grant
                            || allowed(
                                &ChannelId::Numeric(channel_id),
                                &snapshot,
                                &state.sessions[&session_id].actor,
                                1,
                            )))
                    {
                        let denied = denied_join_result(
                            &ChannelId::Numeric(channel_id),
                            authority.wire_limits,
                        )?;
                        let graph = if matches!(&command, Command::JoinSingle(_)) {
                            direct_join_result(denied)
                        } else {
                            denied
                        };
                        return Ok(ChatReply {
                            graph: Arc::new(graph),
                            reads: ScopeReadHold(vec![]),
                            feeds: Vec::new(),
                        });
                    }
                    Some(permit)
                } else {
                    None
                };
                if let Some(permit) = invite.as_ref().filter(|p| p.needs_grant) {
                    let channel = snapshot
                        .channels
                        .iter_mut()
                        .find(|c| c.id == permit.channel)
                        .context("invite channel ended")?;
                    channel
                        .acl
                        .retain(|entry| entry.accessor != Some(selected.character_id));
                    channel.acl.push(ChatAcl {
                        accessor: Some(selected.character_id),
                        mode: 3,
                        until_filetime: None,
                        original_mode: 3,
                        reason: String::new(),
                        admin: permit.selected.name.clone(),
                    });
                }
                let reads = acquire_scope_reads(&mut state, &command, authority.limits.channels)?;
                if matches!(command, Command::Join(_) | Command::JoinSingle(_)) {
                    let who = &state.sessions[&session_id].actor;
                    changes.retain(|(id, _)| allowed(&ChannelId::Numeric(*id), &snapshot, who, 1));
                }
                // Project the proposed subscriptions into the response only. The durable
                // write runs after the complete operation has passed validation and wire
                // preparation, while the lease and membership ordering lock is held.
                for (id, subscribed) in &changes {
                    if let Some(channel) = snapshot.channels.iter_mut().find(|c| c.id == *id) {
                        channel.subscribed = *subscribed;
                    }
                }
                let commit = || -> Result<()> {
                    let grant = invite
                        .as_ref()
                        .filter(|p| p.needs_grant && !p.temporary)
                        .map(|permit| {
                            let phase = Arc::clone(&permit.phase);
                            let issuer = permit.issuer.lease.clone();
                            let target = permit.target.lease.clone();
                            crucysian_storage::chat::NamedChatInviteGrant {
                                inviter_account: permit.selected.account_id,
                                inviter_character: permit.selected.character_id,
                                inviter_context: permit.selected.context_revision,
                                administrator: permit.actor.roles
                                    & (ROLE_CHTADMINISTRATOR.bits() | ROLE_GMH.bits())
                                    != 0,
                                channel_id: permit.channel,
                                expected_acl: permit.expected_acl.clone(),
                                replacement: ChatAcl {
                                    accessor: Some(selected.character_id),
                                    mode: 3,
                                    until_filetime: None,
                                    original_mode: 3,
                                    reason: String::new(),
                                    admin: permit.selected.name.clone(),
                                },
                                claim: Box::new(move || {
                                    issuer.upgrade().is_some_and(|m| m.is_live())
                                        && target.upgrade().is_some_and(|m| m.is_live())
                                        && phase
                                            .compare_exchange(
                                                INVITE_PENDING,
                                                INVITE_CLAIMED,
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                            )
                                            .is_ok()
                                }),
                            }
                        });
                    let access = invite
                        .as_ref()
                        .filter(|p| !p.needs_grant || p.temporary)
                        .map(|permit| {
                            let issuer = permit.issuer.lease.clone();
                            let target = permit.target.lease.clone();
                            let phase = Arc::clone(&permit.phase);
                            crucysian_storage::chat::ChatInviteClaim {
                                target_account: selected.account_id,
                                target_character: selected.character_id,
                                target_context: selected.context_revision,
                                inviter_account: permit.selected.account_id,
                                inviter_character: permit.selected.character_id,
                                inviter_context: permit.selected.context_revision,
                                claim: Box::new(move || {
                                    issuer.upgrade().is_some_and(|m| m.is_live())
                                        && target.upgrade().is_some_and(|m| m.is_live())
                                        && phase
                                            .compare_exchange(
                                                INVITE_PENDING,
                                                INVITE_CLAIMED,
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                            )
                                            .is_ok()
                                }),
                            }
                        });
                    if !changes.is_empty() || grant.is_some() || access.is_some() {
                        let result = authority.storage.chat_snapshot_with_permit(
                            selected.account_id,
                            selected.character_id,
                            selected.context_revision,
                            changes,
                            grant,
                            access,
                        );
                        match result {
                            Err(
                                crucysian_storage::Error::Conflict(_)
                                | crucysian_storage::Error::NotFound
                                | crucysian_storage::Error::IncompleteCharacterProfile,
                            ) if invite.is_some() => {
                                return Err(ChatRejected(PublicError::Unavailable).into());
                            }
                            result => {
                                result?;
                            }
                        }
                    }
                    Ok(())
                };
                let graph = match command {
                    Command::Join(ids) => authority.join_with_invite(
                        &mut state,
                        session_id,
                        &ids,
                        &snapshot,
                        invite.as_deref(),
                        commit,
                    )?,
                    Command::JoinSingle(id) => direct_join_result(authority.join_with_invite(
                        &mut state,
                        session_id,
                        &[id],
                        &snapshot,
                        invite.as_deref(),
                        commit,
                    )?),
                    Command::CreateNamed {
                        name,
                        name_key,
                        join_existing,
                        create,
                        temporary,
                    } => {
                        let found = (!temporary)
                            .then(|| {
                                snapshot
                                    .channels
                                    .iter()
                                    .find(|c| c.name_key.as_ref() == Some(&name_key))
                                    .map(|c| c.id)
                            })
                            .flatten();
                        match (found, join_existing, create) {
                            (Some(_), false, true) => named_status(-6, authority.wire_limits)?,
                            (None, true, false) => named_status(-3, authority.wire_limits)?,
                            (Some(id), true, false) => {
                                let channel = snapshot
                                    .channels
                                    .iter_mut()
                                    .find(|c| c.id == id)
                                    .expect("found channel");
                                channel.subscribed = true;
                                let commit = || -> Result<()> {
                                    authority.storage.chat_snapshot_docked(
                                        selected.account_id,
                                        selected.character_id,
                                        selected.context_revision,
                                        vec![(id, true)],
                                    )?;
                                    Ok(())
                                };
                                direct_join_result(authority.join(
                                    &mut state,
                                    session_id,
                                    &[ChannelId::Numeric(id)],
                                    &snapshot,
                                    commit,
                                )?)
                            }
                            (None, false, true) => {
                                let id = authority.storage.next_named_chat_channel()?;
                                let created = crucysian_domain::clock::filetime_now()?;
                                let owner = selected.character_id;
                                let channel = ChatChannel {
                                    id,
                                    owner_id: owner,
                                    display_name: name.clone(),
                                    personal: false,
                                    mailing_list: false,
                                    temporary,
                                    motd: String::new(),
                                    name_key: (!temporary).then(|| name_key.clone()),
                                    known: true,
                                    subscribed: !temporary,
                                    acl: vec![
                                        ChatAcl {
                                            accessor: Some(owner),
                                            mode: 15,
                                            until_filetime: None,
                                            original_mode: 15,
                                            reason: String::new(),
                                            admin: String::new(),
                                        },
                                        ChatAcl {
                                            accessor: None,
                                            mode: if temporary { -2 } else { 3 },
                                            until_filetime: None,
                                            original_mode: if temporary { -2 } else { 3 },
                                            reason: String::new(),
                                            admin: String::new(),
                                        },
                                    ],
                                };
                                snapshot.channels.push(channel.clone());
                                let commit = || -> Result<()> {
                                    if temporary {
                                        authority.storage.allocate_temporary_chat_channel(
                                            selected.account_id,
                                            owner,
                                            selected.context_revision,
                                            id,
                                        )?;
                                    } else {
                                        authority.storage.create_named_chat_channel(
                                            NamedChatCreate {
                                                account_id: selected.account_id,
                                                character_id: owner,
                                                expected_context: selected.context_revision,
                                                expected_id: id,
                                                name,
                                                name_key,
                                                created,
                                            },
                                        )?;
                                    }
                                    Ok(())
                                };
                                let result = direct_join_result(authority.join(
                                    &mut state,
                                    session_id,
                                    &[ChannelId::Numeric(id)],
                                    &snapshot,
                                    commit,
                                )?);
                                if temporary {
                                    state.temporary.insert(id, channel);
                                }
                                result
                            }
                            _ => unreachable!("validated create/join mode"),
                        }
                    }
                    Command::Catalog => {
                        let visible = snapshot
                            .channels
                            .iter()
                            .filter(|channel| channel.known)
                            .cloned()
                            .collect::<Vec<_>>();
                        let member_counts = visible
                            .iter()
                            .map(|channel| {
                                state.channels.get(&ChannelId::Numeric(channel.id)).map_or(
                                    0,
                                    |live| {
                                        live.members
                                            .iter()
                                            .filter(|member| live_session(&state, **member))
                                            .count()
                                    },
                                )
                            })
                            .collect::<Vec<_>>();
                        wire::catalog(&visible, &member_counts, authority.wire_limits)?
                    }
                    Command::Members(id) => {
                        ensure!(
                            state.sessions[&session_id].channels.contains(&id)
                                && allowed(&id, &snapshot, &state.sessions[&session_id].actor, 1),
                            "chat roster access denied"
                        );
                        let channel = state.channels.get(&id).context("chat channel absent")?;
                        let actors = channel
                            .members
                            .iter()
                            .filter(|member| live_session(&state, **member))
                            .map(|member| state.sessions[member].actor.clone())
                            .collect::<Vec<_>>();
                        let mut g = Graph {
                            root: 0,
                            nodes: vec![],
                        };
                        g.root = wire::members(&mut g, &actors, authority.wire_limits)?;
                        encode_legacy(&g, authority.wire_limits)?;
                        g
                    }
                    Command::Send(id, text) => {
                        authority.send(&mut state, session_id, &id, &text, &snapshot)?
                    }
                    Command::SetMotd(id, text) => {
                        authority.set_motd(&mut state, session_id, &id, &text, &snapshot)?
                    }
                    Command::Leave(ids, announce, _) => {
                        authority.leave(&mut state, session_id, &ids, &announce, commit)?
                    }
                    Command::LeaveSingle(id, _) => {
                        let announce = BTreeSet::from([id.clone()]);
                        authority.leave(&mut state, session_id, &[id], &announce, commit)?
                    }
                    Command::DestroyNamed(id) => {
                        authority.destroy_named(&mut state, session_id, &id, &snapshot)?
                    }
                    Command::ForgetNamed(id) => {
                        let ChannelId::Numeric(channel_id) = id else {
                            return Err(ChatRejected(PublicError::PermissionDenied).into());
                        };
                        let channel = numeric(&ChannelId::Numeric(channel_id), &snapshot.channels)
                            .ok_or(ChatRejected(PublicError::Unavailable))?;
                        if channel.mailing_list
                            || channel.temporary
                            || channel.owner_id == selected.character_id
                            || state.sessions[&session_id]
                                .channels
                                .contains(&ChannelId::Numeric(channel_id))
                        {
                            return Err(ChatRejected(PublicError::PermissionDenied).into());
                        }
                        authority.storage.forget_named_chat_channel(
                            selected.account_id,
                            selected.character_id,
                            selected.context_revision,
                            channel_id,
                        )?;
                        wire::empty()
                    }
                    Command::ConfigureNamed(id, name, motd) => authority
                        .configure_named(&mut state, session_id, &id, name, motd, &snapshot)?,
                    Command::Access(request) => {
                        authority.access_named(&mut state, session_id, request, &snapshot)?
                    }
                    Command::Invite(_) => unreachable!("invite handled before worker dispatch"),
                };
                // Member rows are built with the chat lock released.
                let feeds = std::mem::take(&mut state.holds);
                let deferred = std::mem::take(&mut state.deferred_rows);
                state.defer_rows = false;
                drop(state);
                let graph = fill_member_rows(graph, deferred, authority.wire_limits)?;
                Ok(ChatReply {
                    graph: Arc::new(graph),
                    reads,
                    feeds,
                })
            })?
            .await?
    }
}
fn boolean(g: &Graph, id: usize) -> Result<bool> {
    match g.nodes.get(id) {
        Some(Value::Bool(v)) => Ok(*v),
        Some(Value::Int(0)) => Ok(false),
        Some(Value::Int(1)) => Ok(true),
        _ => bail!("invalid chat boolean"),
    }
}
impl ServiceHandler for ChatService {
    fn permits_reentrant_requests(&self, method: &str) -> bool {
        method == "Invite"
    }
    fn deadline_override(&self, method: &str) -> Option<std::time::Duration> {
        (method == "Invite").then_some(std::time::Duration::from_secs(120))
    }
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { Ok(self.authority.handle(session, request).await?.graph) })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            match self.authority.handle(session, request).await {
                Ok(result) => {
                    let mut reply = ServiceReply::graph(result.graph);
                    if !result.reads.0.is_empty() || !result.feeds.is_empty() {
                        reply._hold = Some(Arc::new((result.reads, result.feeds)));
                    }
                    Ok(reply)
                }
                Err(error) => match error.downcast_ref::<ChatRejected>() {
                    Some(rejected) => Ok(ServiceReply::public_error(rejected.0)),
                    None if error.downcast_ref::<ChatRelocationBusy>().is_some() => {
                        Ok(ServiceReply::public_error(PublicError::Busy))
                    }
                    None => Err(error),
                },
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crucysian_protocol::{NodeId, decode};

    #[derive(Default)]
    struct Delivery {
        queued: Arc<Mutex<Vec<ChatDeliveryItem>>>,
        capacities: Mutex<BTreeMap<u64, usize>>,
        closed: Mutex<Vec<u64>>,
    }
    struct Publication {
        queued: Arc<Mutex<Vec<ChatDeliveryItem>>>,
        batch: Vec<ChatDeliveryItem>,
    }
    impl ChatPublication for Publication {
        fn commit(self: Box<Self>) {
            self.queued.lock().unwrap().extend(self.batch);
        }
    }
    impl ChatDelivery for Delivery {
        fn reserve(
            &self,
            batch: &[ChatDeliveryItem],
        ) -> std::result::Result<Box<dyn ChatPublication>, ChatBackpressure> {
            let queue = self.queued.lock().unwrap();
            let capacities = self.capacities.lock().unwrap();
            let mut counts = BTreeMap::new();
            for item in queue.iter().chain(batch) {
                *counts.entry(item.recipient.session_id).or_insert(0usize) += 1;
            }
            let slow = counts
                .into_iter()
                .filter(|(id, count)| *count > *capacities.get(id).unwrap_or(&1000))
                .filter_map(|(id, _)| {
                    batch
                        .iter()
                        .find(|item| item.recipient.session_id == id)
                        .map(|item| item.recipient.clone())
                })
                .collect::<Vec<_>>();
            if !slow.is_empty() {
                return Err(ChatBackpressure {
                    slow,
                    transitioning: vec![],
                });
            }
            Ok(Box::new(Publication {
                queued: Arc::clone(&self.queued),
                batch: batch.to_vec(),
            }))
        }
        fn request_close(&self, slow: &[ChatRecipient]) {
            self.closed
                .lock()
                .unwrap()
                .extend(slow.iter().map(|p| p.session_id));
        }
        fn cancel_precommit_relocations(&self, _: &[ChatRecipient]) -> bool {
            true
        }
        fn authority_failed(&self) {
            panic!("unexpected cleanup failure");
        }
    }
    pub(crate) fn profile(character: u64) -> CharacterStateSnapshot {
        CharacterStateSnapshot {
            character_id: character,
            account_id: 1,
            name: format!("Pilot {character}"),
            delete_prepare_time: None,
            bloodline_id: 1,
            race_id: 2,
            gender_id: 0,
            ancestry_id: 3,
            school_id: 4,
            corporation_id: 5,
            station_id: Some(6),
            solar_system_id: 7,
            constellation_id: 8,
            region_id: 9,
            ship_type_id: 10,
            ship_item_id: character + 100,
            ship_owner_id: character,
            ship_location_id: 6,
            ship_quantity: 1,
            created_filetime: 1,
            catalog_generation: 1,
            catalog_manifest_sha256: [0; 32],
            policy_version: 1,
            wallet_id: character,
            wallet_balance: 0,
            wallet_allows_negative: false,
            context_revision: 1,
            data_revision: 1,
        }
    }
    fn snapshot(character: u64) -> ChatSnapshot {
        ChatSnapshot {
            profile: profile(character),
            corporation_roles: 0,
            alliance_id: None,
            war_faction_id: None,
            channels: vec![],
            scoped_motds: BTreeMap::new(),
        }
    }
    fn insert(authority: &Arc<ChatAuthority>, session: u64) -> Result<ChatSessionLease> {
        let marker = Arc::new(ChatSelectionMarker {
            live: AtomicBool::new(true),
            revoked: tokio::sync::Notify::new(),
        });
        let snapshot = snapshot(session + 1000);
        authority.insert(
            ChatRecipient {
                session_id: session,
                client_id: session + 100,
                character_id: snapshot.profile.character_id,
                lease: Arc::downgrade(&marker),
            },
            Arc::new(snapshot.profile.clone()),
            actor(&snapshot, 1),
        )?;
        Ok(ChatSessionLease {
            authority: Arc::downgrade(authority),
            session,
            marker,
        })
    }
    fn drain_cleanup(authority: &ChatAuthority) -> Result<()> {
        let (reply, received) = mpsc::channel();
        authority.cleanup.send(CleanupCommand::Barrier(reply))?;
        received.recv_timeout(std::time::Duration::from_secs(5))?;
        Ok(())
    }
    fn fixture(
        root: &std::path::Path,
        delivery: Arc<Delivery>,
        limits: ChatLimits,
    ) -> Result<Arc<ChatAuthority>> {
        ChatAuthority::construct(
            Storage::open(root.join("chat.sqlite"), 8)?,
            BlockingWork::new(2)?,
            Vec::<Vec<u8>>::new().into(),
            delivery,
            limits,
            Limits {
                bytes: 2 * 1024 * 1024,
                ..Limits::default()
            },
        )
    }
    fn method(event: &ChatEvent) -> Result<String> {
        let graph = decode(
            &encode_legacy(&event.arguments, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(args) = &graph.nodes[graph.root] else {
            bail!("event args")
        };
        assert_eq!(args.len(), 5);
        Ok(std::str::from_utf8(resolve_bytes(&graph, args[2], &[])?)?.to_owned())
    }
    #[test]
    fn roster_uses_mutable_target_rowset_for_later_live_joins() -> Result<()> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![],
        };
        let mut pilot = actor(&snapshot(1001), 1);
        pilot.roles = 7_203_508_024_900_849_664;
        graph.root = wire::members(&mut graph, &[pilot.clone()], Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Instance { class, state } = graph.nodes[graph.root] else {
            bail!("mutable target Rowset required")
        };
        assert_eq!(resolve_bytes(&graph, class, &[])?, b"util.Rowset");
        let Value::Dict(fields) = &graph.nodes[state] else {
            bail!("Rowset state")
        };
        let field = |name: &[u8]| -> Result<NodeId> {
            fields
                .iter()
                .find(|(key, _)| resolve_bytes(&graph, *key, &[]).ok() == Some(name))
                .map(|(_, value)| *value)
                .context("missing Rowset field")
        };
        let Value::List(header) = &graph.nodes[field(b"header")?] else {
            bail!("mutable header")
        };
        assert_eq!(
            header
                .iter()
                .map(|id| resolve_bytes(&graph, *id, &[]))
                .collect::<std::result::Result<Vec<_>, _>>()?,
            [
                b"charID".as_slice(),
                b"corpID",
                b"allianceID",
                b"warFactionID",
                b"role",
                b"extra",
            ]
        );
        let Value::List(lines) = &graph.nodes[field(b"lines")?] else {
            bail!("mutable rows")
        };
        assert_eq!(lines.len(), 1);
        let Value::List(cells) = &graph.nodes[lines[0]] else {
            bail!("mutable member line for util.IndexRowset")
        };
        assert_eq!(cells.len(), header.len());
        assert_eq!(graph.nodes[cells[0]], Value::Int(1001));
        assert_eq!(graph.nodes[cells[1]], Value::Int(5));
        assert_eq!(graph.nodes[cells[2]], Value::None);
        assert_eq!(graph.nodes[cells[3]], Value::None);
        assert_eq!(graph.nodes[cells[4]], Value::Int(pilot.roles as i64));
        assert_eq!(graph.nodes[cells[5]], Value::None);
        Ok(())
    }
    #[test]
    fn named_channel_fold_and_acl_event_match_client_contract() -> Result<()> {
        assert_eq!(named_key("Fleet")?, named_key("fLeEt")?);
        assert_eq!(named_key("Σ")?, named_key("σ")?);
        let who = actor(&snapshot(1001), 1);
        let graph = wire::event_args(
            &ChannelId::Numeric(2_100_000_000),
            2,
            "AccessControl",
            &who,
            vec![
                wire::optional(Some(1002)),
                Value::Int(1),
                Value::None,
                Value::Int(1),
                Value::Unicode("quiet".into()),
                Value::Unicode("Pilot".into()),
            ],
            Limits::default(),
        )?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(root) = &graph.nodes[graph.root] else {
            bail!("event tuple")
        };
        assert_eq!(resolve_bytes(&graph, root[2], &[])?, b"AccessControl");
        let Value::Tuple(args) = &graph.nodes[root[4]] else {
            bail!("ACL event arguments")
        };
        assert_eq!(args.len(), 6);
        assert!(matches!(graph.nodes[args[0]], Value::Int(1002)));
        assert!(matches!(graph.nodes[args[1]], Value::Int(1)));
        assert!(matches!(graph.nodes[args[2]], Value::None));
        Ok(())
    }
    #[test]
    fn silent_participant_tracks_new_corporation_before_the_next_move() -> Result<()> {
        let root = tempfile::tempdir()?;
        let authority = fixture(root.path(), Arc::new(Delivery::default()), ChatLimits::default())?;
        let _lease = insert(&authority, 1)?;
        let identity = crate::outbound::OutboundIdentity { session_id: 1, client_id: 101, account_id: 1 };
        let mut pilot = profile(1001);
        let guest = crate::docked_services::StationGuest {
            character_id: 1001, corporation_id: 98_000_003,
            alliance_id: Some(99_000_001), war_faction_id: None,
        };
        pilot.corporation_id = guest.corporation_id;
        pilot.context_revision += 1;
        pilot.data_revision += 1;
        authority.change_membership(identity, &pilot, guest, 42)?;
        let state = authority.state.lock().unwrap();
        let participant = &state.sessions[&1];
        assert_eq!(participant.actor.corporation, guest.corporation_id);
        assert_eq!(participant.actor.alliance, guest.alliance_id);
        assert_eq!(participant.actor.corporation_roles, 42);
        assert_eq!(*participant.selected, pilot);
        drop(state);
        pilot.station_id = None;
        pilot.context_revision += 1;
        pilot.data_revision += 1;
        assert!(authority.change_membership(identity, &pilot, guest, 0).is_err());
        Ok(())
    }

    #[test]
    fn selected_ship_switch_preserves_chat_lease_but_relocation_is_rejected() -> Result<()> {
        let root = tempfile::tempdir()?;
        let authority = fixture(
            root.path(),
            Arc::new(Delivery::default()),
            ChatLimits::default(),
        )?;
        let _lease = insert(&authority, 1)?;
        let mut changed = snapshot(1001);
        changed.profile.ship_item_id += 1;
        changed.profile.context_revision += 1;
        changed.profile.data_revision += 1;
        let selected = Arc::new(changed.profile.clone());
        let mut state = authority.state.lock().unwrap();
        authority.participant(&mut state, 1, 101, 1, &selected, &changed)?;
        assert!(Arc::ptr_eq(&state.sessions[&1].selected, &selected));
        changed.profile.station_id = changed.profile.station_id.map(|station| station + 1);
        changed.profile.solar_system_id += 1;
        changed.profile.context_revision += 1;
        changed.profile.data_revision += 1;
        let moved = Arc::new(changed.profile.clone());
        assert!(
            authority
                .participant(&mut state, 1, 101, 1, &moved, &changed)
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn temporary_channel_keeps_acl_and_roster_only_until_last_member_leaves() -> Result<()> {
        let root = tempfile::tempdir()?;
        let authority = fixture(
            root.path(),
            Arc::new(Delivery::default()),
            ChatLimits::default(),
        )?;
        let _owner = insert(&authority, 1)?;
        let _guest = insert(&authority, 2)?;
        let _outsider = insert(&authority, 3)?;
        let id = ChannelId::Numeric(2_100_000_000);
        let acl = |accessor, mode| ChatAcl {
            accessor,
            mode,
            until_filetime: None,
            original_mode: mode,
            reason: String::new(),
            admin: String::new(),
        };
        let temporary = ChatChannel {
            id: 2_100_000_000,
            owner_id: 1001,
            display_name: "Private Chat".into(),
            personal: false,
            mailing_list: false,
            temporary: true,
            motd: String::new(),
            name_key: None,
            known: false,
            subscribed: false,
            acl: vec![acl(Some(1001), 15), acl(Some(1002), 3), acl(None, -2)],
        };
        let mut state = authority.state.lock().unwrap();
        state.temporary.insert(temporary.id, temporary);
        let mut owner = snapshot(1001);
        let mut guest = snapshot(1002);
        let mut outsider = snapshot(1003);
        merge_temporary(&state, 1, &mut owner);
        merge_temporary(&state, 2, &mut guest);
        merge_temporary(&state, 3, &mut outsider);
        assert!(allowed(&id, &guest, &state.sessions[&2].actor, 1));
        assert!(!allowed(&id, &outsider, &state.sessions[&3].actor, 1));
        let result = authority.join(&mut state, 1, std::slice::from_ref(&id), &owner, || Ok(()))?;
        let Value::List(entries) = &result.nodes[result.root] else {
            bail!("join result")
        };
        let Value::Tuple(entry) = &result.nodes[entries[0]] else {
            bail!("join row")
        };
        let Value::Tuple(payload) = &result.nodes[entry[2]] else {
            bail!("join payload")
        };
        let Value::Instance { state: fields, .. } = result.nodes[payload[0]] else {
            bail!("channel info")
        };
        let Value::Dict(fields) = &result.nodes[fields] else {
            bail!("channel info fields")
        };
        assert!(
            fields
                .iter()
                .any(|(key, value)| resolve_bytes(&result, *key, &[]).ok()
                    == Some(b"temporary".as_slice())
                    && result.nodes[*value] == Value::Bool(true))
        );
        authority.join(&mut state, 2, std::slice::from_ref(&id), &guest, || Ok(()))?;
        authority.leave(
            &mut state,
            1,
            std::slice::from_ref(&id),
            &BTreeSet::new(),
            || Ok(()),
        )?;
        assert!(state.temporary.contains_key(&2_100_000_000));
        authority.leave(
            &mut state,
            2,
            std::slice::from_ref(&id),
            &BTreeSet::new(),
            || Ok(()),
        )?;
        assert!(!state.temporary.contains_key(&2_100_000_000));
        Ok(())
    }
    #[test]
    fn public_acl_removal_sends_kicks_before_acl_to_every_member() -> Result<()> {
        let root = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(root.path(), delivery.clone(), ChatLimits::default())?;
        let _owner = insert(&authority, 1)?;
        let _first = insert(&authority, 2)?;
        let _second = insert(&authority, 3)?;
        let id = ChannelId::Numeric(2_100_000_000);
        let acl = |accessor, mode| ChatAcl {
            accessor,
            mode,
            until_filetime: None,
            original_mode: mode,
            reason: String::new(),
            admin: String::new(),
        };
        let channel = ChatChannel {
            id: 2_100_000_000,
            owner_id: 1001,
            display_name: "Temporary".into(),
            personal: false,
            mailing_list: false,
            temporary: true,
            motd: String::new(),
            name_key: None,
            known: false,
            subscribed: false,
            acl: vec![acl(Some(1001), 15), acl(None, 3)],
        };
        let mut state = authority.state.lock().unwrap();
        state.temporary.insert(channel.id, channel);
        for session in 1..=3 {
            let mut view = snapshot(session + 1000);
            merge_temporary(&state, session, &mut view);
            authority.join(
                &mut state,
                session,
                std::slice::from_ref(&id),
                &view,
                || Ok(()),
            )?;
        }
        delivery.queued.lock().unwrap().clear();
        let mut owner = snapshot(1001);
        merge_temporary(&state, 1, &mut owner);
        authority.access_named(
            &mut state,
            1,
            AccessRequest {
                id: id.clone(),
                accessor: None,
                mode: -2,
                until: None,
                reason: "closed".into(),
            },
            &owner,
        )?;
        assert_eq!(state.channels[&id].members, BTreeSet::from([1]));
        assert!(!state.sessions[&2].channels.contains(&id));
        assert!(!state.sessions[&3].channels.contains(&id));
        let queued = delivery.queued.lock().unwrap();
        assert_eq!(queued.len(), 9);
        for session in 1..=3 {
            let events = queued
                .iter()
                .filter(|item| item.recipient.session_id == session)
                .collect::<Vec<_>>();
            assert_eq!(
                events
                    .iter()
                    .map(|item| method(&item.event))
                    .collect::<Result<Vec<_>>>()?,
                ["KickUser", "KickUser", "AccessControl"]
            );
            for (event, target) in events.iter().take(2).zip([1002, 1003]) {
                let graph = &event.event.arguments;
                let Value::Tuple(root) = &graph.nodes[graph.root] else {
                    bail!("event")
                };
                let Value::Tuple(args) = &graph.nodes[root[4]] else {
                    bail!("kick args")
                };
                assert_eq!(graph.nodes[args[0]], Value::Int(target));
                assert_eq!(graph.nodes[args[1]], Value::None);
                assert_eq!(graph.nodes[args[2]], Value::Unicode("closed".into()));
            }
        }
        Ok(())
    }
    #[test]
    fn invitation_lease_cancels_without_overwriting_later_acl() -> Result<()> {
        let root = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(root.path(), delivery.clone(), ChatLimits::default())?;
        let _owner = insert(&authority, 1)?;
        let _guest = insert(&authority, 2)?;
        let _independent = insert(&authority, 3)?;
        let id = ChannelId::Numeric(2_100_000_001);
        let acl = |accessor, mode| ChatAcl {
            accessor,
            mode,
            until_filetime: None,
            original_mode: mode,
            reason: String::new(),
            admin: String::new(),
        };
        let mut state = authority.state.lock().unwrap();
        state.temporary.insert(
            2_100_000_001,
            ChatChannel {
                id: 2_100_000_001,
                owner_id: 1001,
                display_name: "Invite".into(),
                personal: false,
                mailing_list: false,
                temporary: true,
                motd: String::new(),
                name_key: None,
                known: false,
                subscribed: false,
                acl: vec![acl(Some(1001), 15), acl(None, -2)],
            },
        );
        let mut owner = snapshot(1001);
        merge_temporary(&state, 1, &mut owner);
        authority.join(&mut state, 1, std::slice::from_ref(&id), &owner, || Ok(()))?;
        let make = |state: &State| {
            Arc::new(InviteGrant {
                phase: Arc::new(AtomicU8::new(INVITE_PENDING)),
                issuer: state.sessions[&1].recipient.clone(),
                target: state.sessions[&2].recipient.clone(),
                selected: Arc::clone(&state.sessions[&1].selected),
                actor: state.sessions[&1].actor.clone(),
                channel: 2_100_000_001,
                expected_acl: state.temporary[&2_100_000_001].acl.clone(),
                temporary: true,
                needs_grant: true,
            })
        };
        let canceled = make(&state);
        state.invites.insert(2, Arc::downgrade(&canceled));
        drop(InviteGrantLease(Arc::clone(&canceled)));
        assert_eq!(canceled.phase.load(Ordering::Acquire), INVITE_CANCELED);
        assert!(
            !state.temporary[&2_100_000_001]
                .acl
                .iter()
                .any(|a| a.accessor == Some(1002))
        );
        let mut rejected_guest = snapshot(1002);
        merge_temporary(&state, 2, &mut rejected_guest);
        rejected_guest
            .channels
            .iter_mut()
            .find(|c| c.id == canceled.channel)
            .unwrap()
            .acl
            .push(acl(Some(1002), 3));
        delivery.queued.lock().unwrap().clear();
        let rejected = authority.join_with_invite(
            &mut state,
            2,
            std::slice::from_ref(&id),
            &rejected_guest,
            Some(&canceled),
            || Err(ChatRejected(PublicError::Unavailable).into()),
        )?;
        let Value::List(rows) = &rejected.nodes[rejected.root] else {
            bail!("expected join rows")
        };
        let Value::Tuple(row) = &rejected.nodes[rows[0]] else {
            bail!("expected join row")
        };
        assert_eq!(rejected.nodes[row[1]], Value::Bool(false));
        assert!(!state.sessions[&2].channels.contains(&id));
        assert!(delivery.queued.lock().unwrap().is_empty());
        let superseded = make(&state);
        state.invites.insert(2, Arc::downgrade(&superseded));
        authority.access_named(
            &mut state,
            1,
            AccessRequest {
                id: id.clone(),
                accessor: None,
                mode: 3,
                until: None,
                reason: String::new(),
            },
            &owner,
        )?;
        assert_eq!(superseded.phase.load(Ordering::Acquire), INVITE_CANCELED);
        assert!(
            state.temporary[&2_100_000_001]
                .acl
                .iter()
                .any(|a| a.accessor.is_none() && a.mode == 3)
        );
        owner = snapshot(1001);
        merge_temporary(&state, 1, &mut owner);
        authority.access_named(
            &mut state,
            1,
            AccessRequest {
                id: id.clone(),
                accessor: None,
                mode: -2,
                until: None,
                reason: String::new(),
            },
            &owner,
        )?;
        let accepted = make(&state);
        state.invites.insert(2, Arc::downgrade(&accepted));
        let mut guest = snapshot(1002);
        merge_temporary(&state, 2, &mut guest);
        guest
            .channels
            .iter_mut()
            .find(|c| c.id == accepted.channel)
            .unwrap()
            .acl
            .push(acl(Some(1002), 3));
        delivery.queued.lock().unwrap().clear();
        authority.join_with_invite(
            &mut state,
            2,
            std::slice::from_ref(&id),
            &guest,
            Some(&accepted),
            || {
                ensure!(
                    accepted
                        .phase
                        .compare_exchange(
                            INVITE_PENDING,
                            INVITE_CLAIMED,
                            Ordering::AcqRel,
                            Ordering::Acquire
                        )
                        .is_ok(),
                    "permit expired"
                );
                Ok(())
            },
        )?;
        assert!(
            state.temporary[&accepted.channel]
                .acl
                .iter()
                .any(|a| a.accessor == Some(1002) && a.mode == 3)
        );
        let events = delivery.queued.lock().unwrap();
        let owner_events = events
            .iter()
            .filter(|e| e.recipient.session_id == 1)
            .map(|e| method(&e.event))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(owner_events, ["AccessControl", "JoinChannel"]);
        drop(events);
        owner = snapshot(1001);
        merge_temporary(&state, 1, &mut owner);
        authority.access_named(
            &mut state,
            1,
            AccessRequest {
                id: id.clone(),
                accessor: None,
                mode: 3,
                until: None,
                reason: String::new(),
            },
            &owner,
        )?;
        let before = state.temporary[&2_100_000_001].acl.clone();
        let existing = Arc::new(InviteGrant {
            phase: Arc::new(AtomicU8::new(INVITE_PENDING)),
            issuer: state.sessions[&1].recipient.clone(),
            target: state.sessions[&3].recipient.clone(),
            selected: Arc::clone(&state.sessions[&1].selected),
            actor: state.sessions[&1].actor.clone(),
            channel: 2_100_000_001,
            expected_acl: before.clone(),
            temporary: true,
            needs_grant: false,
        });
        state.invites.insert(3, Arc::downgrade(&existing));
        let mut independently_allowed = snapshot(1003);
        merge_temporary(&state, 3, &mut independently_allowed);
        delivery.queued.lock().unwrap().clear();
        authority.join_with_invite(
            &mut state,
            3,
            std::slice::from_ref(&id),
            &independently_allowed,
            Some(&existing),
            || {
                ensure!(
                    existing
                        .phase
                        .compare_exchange(
                            INVITE_PENDING,
                            INVITE_CLAIMED,
                            Ordering::AcqRel,
                            Ordering::Acquire
                        )
                        .is_ok(),
                    "permit expired"
                );
                Ok(())
            },
        )?;
        assert_eq!(state.temporary[&2_100_000_001].acl, before);
        let events = delivery.queued.lock().unwrap();
        let owner_events = events
            .iter()
            .filter(|e| e.recipient.session_id == 1)
            .map(|e| method(&e.event))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(owner_events, ["JoinChannel"]);
        Ok(())
    }
    #[test]
    fn context_transition_fences_roster_reads_and_cancels_on_peer_departure() -> Result<()> {
        use crate::outbound::{OutboundHub, OutboundIdentity, SelectedIdentity};
        use crucysian_storage::docked_ship_transitions::BoardingPublication;
        struct Prepared(Arc<CharacterStateSnapshot>);
        impl BoardingPublication for Prepared {
            fn committed(&mut self) {}
        }
        let root = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(root.path(), delivery.clone(), ChatLimits::default())?;
        let hub = OutboundHub::new(42, 1, Arc::from([]), Limits::default())?;
        let identity = OutboundIdentity {
            session_id: 1,
            client_id: 10_000_000_042,
            account_id: 1,
        };
        let outbound = hub.register(identity)?;
        let marker = ChatSelectionMarker::test_new();
        outbound.bind_chat(1001, 1, Arc::downgrade(&marker))?;
        let old_view = snapshot(1001);
        let old = Arc::new(old_view.profile.clone());
        authority.insert(
            ChatRecipient {
                session_id: 1,
                client_id: identity.client_id,
                character_id: 1001,
                lease: Arc::downgrade(&marker),
            },
            Arc::clone(&old),
            actor(&old_view, 1),
        )?;
        let _old_peer = insert(&authority, 2)?;
        let new_peer = insert(&authority, 3)?;
        let old_channel = ChannelId::Scoped(ChannelScope::Local, 7);
        let new_channel = ChannelId::Scoped(ChannelScope::Local, 70);
        {
            let mut state = authority.state.lock().unwrap();
            for (channel, members) in [
                (old_channel.clone(), BTreeSet::from([1, 2])),
                (new_channel.clone(), BTreeSet::from([3])),
            ] {
                for session in &members {
                    state
                        .sessions
                        .get_mut(session)
                        .unwrap()
                        .channels
                        .insert(channel.clone());
                }
                state.channels.insert(
                    channel,
                    LiveChannel {
                        sequence: 0,
                        members,
                        history: VecDeque::new(),
                        feed: None,
                    },
                );
            }
        }
        let target = ChatContextScopes {
            solar_system_id: 70,
            constellation_id: 80,
            region_id: 90,
        };
        let old_identity = SelectedIdentity {
            character_id: 1001,
            context_revision: 1,
        };
        let barrier = hub.begin_selected_relocation(
            identity,
            old_identity,
            context_transition_affected(&old, target),
        )?;
        assert!(barrier.try_seal()?);
        let read = {
            let mut state = authority.state.lock().unwrap();
            acquire_scope_reads(
                &mut state,
                &Command::Members(old_channel.clone()),
                authority.limits.channels,
            )?
        };
        let request = || ChatContextTransition {
            session_id: 1,
            client_id: identity.client_id,
            roles: 1,
            selected: Arc::clone(&old),
        };
        let denied = authority.with_context_transition::<Prepared, (), _, _>(
            request(),
            target,
            &barrier,
            |_| panic!("read fence allowed SQL"),
            |_, _| Ok(()),
        );
        let error = match denied {
            Err(error) => error,
            Ok(_) => bail!("read fence allowed relocation"),
        };
        assert!(matches!(
            error.downcast_ref::<crucysian_storage::Error>(),
            Some(crucysian_storage::Error::PublicationBusy)
        ));
        drop(read);
        let mut new_profile = (*old).clone();
        new_profile.station_id = Some(60);
        new_profile.ship_location_id = 60;
        new_profile.solar_system_id = 70;
        new_profile.constellation_id = 80;
        new_profile.region_id = 90;
        new_profile.context_revision = 2;
        new_profile.data_revision = 2;
        let post_seen = AtomicBool::new(false);
        let (prepared, ()) = authority.with_context_transition(
            request(),
            target,
            &barrier,
            |admission| {
                let mut prepared = admission.prepare(&new_profile, |shared| {
                    assert_eq!(*shared, new_profile);
                    Ok(Prepared(shared))
                })?;
                prepared.committed();
                Ok((prepared, ()))
            },
            |_, _| {
                let state = authority.state.lock().unwrap();
                assert!(state.scoped_relocations.contains_key(&old_channel));
                assert!(state.sessions[&1].channels.contains(&old_channel));
                post_seen.store(true, Ordering::Release);
                Ok(())
            },
        )?;
        assert!(post_seen.load(Ordering::Acquire));
        {
            let state = authority.state.lock().unwrap();
            assert_eq!(state.channels[&old_channel].members, BTreeSet::from([2]));
            assert_eq!(state.channels[&new_channel].members, BTreeSet::from([1, 3]));
            assert!(state.scoped_relocations.is_empty());
            assert_eq!(*state.sessions[&1].selected, new_profile);
            assert!(Arc::ptr_eq(&state.sessions[&1].selected, &prepared.0));
        }
        {
            let queued = delivery.queued.lock().unwrap();
            assert_eq!(queued.len(), 2);
            assert_eq!(method(&queued[0].event)?, "LeaveChannel");
            assert_eq!(method(&queued[1].event)?, "JoinChannel");
        }
        barrier.commit(SelectedIdentity {
            context_revision: 2,
            ..old_identity
        })?;
        let new = Arc::new(new_profile.clone());
        let back = ChatContextScopes {
            solar_system_id: 7,
            constellation_id: 8,
            region_id: 9,
        };
        let next = SelectedIdentity {
            context_revision: 2,
            ..old_identity
        };
        let barrier =
            hub.begin_selected_relocation(identity, next, context_transition_affected(&new, back))?;
        assert!(barrier.try_seal()?);
        let request = ChatContextTransition {
            session_id: 1,
            client_id: identity.client_id,
            roles: 1,
            selected: new,
        };
        let mut return_profile = (*old).clone();
        return_profile.context_revision = 3;
        return_profile.data_revision = 3;
        let canceled = authority.with_context_transition::<Prepared, (), _, _>(
            request,
            back,
            &barrier,
            |admission| {
                authority.detach(3, &new_peer.marker());
                let mut prepared =
                    admission.prepare(&return_profile, |shared| Ok(Prepared(shared)))?;
                prepared.committed();
                Ok((prepared, ()))
            },
            |_, _| Ok(()),
        );
        assert!(canceled.is_err());
        let state = authority.state.lock().unwrap();
        assert!(!state.sessions.contains_key(&3));
        assert!(state.sessions[&1].channels.contains(&new_channel));
        assert!(state.scoped_relocations.is_empty());
        Ok(())
    }
    #[test]
    fn committed_move_disconnect_notifies_peers_joining_before_session_write() -> Result<()> {
        use crate::outbound::{OutboundHub, OutboundIdentity, SelectedIdentity};
        use crucysian_storage::docked_ship_transitions::BoardingPublication;
        struct Prepared;
        impl BoardingPublication for Prepared {
            fn committed(&mut self) {}
        }
        let root = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(root.path(), delivery.clone(), ChatLimits::default())?;
        let hub = OutboundHub::new(42, 1, Arc::from([]), Limits::default())?;
        let identity = OutboundIdentity {
            session_id: 1,
            client_id: 10_000_000_042,
            account_id: 1,
        };
        let outbound = hub.register(identity)?;
        let marker = ChatSelectionMarker::test_new();
        outbound.bind_chat(1001, 1, Arc::downgrade(&marker))?;
        let old_view = snapshot(1001);
        let old = Arc::new(old_view.profile.clone());
        authority.insert(
            ChatRecipient {
                session_id: 1,
                client_id: identity.client_id,
                character_id: 1001,
                lease: Arc::downgrade(&marker),
            },
            Arc::clone(&old),
            actor(&old_view, 1),
        )?;
        let old_channel = ChannelId::Scoped(ChannelScope::Local, 7);
        let new_channel = ChannelId::Scoped(ChannelScope::Local, 70);
        {
            let mut state = authority.state.lock().unwrap();
            authority.join(
                &mut state,
                1,
                std::slice::from_ref(&old_channel),
                &old_view,
                || Ok(()),
            )?;
        }
        let target = ChatContextScopes {
            solar_system_id: 70,
            constellation_id: 80,
            region_id: 90,
        };
        let barrier = hub.begin_selected_relocation(
            identity,
            SelectedIdentity {
                character_id: 1001,
                context_revision: 1,
            },
            context_transition_affected(&old, target),
        )?;
        assert!(barrier.try_seal()?);
        let mut new_profile = (*old).clone();
        new_profile.station_id = Some(60);
        new_profile.ship_location_id = 60;
        new_profile.solar_system_id = 70;
        new_profile.constellation_id = 80;
        new_profile.region_id = 90;
        new_profile.context_revision = 2;
        new_profile.data_revision = 2;
        authority.with_context_transition(
            ChatContextTransition {
                session_id: 1,
                client_id: identity.client_id,
                roles: 1,
                selected: old,
            },
            target,
            &barrier,
            |admission| {
                let mut prepared = admission.prepare(&new_profile, |_| Ok(Prepared))?;
                prepared.committed();
                Ok((prepared, ()))
            },
            |_, _| Ok(()),
        )?;
        let _late_peer = insert(&authority, 4)?;
        let mut late = snapshot(1004);
        late.profile.solar_system_id = 70;
        late.profile.constellation_id = 80;
        late.profile.region_id = 90;
        {
            let mut state = authority.state.lock().unwrap();
            state.sessions.get_mut(&4).unwrap().selected = Arc::new(late.profile.clone());
            authority.join(
                &mut state,
                4,
                std::slice::from_ref(&new_channel),
                &late,
                || Ok(()),
            )?;
        }
        delivery.queued.lock().unwrap().clear();
        // Dropping this committed barrier models failure before the ordered
        // SessionChange write; cleanup must inspect the current destination.
        drop(barrier);
        marker.test_revoke();
        authority.detach(1, &Arc::downgrade(&marker));
        let queued = delivery.queued.lock().unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].recipient.session_id, 4);
        assert_eq!(method(&queued[0].event)?, "LeaveChannel");
        Ok(())
    }
    #[test]
    fn claimed_context_transition_defers_peer_cleanup_without_holding_chat_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(root.path(), delivery.clone(), ChatLimits::default())?;
        let _moving = insert(&authority, 1)?;
        let peer = insert(&authority, 2)?;
        let channel = ChannelId::Scoped(ChannelScope::Local, 7);
        let token = {
            let mut state = authority.state.lock().unwrap();
            for session in [1, 2] {
                state
                    .sessions
                    .get_mut(&session)
                    .unwrap()
                    .channels
                    .insert(channel.clone());
            }
            state.channels.insert(
                channel.clone(),
                LiveChannel {
                    sequence: 0,
                    members: BTreeSet::from([1, 2]),
                    history: VecDeque::new(),
                    feed: None,
                },
            );
            let token = Arc::new(RelocationToken {
                phase: AtomicU8::new(RELOCATION_CLAIMED),
                completion: Mutex::new(false),
                changed: std::sync::Condvar::new(),
                moving: state.sessions[&1].recipient.clone(),
            });
            state.scoped_relocations.insert(channel, Arc::clone(&token));
            state.moving.insert(1, Arc::clone(&token));
            token
        };
        let marker = peer.marker();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| {
                authority.detach(2, &marker);
                done_tx.send(()).unwrap();
            });
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_millis(100))
                    .is_err()
            );
            {
                let mut state = authority.state.lock().unwrap();
                assert!(state.sessions.contains_key(&2));
                state.scoped_relocations.clear();
                state.moving.clear();
            }
            token.finish();
            done_rx.recv_timeout(std::time::Duration::from_secs(2))?;
            worker
                .join()
                .map_err(|_| anyhow!("cleanup thread failed"))?;
            Ok(())
        })?;
        let state = authority.state.lock().unwrap();
        assert!(!state.sessions.contains_key(&2));
        let queued = delivery.queued.lock().unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(method(&queued[0].event)?, "LeaveChannel");
        Ok(())
    }
    #[test]
    fn real_fanout_wire_roster_and_lease_cleanup_preserve_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(temp.path(), Arc::clone(&delivery), ChatLimits::default())?;
        let alice = insert(&authority, 1)?;
        let bob = insert(&authority, 2)?;
        let local = ChannelId::Scoped(ChannelScope::Local, 7);
        {
            let mut state = authority.state.lock().unwrap();
            authority.join(
                &mut state,
                1,
                std::slice::from_ref(&local),
                &snapshot(1001),
                || Ok(()),
            )?;
            let joined = authority.join(
                &mut state,
                2,
                std::slice::from_ref(&local),
                &snapshot(1002),
                || Ok(()),
            )?;
            let joined = decode(
                &encode_legacy(&joined, Limits::default())?,
                Limits::default(),
            )?;
            let Value::List(results) = &joined.nodes[joined.root] else {
                bail!("join list")
            };
            let Value::Tuple(result) = &joined.nodes[results[0]] else {
                bail!("join triple")
            };
            assert_eq!(result.len(), 3);
            let Value::Tuple(payload) = &joined.nodes[result[2]] else {
                bail!("join payload")
            };
            let Value::Instance { state: rowset, .. } = joined.nodes[payload[2]] else {
                bail!("members rowset")
            };
            let Value::Dict(fields) = &joined.nodes[rowset] else {
                bail!("members rowset state")
            };
            let field = |name: &[u8]| -> Result<NodeId> {
                fields
                    .iter()
                    .find(|(key, _)| resolve_bytes(&joined, *key, &[]).ok() == Some(name))
                    .map(|(_, value)| *value)
                    .context("missing Rowset field")
            };
            let Value::List(header) = &joined.nodes[field(b"header")?] else {
                bail!("members header")
            };
            assert_eq!(resolve_bytes(&joined, header[0], &[])?, b"charID");
            let Value::List(lines) = &joined.nodes[field(b"lines")?] else {
                bail!("members lines")
            };
            assert_eq!(lines.len(), 2);
            let Value::List(cells) = &joined.nodes[lines[0]] else {
                bail!("member line")
            };
            assert_eq!(joined.nodes[cells[0]], Value::Int(1001));
            delivery.queued.lock().unwrap().clear();
            authority.send(&mut state, 1, &local, "Hello 星", &snapshot(1001))?;
        }
        {
            let queue = delivery.queued.lock().unwrap();
            assert_eq!(queue.len(), 2);
            assert!(Arc::ptr_eq(&queue[0].event, &queue[1].event));
            assert_eq!(queue[0].event.sequence, 3);
            assert_eq!(method(&queue[0].event)?, "SendMessage");
        }
        let unrelated = Arc::new(ChatSelectionMarker {
            live: AtomicBool::new(true),
            revoked: tokio::sync::Notify::new(),
        });
        authority.detach(2, &Arc::downgrade(&unrelated));
        assert_eq!(authority.state.lock().unwrap().sessions.len(), 2);
        drop(bob);
        drain_cleanup(&authority)?;
        {
            let queue = delivery.queued.lock().unwrap();
            let last = queue.last().unwrap();
            assert_eq!(last.recipient.session_id, 1);
            assert_eq!(last.event.sequence, 4);
            assert_eq!(method(&last.event)?, "LeaveChannel");
        }
        drop(alice);
        drain_cleanup(&authority)?;
        assert!(authority.state.lock().unwrap().channels.is_empty());
        // An evicted channel starts a new live incarnation without resetting
        // its ordered subsequence or accepting the obsolete lease marker.
        let replacement = insert(&authority, 1)?;
        {
            let mut state = authority.state.lock().unwrap();
            authority.join(
                &mut state,
                1,
                std::slice::from_ref(&local),
                &snapshot(1001),
                || Ok(()),
            )?;
            assert!(state.channels[&local].sequence > 4);
        }
        drop(replacement);
        drain_cleanup(&authority)?;
        authority.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn mixed_join_reports_denial_and_failed_commit_does_not_join() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(temp.path(), Arc::clone(&delivery), ChatLimits::default())?;
        let lease = insert(&authority, 1)?;
        let local = ChannelId::Scoped(ChannelScope::Local, 7);
        let committed = std::cell::Cell::new(false);
        {
            let mut state = authority.state.lock().unwrap();
            let denied = ChannelId::Scoped(ChannelScope::Local, 999);
            assert!(
                authority
                    .join(
                        &mut state,
                        1,
                        std::slice::from_ref(&local),
                        &snapshot(1001),
                        || {
                            assert!(delivery.queued.lock().unwrap().is_empty());
                            bail!("durable write failed")
                        }
                    )
                    .is_err()
            );
            assert!(state.channels.is_empty());
            assert!(state.sessions[&1].channels.is_empty());
            let mixed = authority.join(
                &mut state,
                1,
                &[local.clone(), denied],
                &snapshot(1001),
                || {
                    committed.set(true);
                    Ok(())
                },
            )?;
            let Value::List(rows) = &mixed.nodes[mixed.root] else {
                bail!("join rows")
            };
            let Value::Tuple(accepted) = &mixed.nodes[rows[0]] else {
                bail!("accepted row")
            };
            let Value::Tuple(rejected) = &mixed.nodes[rows[1]] else {
                bail!("rejected row")
            };
            assert!(matches!(mixed.nodes[accepted[1]], Value::Bool(true)));
            assert!(matches!(mixed.nodes[rejected[1]], Value::Bool(false)));
            assert!(committed.get());
            assert_eq!(state.sessions[&1].channels, BTreeSet::from([local.clone()]));
            delivery.queued.lock().unwrap().clear();
        }
        assert!(delivery.queued.lock().unwrap().is_empty());
        drop(lease);
        drain_cleanup(&authority)?;
        authority.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn revocation_is_immediate_while_cleanup_waits_for_ordering_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(temp.path(), delivery, ChatLimits::default())?;
        let lease = insert(&authority, 1)?;
        let marker = lease.marker().upgrade().unwrap();
        let state = authority.state.lock().unwrap();
        let (done, received) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            drop(lease);
            done.send(()).unwrap();
        });
        received.recv_timeout(std::time::Duration::from_secs(2))?;
        assert!(!marker.is_live());
        assert!(!live_session(&state, 1));
        drop(state);
        thread.join().unwrap();
        drain_cleanup(&authority)?;
        assert!(authority.state.lock().unwrap().sessions.is_empty());
        authority.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn revoked_during_durable_commit_does_not_publish_or_join() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let authority = fixture(temp.path(), Arc::clone(&delivery), ChatLimits::default())?;
        let lease = insert(&authority, 1)?;
        let marker = lease.marker().upgrade().unwrap();
        let local = ChannelId::Scoped(ChannelScope::Local, 7);
        {
            let mut state = authority.state.lock().unwrap();
            assert!(
                authority
                    .join(&mut state, 1, &[local], &snapshot(1001), || {
                        marker.live.store(false, Ordering::Release);
                        Ok(())
                    })
                    .is_err()
            );
            assert!(state.channels.is_empty());
            assert!(state.sessions[&1].channels.is_empty());
        }
        assert!(delivery.queued.lock().unwrap().is_empty());
        drop(lease);
        drain_cleanup(&authority)?;
        authority.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn backpressure_closes_only_slow_recipient_and_limits_are_real() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let delivery = Arc::new(Delivery::default());
        let limits = ChatLimits {
            rate_burst: 1,
            messages_per_second: 0.01,
            history_per_channel: 1,
            ..ChatLimits::default()
        };
        let authority = fixture(temp.path(), Arc::clone(&delivery), limits)?;
        let alice = insert(&authority, 1)?;
        let bob = insert(&authority, 2)?;
        let carol = insert(&authority, 3)?;
        let local = ChannelId::Scoped(ChannelScope::Local, 7);
        {
            let mut state = authority.state.lock().unwrap();
            for session in 1..=3 {
                authority.join(
                    &mut state,
                    session,
                    std::slice::from_ref(&local),
                    &snapshot(session + 1000),
                    || Ok(()),
                )?;
            }
            delivery.queued.lock().unwrap().clear();
            delivery.capacities.lock().unwrap().insert(2, 0);
            authority.send(&mut state, 1, &local, "Real delivery", &snapshot(1001))?;
            assert_eq!(state.channels[&local].history.len(), 1);
            let sequence = state.next_sequence;
            assert!(
                authority
                    .send(&mut state, 1, &local, "Too soon", &snapshot(1001))
                    .is_err()
            );
            assert_eq!(state.next_sequence, sequence);
            assert!(
                authority
                    .send(&mut state, 3, &local, &"x".repeat(257), &snapshot(1003))
                    .is_err()
            );
            assert!(
                authority
                    .send(
                        &mut state,
                        3,
                        &ChannelId::Scoped(ChannelScope::Local, 999),
                        "Foreign local",
                        &snapshot(1003)
                    )
                    .is_err()
            );
        }
        assert_eq!(*delivery.closed.lock().unwrap(), vec![2]);
        {
            let queue = delivery.queued.lock().unwrap();
            assert_eq!(
                queue
                    .iter()
                    .map(|item| item.recipient.session_id)
                    .collect::<Vec<_>>(),
                vec![1, 3]
            );
            assert_eq!(queue[0].event.sequence, 4);
        }
        drop(bob);
        drain_cleanup(&authority)?;
        assert_eq!(
            authority.state.lock().unwrap().channels[&local]
                .members
                .len(),
            2
        );
        drop(alice);
        drop(carol);
        drain_cleanup(&authority)?;
        authority.storage.shutdown()?;
        Ok(())
    }
}
