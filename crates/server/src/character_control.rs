//! Bounded, authority-bound live character control reservations.
//!
//! Reserving control does not select a character or enter the world. The
//! owner must retain the non-clone session lease for the authenticated login.
use crate::service_registry::ReplyCommit;
use anyhow::Context;
use anyhow::{Result, anyhow, ensure};
use crucysian_storage::{
    CharacterStateSnapshot, Storage, character_publication::CharacterPublicationGuard,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

const PENDING: u8 = 0;
const ACTIVE: u8 = 1;
const CANCELLED: u8 = 2;

struct Slot {
    profile: Arc<CharacterStateSnapshot>,
    phase: AtomicU8,
    publication: Mutex<Option<CharacterPublicationGuard>>,
}
struct SessionEntry {
    client_id: u64,
    marker: Arc<()>,
    claim: Option<Arc<Slot>>,
    switching: bool,
    activity: Option<CharacterActivity>,
    closing: bool,
    /// The durable location may commit before the selected RPC lease's ordered
    /// session-change write. This points to the same profile Arc used by chat.
    committed_presence: Option<CommittedPresence>,
    recent_presence_guard: Option<std::sync::Weak<CharacterPublicationGuard>>,
    presence_announced: bool,
    /// The station whose guests this session is one of (its room).
    room: Option<u64>,
}
struct CommittedPresence {
    profile: Arc<CharacterStateSnapshot>,
    guard: Option<Arc<CharacterPublicationGuard>>,
    visible: bool,
}
fn public_presence(entry: &SessionEntry) -> Option<&Arc<CharacterStateSnapshot>> {
    let claim = entry.claim.as_ref()?;
    if claim.phase.load(Ordering::Acquire) != ACTIVE || !entry.presence_announced {
        return None;
    }
    match &entry.committed_presence {
        Some(presence) if !presence.visible => None,
        Some(presence) => Some(&presence.profile),
        None => Some(&claim.profile),
    }
}

/// Actual per-session client activity, never persisted across logout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CharacterActivity {
    pub afk: bool,
    pub reported_idle_seconds: u64,
    /// Zero means the client has not reported a status yet.
    pub observed_filetime: u64,
}
struct State {
    authority: Option<Storage>,
    sessions: HashMap<u64, SessionEntry>,
    owners: HashMap<u64, Arc<Slot>>,
    station_gates: HashMap<u64, std::sync::Weak<StationGateToken>>,
    station_readers: HashMap<u64, Arc<std::sync::atomic::AtomicUsize>>,
    /// Each station's guests and the feed of their arrivals and departures.
    rooms: HashMap<u64, StationRoom>,
}
/// One station's public guests (by session) and their shared ordered feed: a
/// guest list read and every arrival or departure after it are ordered exactly.
struct StationRoom {
    feed: Arc<crate::outbound::Feed>,
    guests: std::collections::BTreeMap<u64, crate::docked_services::StationGuest>,
}
/// Where station feeds come from: the hub the host installed, else the lifecycle's.
fn feed_hub(inner: &Inner) -> Option<Arc<crate::outbound::OutboundHub>> {
    inner
        .hub
        .get()
        .cloned()
        .or_else(|| inner.lifecycle.get().and_then(|lifecycle| lifecycle.hub()))
}
/// Put a session in a station's room. Call under the state lock.
fn enter_room(
    state: &mut State,
    hub: &crate::outbound::OutboundHub,
    station: u64,
    session_id: u64,
    guest: crate::docked_services::StationGuest,
) -> Arc<crate::outbound::Feed> {
    let room = state.rooms.entry(station).or_insert_with(|| StationRoom {
        feed: hub.feed(),
        guests: std::collections::BTreeMap::new(),
    });
    room.guests.insert(session_id, guest);
    if let Some(entry) = state.sessions.get_mut(&session_id) {
        entry.room = Some(station);
    }
    Arc::clone(&room.feed)
}
/// Take a session out of its room (its feed membership ends now). Call under the
/// state lock. Returns the room's feed for the departure.
fn leave_room(state: &mut State, session_id: u64) -> Option<Arc<crate::outbound::Feed>> {
    let station = state.sessions.get_mut(&session_id)?.room.take()?;
    let room = state.rooms.get_mut(&station)?;
    room.guests.remove(&session_id);
    room.feed.unsubscribe(session_id);
    let feed = Arc::clone(&room.feed);
    if room.guests.is_empty() && room.feed.members() == 0 {
        state.rooms.remove(&station);
    }
    Some(feed)
}
struct Inner {
    capacity: usize,
    state: Mutex<State>,
    cleanup: std::sync::mpsc::SyncSender<DeferredStationCleanup>,
    changes: Arc<StationPresenceChanges>,
    memberships: Arc<StationPresenceChanges>,
    lifecycle: std::sync::OnceLock<Arc<dyn StationPresenceLifecycle>>,
    /// Where station feeds come from.
    hub: std::sync::OnceLock<Arc<crate::outbound::OutboundHub>>,
    presence_failed: std::sync::atomic::AtomicBool,
}
pub(crate) trait StationPresenceLifecycle: Send + Sync {
    fn attach(
        &self,
        handle: CharacterControlHandle,
        profile: Arc<CharacterStateSnapshot>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
    fn detach(&self, handle: CharacterControlHandle);
    /// The hub station feeds come from, when the host has not installed one.
    fn hub(&self) -> Option<Arc<crate::outbound::OutboundHub>> {
        None
    }
}
pub struct StationPresenceChanges {
    revision: std::sync::atomic::AtomicU64,
    changed: tokio::sync::Notify,
}
impl StationPresenceChanges {
    pub(crate) fn new() -> Self {
        Self {
            revision: std::sync::atomic::AtomicU64::new(0),
            changed: tokio::sync::Notify::new(),
        }
    }
    pub(crate) fn signal(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_waiters();
    }
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub(crate) async fn wait(&self, revision: u64) {
        let notified = self.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.revision() == revision {
            notified.await;
        }
    }
}

const GATE_PREPARED: usize = 0;
const GATE_CLAIMED: usize = 1;
const GATE_CANCELLED: usize = 2;
const GATE_FINISHED: usize = 3;
const GATE_PHASE_MASK: usize = 3;
const GATE_CLEANUP: usize = 4;

struct StationGateToken {
    // The low bits hold the phase; the remaining bits count queued cleanups.
    state: std::sync::atomic::AtomicUsize,
    wake: std::sync::mpsc::SyncSender<()>,
    completion: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
struct DeferredStationCleanup {
    inner: std::sync::Weak<Inner>,
    gate: Arc<StationGateToken>,
    session_id: u64,
    client_id: u64,
    marker: Arc<()>,
}

/// Use exactly one registry for a login registry and storage authority.
#[derive(Clone)]
pub struct CharacterControlRegistry {
    inner: Arc<Inner>,
}

/// Non-clone login lifetime. Dropping it revokes all associated handles.
pub struct CharacterControlSession {
    handle: CharacterControlHandle,
}

/// Cloneable capability; it does not extend the login/session lease.
#[derive(Clone)]
pub struct CharacterControlHandle {
    inner: Arc<Inner>,
    storage: Storage,
    account_id: u64,
    session_id: u64,
    client_id: u64,
    marker: Arc<()>,
}

/// A reserved profile; dropping before commit cancels the claim.
pub struct PendingCharacterSelection {
    inner: Arc<Inner>,
    slot: Arc<Slot>,
    session_id: u64,
    client_id: u64,
    marker: Arc<()>,
}

/// One pending same-character profile replacement. Its old lease remains
/// selected until ordered publication commits; dropping cancels the reservation.
pub(crate) struct PendingCharacterSwitch {
    inner: Arc<Inner>,
    old: Arc<Slot>,
    new: Option<Arc<Slot>>,
    session_id: u64,
    client_id: u64,
    marker: Arc<()>,
    committed: bool,
}

/// Selected identities captured while both affected station memberships are
/// gated. No mutex is retained by this object.
#[derive(Clone)]
pub(crate) struct StationPresenceRecipient {
    pub session_id: u64,
    pub client_id: u64,
    pub profile: Arc<CharacterStateSnapshot>,
}
pub(crate) struct StationPresenceGate {
    inner: Arc<Inner>,
    marker: Arc<StationGateToken>,
    /// The station left, the station entered, or both (a docked relocation).
    stations: Vec<u64>,
    pub recipients: Vec<StationPresenceRecipient>,
}
#[derive(Debug)]
pub(crate) struct StationPresenceBusy;
impl std::fmt::Display for StationPresenceBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("station presence is changing")
    }
}
impl std::error::Error for StationPresenceBusy {}
#[derive(Debug)]
pub(crate) struct StationPresenceUnavailable;
impl std::fmt::Display for StationPresenceUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("station presence authority unavailable")
    }
}
impl std::error::Error for StationPresenceUnavailable {}

/// Keeps one station's membership stable through the guest-list reply write.
pub(crate) struct StationGuestReadGuard {
    count: Arc<std::sync::atomic::AtomicUsize>,
    changes: Arc<StationPresenceChanges>,
    _hold: Option<crate::outbound::FeedHold>,
}
impl Drop for StationGuestReadGuard {
    fn drop(&mut self) {
        let prior = self.count.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prior > 0);
        self.changes.signal();
    }
}
impl StationPresenceGate {
    pub(crate) fn is_live(&self) -> bool {
        matches!(
            self.marker.state.load(Ordering::Acquire) & GATE_PHASE_MASK,
            GATE_PREPARED | GATE_CLAIMED
        )
    }
    /// Claim the prevalidated gate inside the SQLite transaction immediately
    /// before commit. A prior disconnect cancels it; later disconnect cleanup
    /// waits on the bounded control cleanup worker until this gate is dropped.
    pub(crate) fn claim(&self) -> Result<()> {
        self.marker
            .state
            .compare_exchange(
                GATE_PREPARED,
                GATE_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| anyhow!("station handoff was invalidated"))
    }
}
impl Drop for StationPresenceGate {
    fn drop(&mut self) {
        self.marker.state.fetch_or(GATE_FINISHED, Ordering::AcqRel);
        let _ = self.marker.wake.try_send(());
        self.inner.changes.signal();
        // Deferred cleanup keeps the gate active until its last session has
        // been removed; transient strong references do not extend the gate.
    }
}

/// A context change moves the pilot somewhere else: into a station that is not its
/// current one (a relocation or a dock), or into space, where no station is on the
/// far side (an undock, or a stargate jump, where neither side is a station and the
/// solar system changes instead; its storage commit checks that).
pub(crate) fn station_handoff_valid(current: Option<u64>, destination: Option<u64>) -> bool {
    destination.is_none_or(|station| station > 0 && Some(station) != current)
}
/// Whether a committed context change moved the pilot: its station changed (a
/// relocation, undock or dock) or its solar system did (a stargate jump, in space on
/// both sides). A ship switch moves nobody.
pub(crate) fn place_changed(old: &CharacterStateSnapshot, new: &CharacterStateSnapshot) -> bool {
    old.station_id != new.station_id || old.solar_system_id != new.solar_system_id
}
/// A corporation or role update can be durable while the pilot still has the
/// previous selected lease. Never treat a different ship or place as that update.
pub(crate) fn membership_successor(old: &CharacterStateSnapshot, new: &CharacterStateSnapshot) -> bool {
    old.account_id == new.account_id
        && old.character_id == new.character_id
        && old.name == new.name
        && !place_changed(old, new)
        && old.constellation_id == new.constellation_id
        && old.region_id == new.region_id
        && old.ship_item_id == new.ship_item_id
        && old.ship_location_id == new.ship_location_id
        && old.ship_owner_id == new.ship_owner_id
        && old.ship_type_id == new.ship_type_id
        && old.ship_quantity == new.ship_quantity
        && old.catalog_generation == new.catalog_generation
        && old.catalog_manifest_sha256 == new.catalog_manifest_sha256
        && old.context_revision < new.context_revision
        && old.data_revision < new.data_revision
}
fn station_gate_active(state: &State, station: u64) -> bool {
    state
        .station_gates
        .get(&station)
        .and_then(std::sync::Weak::upgrade)
        .is_some_and(|gate| gate.state.load(Ordering::Acquire) != GATE_FINISHED)
}

impl CharacterControlRegistry {
    pub(crate) fn presence_changes(&self) -> Arc<StationPresenceChanges> {
        Arc::clone(&self.inner.changes)
    }
    /// The hub station feeds are made from (once, before any session).
    pub(crate) fn install_outbound(&self, hub: Arc<crate::outbound::OutboundHub>) -> Result<()> {
        self.inner
            .hub
            .set(hub)
            .map_err(|_| anyhow!("station feeds already installed"))
    }
    pub(crate) fn install_presence_lifecycle(
        &self,
        lifecycle: Arc<dyn StationPresenceLifecycle>,
    ) -> Result<()> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        ensure!(
            state.sessions.is_empty(),
            "station lifecycle requires no live sessions"
        );
        self.inner
            .lifecycle
            .set(lifecycle)
            .map_err(|_| anyhow!("station lifecycle already installed"))?;
        Ok(())
    }
    /// `None` means no active selected lease for this character.
    pub fn activity(
        &self,
        storage: &Storage,
        character_id: u64,
    ) -> Result<Option<CharacterActivity>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(storage),
                "activity authority mismatch"
            );
        }
        let Some(owner) = state.owners.get(&character_id) else {
            return Ok(None);
        };
        if owner.phase.load(Ordering::Acquire) != ACTIVE {
            return Ok(None);
        }
        Ok(state
            .sessions
            .values()
            .find(|entry| {
                entry
                    .claim
                    .as_ref()
                    .is_some_and(|claim| Arc::ptr_eq(claim, owner))
            })
            .and_then(|entry| entry.activity))
    }
    /// Bounded point-in-time presence for local reports. Pending selections and
    /// revoked leases are excluded; no SQL or client/session state is exposed.
    pub(crate) fn selected_character_ids(
        &self,
        storage: &Storage,
    ) -> Result<std::collections::BTreeSet<u64>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(storage),
                "online report authority mismatch"
            );
        }
        Ok(state
            .owners
            .values()
            .filter(|slot| slot.phase.load(Ordering::Acquire) == ACTIVE)
            .map(|slot| slot.profile.character_id)
            .collect())
    }
    /// Bounded live-presence snapshot. Callers verify mutable membership facts
    /// against storage after releasing this mutex, on a blocking worker.
    pub fn selected_at_station(
        &self,
        storage: &Storage,
        request: &crate::docked_services::StationGuestRequest,
    ) -> Result<Vec<Arc<CharacterStateSnapshot>>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if self.inner.presence_failed.load(Ordering::Acquire) {
            return Err(StationPresenceUnavailable.into());
        }
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(storage),
                "presence belongs to a different authority"
            );
        }
        let caller = state
            .sessions
            .get(&request.session_id)
            .context("station guest session ended")?;
        let claim = caller
            .claim
            .as_ref()
            .context("station guest selection ended")?;
        ensure!(
            caller.client_id == request.client_id
                && claim.phase.load(Ordering::Acquire) == ACTIVE
                && claim.profile.character_id == request.character_id
                && claim.profile.account_id == request.account_id
                && claim.profile.context_revision == request.context_revision
                && claim.profile.station_id == Some(request.station_id),
            "station guest identity changed"
        );
        Ok(state
            .sessions
            .values()
            .filter_map(public_presence)
            .filter(|profile| profile.station_id == Some(request.station_id))
            .cloned()
            .collect())
    }
    /// Atomically fence a verified station read before collecting its selected
    /// occupants. The returned token must survive the complete RPC write.
    /// The station's guests now, and a guard that keeps every later arrival or
    /// departure behind the reply carrying them (and relocations out) until the
    /// reply is written.
    pub(crate) fn reserve_station_guest_read(
        &self,
        storage: &Storage,
        request: &crate::docked_services::StationGuestRequest,
    ) -> Result<(Vec<crate::docked_services::StationGuest>, StationGuestReadGuard)> {
        if self.inner.presence_failed.load(Ordering::Acquire) {
            return Err(StationPresenceUnavailable.into());
        }
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if self.inner.presence_failed.load(Ordering::Acquire) {
            return Err(StationPresenceUnavailable.into());
        }
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(storage),
                "presence belongs to a different authority"
            );
        }
        let caller = state
            .sessions
            .get(&request.session_id)
            .context("station guest session ended")?;
        let claim = caller
            .claim
            .as_ref()
            .context("station guest selection ended")?;
        ensure!(
            caller.client_id == request.client_id
                && claim.phase.load(Ordering::Acquire) == ACTIVE
                && claim.profile.character_id == request.character_id
                && claim.profile.account_id == request.account_id
                && claim.profile.context_revision == request.context_revision
                && claim.profile.station_id == Some(request.station_id),
            "station guest identity changed"
        );
        if station_gate_active(&state, request.station_id) {
            // A pilot is being moved into or out of this station; the caller waits.
            return Err(StationPresenceBusy.into());
        }
        let counter = Arc::clone(
            state
                .station_readers
                .entry(request.station_id)
                .or_insert_with(|| Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        // Only guests whose presence is public now (a session closing between its
        // departure and its removal is already out of the room). A host without
        // station feeds has no rooms.
        let (guests, hold) = match state.rooms.get(&request.station_id) {
            Some(room) => {
                // One row per pilot, even while a pilot who logged in again has
                // its old session still leaving.
                let mut seen = std::collections::BTreeSet::new();
                let guests: Vec<crate::docked_services::StationGuest> = room
                    .guests
                    .iter()
                    .filter(|(session, _)| {
                        state
                            .sessions
                            .get(session)
                            .and_then(public_presence)
                            .is_some_and(|profile| profile.station_id == Some(request.station_id))
                    })
                    .map(|(_, guest)| *guest)
                    .filter(|guest| seen.insert(guest.character_id))
                    .collect();
                (guests, Some(room.feed.hold(request.session_id)?))
            }
            None => (Vec::new(), None),
        };
        counter.fetch_add(1, Ordering::AcqRel);
        Ok((
            guests,
            StationGuestReadGuard {
                count: counter,
                changes: Arc::clone(&self.inner.changes),
                _hold: hold,
            },
        ))
    }
    pub fn new(capacity: usize) -> Result<Self> {
        ensure!(
            capacity > 0,
            "invalid character control capacity"
        );
        let (cleanup, receiver) = std::sync::mpsc::sync_channel::<DeferredStationCleanup>(capacity);
        std::thread::Builder::new()
            .name("station-control-cleanup".into())
            .spawn(move || {
                while let Ok(task) = receiver.recv() {
                    if task.gate.state.load(Ordering::Acquire) & GATE_PHASE_MASK == GATE_CLAIMED
                        && let Ok(mut completion) = task.gate.completion.lock()
                        && let Some(completion) = completion.take()
                    {
                        let _ = completion.recv();
                    }
                    if let Some(inner) = task.inner.upgrade() {
                        if let Ok(mut state) = inner.state.lock() {
                            finish_control_session(
                                &mut state,
                                task.session_id,
                                task.client_id,
                                &task.marker,
                            );
                            task.gate.state.fetch_sub(GATE_CLEANUP, Ordering::AcqRel);
                        } else {
                            inner.presence_failed.store(true, Ordering::Release);
                        }
                        inner.changes.signal();
                        inner.memberships.signal();
                    }
                }
            })?;
        Ok(Self {
            inner: Arc::new(Inner {
                capacity,
                state: Mutex::new(State {
                    authority: None,
                    sessions: HashMap::with_capacity(capacity),
                    owners: HashMap::with_capacity(capacity),
                    station_gates: HashMap::new(),
                    station_readers: HashMap::new(),
                    rooms: HashMap::new(),
                }),
                cleanup,
                changes: Arc::new(StationPresenceChanges::new()),
                memberships: Arc::new(StationPresenceChanges::new()),
                lifecycle: std::sync::OnceLock::new(),
                hub: std::sync::OnceLock::new(),
                presence_failed: std::sync::atomic::AtomicBool::new(false),
            }),
        })
    }

    /// Register a real authenticated login. The caller must supply the exact
    /// authority and identity obtained from its owning login registry.
    pub fn register(
        &self,
        storage: Storage,
        account_id: u64,
        session_id: u64,
        client_id: u64,
    ) -> Result<CharacterControlSession> {
        ensure!(
            [account_id, session_id, client_id]
                .into_iter()
                .all(|id| id > 0 && id <= i64::MAX as u64),
            "invalid character control identity"
        );
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(&storage),
                "character control authority mismatch"
            );
        }
        ensure!(
            state.sessions.len() < self.inner.capacity,
            "character control capacity reached"
        );
        ensure!(
            !state.sessions.contains_key(&session_id)
                && !state.sessions.values().any(|s| s.client_id == client_id),
            "character control identity already registered"
        );
        if state.authority.is_none() {
            state.authority = Some(storage.clone());
        }
        let marker = Arc::new(());
        state.sessions.insert(
            session_id,
            SessionEntry {
                client_id,
                marker: Arc::clone(&marker),
                claim: None,
                switching: false,
                activity: None,
                closing: false,
                committed_presence: None,
                recent_presence_guard: None,
                presence_announced: false,
                room: None,
            },
        );
        Ok(CharacterControlSession {
            handle: CharacterControlHandle {
                inner: Arc::clone(&self.inner),
                storage,
                account_id,
                session_id,
                client_id,
                marker,
            },
        })
    }
}

impl CharacterControlSession {
    pub fn handle(&self) -> CharacterControlHandle {
        self.handle.clone()
    }

    /// Returns only a committed snapshot; a pending claim is not active.
    pub fn active(&self) -> Result<Option<Arc<CharacterStateSnapshot>>> {
        let state = self
            .handle
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let session = matching_session(
            &state,
            self.handle.session_id,
            self.handle.client_id,
            &self.handle.marker,
        )?;
        Ok(session
            .claim
            .as_ref()
            .filter(|slot| slot.phase.load(Ordering::Acquire) == ACTIVE)
            .map(|slot| Arc::clone(&slot.profile)))
    }
}

impl CharacterControlHandle {
    pub(crate) fn session_id(&self) -> u64 {
        self.session_id
    }
    pub(crate) fn client_id(&self) -> u64 {
        self.client_id
    }
    pub(crate) fn presence_lifecycle(&self) -> Option<Arc<dyn StationPresenceLifecycle>> {
        self.inner.lifecycle.get().cloned()
    }
    pub(crate) fn presence_changes(&self) -> Arc<StationPresenceChanges> {
        Arc::clone(&self.inner.changes)
    }
    pub(crate) fn presence_memberships(&self) -> Arc<StationPresenceChanges> {
        Arc::clone(&self.inner.memberships)
    }
    /// Publish this pilot's arrival in (or departure from) their station: the room
    /// and its feed change together, under the presence lock, so every guest list
    /// read and every arrival or departure are in one exact order. `recipient` is
    /// the arriving pilot's own selected lease: it joins the feed just after its
    /// own arrival, as it never receives that one.
    pub(crate) fn publish_station_presence(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        entering: bool,
        guest: crate::docked_services::StationGuest,
        event: &crate::outbound::PreparedFeedEvent,
        recipient: Option<crate::chat::ChatRecipient>,
    ) -> Result<()> {
        // A pilot in space is no station's guest: there is nothing to publish. Its
        // presence steps are still done: entering marks the presence announced,
        // which selection attachment waits for; leaving ends the control session,
        // as a docked departure does, so the pilot can log in again.
        let Some(station) = expected.station_id else {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("character control unavailable"))?;
            let entry = state
                .sessions
                .get_mut(&self.session_id)
                .context("station session ended")?;
            let claimed = entry.claim.as_ref().is_some_and(|claim| {
                Arc::ptr_eq(
                    entry.committed_presence.as_ref().map_or(&claim.profile, |p| &p.profile),
                    expected,
                )
            });
            ensure!(
                entry.client_id == self.client_id
                    && Arc::ptr_eq(&entry.marker, &self.marker)
                    && claimed
                    && if entering {
                        !entry.closing
                    } else {
                        entry.closing && entry.presence_announced
                    },
                "space presence identity changed"
            );
            if entering {
                entry.presence_announced = true;
            } else {
                finish_control_session(&mut state, self.session_id, self.client_id, &self.marker);
            }
            self.inner.changes.signal();
            self.inner.memberships.signal();
            return Ok(());
        };
        let hub = feed_hub(&self.inner).context("station feeds are not installed")?;
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let entry = state
            .sessions
            .get(&self.session_id)
            .context("station session ended")?;
        let claim = entry.claim.as_ref().context("station selection ended")?;
        let profile = entry
            .committed_presence
            .as_ref()
            .map_or(&claim.profile, |p| &p.profile);
        ensure!(
            entry.client_id == self.client_id
                && Arc::ptr_eq(&entry.marker, &self.marker)
                && Arc::ptr_eq(profile, expected)
                && guest.character_id == expected.character_id
                && if entering {
                    claim.phase.load(Ordering::Acquire) == ACTIVE
                        && !entry.closing
                        && !entry.presence_announced
                } else {
                    entry.closing && entry.presence_announced
                },
            "station presence identity changed"
        );
        if station_gate_active(&state, station) {
            // Another pilot is being moved into or out of this station.
            return Err(StationPresenceBusy.into());
        }
        if entering {
            let feed = enter_room(&mut state, &hub, station, self.session_id, guest);
            feed.append(event)?;
            if let Some(recipient) = &recipient {
                feed.subscribe(recipient)?;
            }
            state
                .sessions
                .get_mut(&self.session_id)
                .expect("validated session")
                .presence_announced = true;
        } else {
            if let Some(feed) = leave_room(&mut state, self.session_id) {
                // A pilot who logged in again is still docked here through the
                // newer session: the old one leaving is not a departure.
                let still_here = state.rooms.get(&station).is_some_and(|room| {
                    room.guests.values().any(|g| g.character_id == expected.character_id)
                });
                if !still_here {
                    feed.append(event)?;
                }
            }
            finish_control_session(&mut state, self.session_id, self.client_id, &self.marker);
        }
        self.inner.changes.signal();
        self.inner.memberships.signal();
        Ok(())
    }
    pub(crate) fn fail_presence(&self) {
        let _guard = self.inner.state.lock();
        self.inner.presence_failed.store(true, Ordering::Release);
        self.inner.changes.signal();
        self.inner.memberships.signal();
    }
    pub(crate) fn closing_presence(
        &self,
    ) -> Result<(
        Arc<CharacterStateSnapshot>,
        Option<Arc<CharacterPublicationGuard>>,
    )> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let entry = state
            .sessions
            .get(&self.session_id)
            .context("station session ended")?;
        ensure!(
            entry.client_id == self.client_id
                && Arc::ptr_eq(&entry.marker, &self.marker)
                && entry.closing,
            "station closing session changed"
        );
        let profile = public_presence(entry).context("station presence ended")?;
        let guard = entry
            .committed_presence
            .as_ref()
            .and_then(|p| p.guard.clone())
            .or_else(|| {
                entry
                    .recent_presence_guard
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
            });
        Ok((Arc::clone(profile), guard))
    }

    /// Keep the closing lease until its last in-space sample has been saved,
    /// while allowing that write to advance the character's data revision.
    pub(crate) fn release_space_departure_fence(&self, expected: &Arc<CharacterStateSnapshot>) -> Result<()> {
        let mut state = self.inner.state.lock().map_err(|_| anyhow!("character control unavailable"))?;
        let entry = state.sessions.get_mut(&self.session_id).context("space session ended")?;
        ensure!(entry.client_id == self.client_id && Arc::ptr_eq(&entry.marker, &self.marker)
            && entry.closing && expected.is_in_space()
            && public_presence(entry).is_some_and(|profile| Arc::ptr_eq(profile, expected)), "space departure changed");
        let guard = entry.committed_presence.as_mut().and_then(|presence| presence.guard.take());
        entry.recent_presence_guard = None;
        drop(state);
        drop(guard);
        Ok(())
    }
    /// Take a short single-station admission fence for ordinary attach/logout.
    /// Store a client report only while this exact selected snapshot is live.
    pub fn set_activity(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        activity: CharacterActivity,
    ) -> Result<()> {
        ensure!(
            activity.observed_filetime > 0
                && activity
                    .reported_idle_seconds
                    .checked_mul(10_000_000)
                    .is_some_and(|v| v <= activity.observed_filetime),
            "invalid activity time"
        );
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
        ensure!(
            session
                .claim
                .as_ref()
                .is_some_and(|slot| slot.phase.load(Ordering::Acquire) == ACTIVE
                    && Arc::ptr_eq(&slot.profile, expected)),
            "activity lease changed"
        );
        state
            .sessions
            .get_mut(&self.session_id)
            .expect("validated session")
            .activity = Some(activity);
        Ok(())
    }
    pub(crate) fn selection_attachment_fenced(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
    ) -> Result<bool> {
        let slot = {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("character control unavailable"))?;
            let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
            let slot = session.claim.as_ref().context("selected character ended")?;
            ensure!(
                slot.phase.load(Ordering::Acquire) == ACTIVE
                    && Arc::ptr_eq(&slot.profile, expected),
                "selected character changed before attachment"
            );
            Arc::clone(slot)
        };
        let fenced = slot
            .publication
            .lock()
            .map_err(|_| anyhow!("selection publication unavailable"))?
            .is_some();
        Ok(fenced)
    }
    /// Release the initial selection fence only after its exact outbound/chat
    /// binding has been installed. Guard drop enqueues release without SQL.
    pub(crate) fn finish_selection_attachment(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
    ) -> Result<()> {
        let slot = {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("character control unavailable"))?;
            let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
            let slot = session.claim.as_ref().context("selected character ended")?;
            ensure!(
                slot.phase.load(Ordering::Acquire) == ACTIVE
                    && Arc::ptr_eq(&slot.profile, expected),
                "selected character changed before attachment"
            );
            let slot = Arc::clone(slot);
            let entry = state
                .sessions
                .get_mut(&self.session_id)
                .expect("validated session");
            if self.inner.lifecycle.get().is_some() {
                ensure!(entry.presence_announced, "station arrival not published");
            } else {
                entry.presence_announced = true;
            }
            slot
        };
        let guard = slot
            .publication
            .lock()
            .map_err(|_| anyhow!("selection publication unavailable"))?
            .take();
        drop(guard);
        self.inner.changes.signal();
        self.inner.memberships.signal();
        Ok(())
    }
    pub(crate) fn begin_ship_switch(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
    ) -> Result<PendingCharacterSwitch> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
        let old = session.claim.as_ref().context("selected character ended")?;
        ensure!(
            !session.switching
                && old.phase.load(Ordering::Acquire) == ACTIVE
                && Arc::ptr_eq(&old.profile, expected),
            "selected character switch unavailable"
        );
        if old.profile.station_id.is_some_and(|station| station_gate_active(&state, station)) {
            return Err(StationPresenceBusy.into());
        }
        let old = Arc::clone(old);
        state
            .sessions
            .get_mut(&self.session_id)
            .expect("validated session")
            .switching = true;
        Ok(PendingCharacterSwitch {
            inner: Arc::clone(&self.inner),
            old,
            new: None,
            session_id: self.session_id,
            client_id: self.client_id,
            marker: Arc::clone(&self.marker),
            committed: false,
        })
    }
    /// Reserve the same exclusive selected-character handoff for a real
    /// station relocation. Its destination is checked separately below.
    /// A move that changes the pilot's station: a docked relocation (station to
    /// station), an undock (destination None) or a dock (from space).
    pub(crate) fn begin_docked_relocation(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        destination: Option<u64>,
    ) -> Result<(PendingCharacterSwitch, StationPresenceGate)> {
        if self.inner.presence_failed.load(Ordering::Acquire) {
            return Err(StationPresenceUnavailable.into());
        }
        ensure!(
            station_handoff_valid(expected.station_id, destination),
            "invalid station handoff"
        );
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        if self.inner.presence_failed.load(Ordering::Acquire) {
            return Err(StationPresenceUnavailable.into());
        }
        let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
        let old = session.claim.as_ref().context("selected character ended")?;
        ensure!(
            !session.switching
                && old.phase.load(Ordering::Acquire) == ACTIVE
                && Arc::ptr_eq(&old.profile, expected),
            "selected station handoff unavailable"
        );
        let old = Arc::clone(old);
        let stations: Vec<u64> = expected.station_id.into_iter().chain(destination).collect();
        ensure!(
            stations
                .iter()
                .all(|station| !station_gate_active(&state, *station)),
            "station handoff already active"
        );
        ensure!(
            stations.iter().all(|station| state
                .station_readers
                .get(station)
                .is_none_or(|count| count.load(Ordering::Acquire) == 0)),
            "station guest replies are in flight"
        );
        let mut recipients = Vec::new();
        for (session_id, entry) in &state.sessions {
            // The moving pilot is always one: docking from space, it is in no
            // station room yet.
            if let Some(claim) = &entry.claim
                && (*session_id == self.session_id
                    || entry
                        .committed_presence
                        .as_ref()
                        .map_or(&claim.profile, |p| &p.profile)
                        .station_id
                        .is_some_and(|station| stations.contains(&station)))
            {
                ensure!(
                    claim.phase.load(Ordering::Acquire) == ACTIVE && !entry.switching,
                    "station selection or switch in progress"
                );
                ensure!(
                    claim
                        .publication
                        .try_lock()
                        .map_err(|_| anyhow!("station attachment in progress"))?
                        .is_none(),
                    "station attachment in progress"
                );
                recipients.push(StationPresenceRecipient {
                    session_id: *session_id,
                    client_id: entry.client_id,
                    profile: Arc::clone(
                        entry
                            .committed_presence
                            .as_ref()
                            .map_or(&claim.profile, |p| &p.profile),
                    ),
                });
            }
        }
        // Forget finished handoffs once there are more than sessions (each live
        // handoff belongs to one session).
        if state.station_gates.len() > self.inner.capacity {
            state
                .station_gates
                .retain(|_, marker| marker.upgrade().is_some());
        }
        let (wake, completion) = std::sync::mpsc::sync_channel(1);
        let marker = Arc::new(StationGateToken {
            state: std::sync::atomic::AtomicUsize::new(GATE_PREPARED),
            wake,
            completion: Mutex::new(Some(completion)),
        });
        for &station in &stations {
            state.station_gates.insert(station, Arc::downgrade(&marker));
        }
        state
            .sessions
            .get_mut(&self.session_id)
            .expect("validated session")
            .switching = true;
        Ok((
            PendingCharacterSwitch {
                inner: Arc::clone(&self.inner),
                old,
                new: None,
                session_id: self.session_id,
                client_id: self.client_id,
                marker: Arc::clone(&self.marker),
                committed: false,
            },
            StationPresenceGate {
                inner: Arc::clone(&self.inner),
                marker,
                stations,
                recipients,
            },
        ))
    }
    /// Blocking: invoke on the shared bounded worker. Ownership and all
    /// persisted ship/wallet invariants are read from this handle's authority.
    pub fn reserve(&self, character_id: u64) -> Result<PendingCharacterSelection> {
        {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("character control unavailable"))?;
            let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
            ensure!(
                session.claim.is_none(),
                "session already has character control"
            );
            ensure!(
                !state.owners.contains_key(&character_id),
                "character already controlled"
            );
        }
        let (profile, publication) = self
            .storage
            .reserve_character_selection_publication(self.account_id, character_id)?;
        let profile = Arc::new(profile);
        let slot = Arc::new(Slot {
            profile,
            phase: AtomicU8::new(PENDING),
            publication: Mutex::new(Some(publication)),
        });
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
        ensure!(
            session.claim.is_none(),
            "session already has character control"
        );
        ensure!(
            !state.owners.contains_key(&character_id),
            "character already controlled"
        );
        // Another pilot's arrival or departure is being published to this
        // station: the caller waits for it (`presence_changes`) and tries again.
        if slot
            .profile
            .station_id
            .is_some_and(|station| station_gate_active(&state, station))
        {
            return Err(StationPresenceBusy.into());
        }
        state.owners.insert(character_id, Arc::clone(&slot));
        state
            .sessions
            .get_mut(&self.session_id)
            .expect("validated session")
            .claim = Some(Arc::clone(&slot));
        Ok(PendingCharacterSelection {
            inner: Arc::clone(&self.inner),
            slot,
            session_id: self.session_id,
            client_id: self.client_id,
            marker: Arc::clone(&self.marker),
        })
    }
}

impl PendingCharacterSwitch {
    pub(crate) fn set_relocated_profile(
        &mut self,
        profile: Arc<CharacterStateSnapshot>,
    ) -> Result<()> {
        self.set_moved_profile(profile, false)
    }

    pub(crate) fn set_revived_profile(&mut self, profile: Arc<CharacterStateSnapshot>) -> Result<()> {
        self.set_moved_profile(profile, true)
    }

    fn set_moved_profile(&mut self, profile: Arc<CharacterStateSnapshot>, revive: bool) -> Result<()> {
        let old = &self.old.profile;
        let hull = if revive {
            old.is_in_space() && profile.is_docked() && profile.ship_item_id != old.ship_item_id
                && old.ship_type_id == crucysian_storage::docked_capsule::CAPSULE_TYPE
        } else {
            profile.ship_item_id == old.ship_item_id
        };
        ensure!(
            self.new.is_none()
                && profile.account_id == old.account_id
                && profile.character_id == old.character_id
                && place_changed(old, &profile)
                && hull
                && profile.ship_location_id == profile.station_id.unwrap_or(profile.solar_system_id)
                && profile.ship_owner_id == old.ship_owner_id
                && profile.ship_type_id == old.ship_type_id
                && profile.catalog_generation == old.catalog_generation
                && profile.catalog_manifest_sha256 == old.catalog_manifest_sha256
                && profile.context_revision
                    == old
                        .context_revision
                        .checked_add(1)
                        .context("context revision overflow")?
                && profile.data_revision > old.data_revision,
            "invalid selected station relocation"
        );
        self.new = Some(Arc::new(Slot {
            profile,
            phase: AtomicU8::new(PENDING),
            publication: Mutex::new(None),
        }));
        Ok(())
    }
    /// Adopt membership facts another session committed for this pilot. Several may
    /// have landed since this session last looked, so the revision only has to advance.
    pub(crate) fn set_external_profile(
        &mut self, profile: Arc<CharacterStateSnapshot>,
    ) -> Result<()> {
        let old = &self.old.profile;
        ensure!(self.new.is_none() && membership_successor(old, &profile),
            "invalid external membership replacement");
        self.new = Some(Arc::new(Slot { profile, phase: AtomicU8::new(PENDING),
            publication: Mutex::new(None) }));
        Ok(())
    }
    pub(crate) fn set_corporation_profile(
        &mut self, profile: Arc<CharacterStateSnapshot>,
    ) -> Result<()> {
        let old = &self.old.profile;
        ensure!(self.new.is_none()
            && profile.account_id == old.account_id
            && profile.character_id == old.character_id
            && profile.corporation_id != old.corporation_id
            && profile.station_id == old.station_id
            && profile.solar_system_id == old.solar_system_id
            && profile.constellation_id == old.constellation_id
            && profile.region_id == old.region_id
            && profile.ship_item_id == old.ship_item_id
            && profile.ship_owner_id == old.ship_owner_id
            && profile.ship_location_id == old.ship_location_id
            && profile.ship_type_id == old.ship_type_id
            && profile.ship_quantity == old.ship_quantity
            && profile.catalog_generation == old.catalog_generation
            && profile.catalog_manifest_sha256 == old.catalog_manifest_sha256
            && profile.context_revision == old.context_revision.checked_add(1)
                .context("corporation context overflow")?
            && profile.data_revision > old.data_revision,
            "invalid selected corporation replacement");
        self.new = Some(Arc::new(Slot { profile, phase: AtomicU8::new(PENDING),
            publication: Mutex::new(None) }));
        Ok(())
    }
    pub(crate) fn set_profile(&mut self, profile: Arc<CharacterStateSnapshot>) -> Result<()> {
        let old = &self.old.profile;
        ensure!(
            self.new.is_none()
                && profile.account_id == old.account_id
                && profile.character_id == old.character_id
                && profile.station_id == old.station_id
                && profile.ship_item_id != old.ship_item_id
                && profile.context_revision
                    == old
                        .context_revision
                        .checked_add(1)
                        .context("context revision overflow")?
                && profile.data_revision > old.data_revision,
            "invalid selected ship replacement"
        );
        self.new = Some(Arc::new(Slot {
            profile,
            phase: AtomicU8::new(PENDING),
            publication: Mutex::new(None),
        }));
        Ok(())
    }
    /// Called only after the entire ordered response has been written.
    pub(crate) fn commit_switch(&mut self) -> Result<()> {
        self.commit_checked(false, None)
    }
    pub(crate) fn commit_membership(&mut self, guest: crate::docked_services::StationGuest) -> Result<()> {
        self.commit_checked(false, Some(guest))
    }
    /// Install the shared durable presence immediately after SQLite commits,
    /// before releasing the short station gate and publishing peer events.
    pub(crate) fn publish_committed_presence(
        &mut self,
        gate: &StationPresenceGate,
        guard: Arc<CharacterPublicationGuard>,
    ) -> Result<()> {
        let new = self.new.as_ref().context("station profile unavailable")?;
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        ensure!(
            Arc::ptr_eq(&gate.inner, &self.inner)
                && gate.marker.state.load(Ordering::Acquire) & GATE_PHASE_MASK == GATE_CLAIMED
                && self.old.profile.station_id.is_none_or(|station| gate.stations.contains(&station))
                && new.profile.station_id.is_none_or(|station| gate.stations.contains(&station))
                && gate.stations.iter().all(|station| state
                    .station_gates
                    .get(station)
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|v| Arc::ptr_eq(&v, &gate.marker))),
            "station handoff guard invalidated"
        );
        self.install_committed_presence(&mut state, new, guard, false)
    }

    /// In-space hull loss also has a durable replacement before its session
    /// frame is written. Disconnect cleanup must use that capsule's profile.
    pub(crate) fn publish_committed_space_switch(&mut self, guard: Arc<CharacterPublicationGuard>) -> Result<()> {
        let new = self.new.as_ref().context("space switch profile unavailable")?;
        ensure!(new.profile.is_in_space() && self.old.profile.is_in_space()
            && !place_changed(&self.old.profile, &new.profile), "invalid committed space switch");
        let mut state = self.inner.state.lock().map_err(|_| anyhow!("character control unavailable"))?;
        self.install_committed_presence(&mut state, new, guard, true)
    }

    fn install_committed_presence(&self, state: &mut State, new: &Arc<Slot>, guard: Arc<CharacterPublicationGuard>, visible: bool) -> Result<()> {
        let session = state
            .sessions
            .get_mut(&self.session_id)
            .context("station session ended")?;
        ensure!(
            session.client_id == self.client_id
                && Arc::ptr_eq(&session.marker, &self.marker)
                && session.switching
                && session
                    .claim
                    .as_ref()
                    .is_some_and(|slot| Arc::ptr_eq(slot, &self.old))
                && session.committed_presence.is_none(),
            "station presence changed"
        );
        session.committed_presence = Some(CommittedPresence {
            profile: Arc::clone(&new.profile),
            guard: Some(guard),
            visible,
        });
        Ok(())
    }
    /// Expose the committed destination only while its guest events are
    /// reserved and the short station gate still fences roster reads. `arriving`
    /// is the pilot's own guest entry, used when it had no room (docking from space).
    pub(crate) fn publish_guest_presence(
        &mut self,
        gate: &StationPresenceGate,
        arriving: Option<crate::docked_services::StationGuest>,
    ) -> Result<()> {
        let new = self.new.as_ref().context("station profile unavailable")?;
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        ensure!(
            Arc::ptr_eq(&gate.inner, &self.inner)
                && gate.marker.state.load(Ordering::Acquire) & GATE_PHASE_MASK == GATE_CLAIMED
                && gate.stations.iter().all(|station| state
                    .station_gates
                    .get(station)
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|v| Arc::ptr_eq(&v, &gate.marker))),
            "station handoff guard invalidated"
        );
        let session = state
            .sessions
            .get_mut(&self.session_id)
            .context("station session ended")?;
        ensure!(
            !session.closing
                && session.client_id == self.client_id
                && Arc::ptr_eq(&session.marker, &self.marker),
            "station session ended before guest publication"
        );
        let presence = session
            .committed_presence
            .as_mut()
            .context("station presence unavailable")?;
        ensure!(
            Arc::ptr_eq(&presence.profile, &new.profile) && !presence.visible,
            "station presence changed"
        );
        presence.visible = true;
        // The pilot is now a guest of the destination: its old room's feed ends at
        // its sealed transition, the new one's starts now (held until its session
        // change). The relocation's own departure and arrival go to the observers
        // the station gate collected.
        let character = new.profile.character_id;
        let destination = new.profile.station_id;
        if let Some(hub) = feed_hub(&self.inner) {
            let guest = state
                .sessions
                .get(&self.session_id)
                .and_then(|entry| entry.room)
                .and_then(|station| state.rooms.get(&station))
                .and_then(|room| room.guests.get(&self.session_id).copied())
                .or(arriving);
            leave_room(&mut state, self.session_id);
            // Undocked, the pilot is in no room at all.
            if let (Some(guest), Some(destination)) = (guest, destination) {
                let feed = enter_room(&mut state, &hub, destination, self.session_id, guest);
                if let Some(recipient) = hub.selected_recipient(self.session_id, self.client_id, character) {
                    feed.subscribe(&recipient)?;
                }
            }
        }
        Ok(())
    }
    /// Activate the RPC lease after its ordered session-change write.
    pub(crate) fn commit_docked_relocation(&mut self) -> Result<()> {
        self.commit_checked(true, None)
    }
    fn commit_checked(&mut self, relocated: bool, guest: Option<crate::docked_services::StationGuest>) -> Result<()> {
        let new = self
            .new
            .as_ref()
            .context("ship switch profile unavailable")?;
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("character control unavailable"))?;
        let session = matching_session(&state, self.session_id, self.client_id, &self.marker)?;
        if relocated {
            ensure!(
                place_changed(&self.old.profile, &new.profile)
                    && session
                        .committed_presence
                        .as_ref()
                        .is_some_and(|p| p.visible && Arc::ptr_eq(&p.profile, &new.profile)),
                "committed station presence unavailable"
            );
        } else {
            ensure!(
                !place_changed(&self.old.profile, &new.profile)
                    && session.committed_presence.as_ref().is_none_or(|p| p.visible && Arc::ptr_eq(&p.profile, &new.profile)),
                "unexpected station presence"
            );
        }
        ensure!(
            session.switching
                && session
                    .claim
                    .as_ref()
                    .is_some_and(|slot| Arc::ptr_eq(slot, &self.old))
                && state
                    .owners
                    .get(&self.old.profile.character_id)
                    .is_some_and(|slot| Arc::ptr_eq(slot, &self.old)),
            "ship switch lease changed"
        );
        if let Some(guest) = guest {
            ensure!(
                guest.character_id == new.profile.character_id
                    && guest.corporation_id == new.profile.corporation_id,
                "station membership identity changed"
            );
            if let Some(announced) = session.room
                .and_then(|id| state.rooms.get_mut(&id))
                .and_then(|room| room.guests.get_mut(&self.session_id))
            {
                *announced = guest;
            }
        }
        self.old.phase.store(CANCELLED, Ordering::Release);
        new.phase.store(ACTIVE, Ordering::Release);
        state
            .owners
            .insert(new.profile.character_id, Arc::clone(new));
        let session = state
            .sessions
            .get_mut(&self.session_id)
            .expect("validated session");
        session.claim = Some(Arc::clone(new));
        session.recent_presence_guard = session
            .committed_presence
            .take()
            .and_then(|p| p.guard.as_ref().map(Arc::downgrade));
        session.switching = false;
        self.committed = true;
        self.inner.changes.signal();
        self.inner.memberships.signal();
        Ok(())
    }
}
impl Drop for PendingCharacterSwitch {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut state) = self.inner.state.lock()
            && let Some(session) = state.sessions.get_mut(&self.session_id)
            && session.client_id == self.client_id
            && Arc::ptr_eq(&session.marker, &self.marker)
            && session.committed_presence.is_none()
            && session
                .claim
                .as_ref()
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.old))
        {
            session.switching = false;
            self.inner.changes.signal();
        }
    }
}

impl PendingCharacterSelection {
    pub fn profile(&self) -> &CharacterStateSnapshot {
        &self.slot.profile
    }
}

fn matching_session<'a>(
    state: &'a State,
    session_id: u64,
    client_id: u64,
    marker: &Arc<()>,
) -> Result<&'a SessionEntry> {
    let session = state
        .sessions
        .get(&session_id)
        .ok_or_else(|| anyhow!("character control session is no longer active"))?;
    ensure!(
        session.client_id == client_id && Arc::ptr_eq(&session.marker, marker),
        "character control session is no longer active"
    );
    ensure!(
        !session.closing,
        "character control session is no longer active"
    );
    Ok(session)
}

impl ReplyCommit for PendingCharacterSelection {
    #[allow(unused_mut)]
    fn commit(self: Box<Self>) {
        // A poisoned registry remains failed closed; never resurrect a lease.
        if let Ok(mut state) = self.inner.state.lock()
            && let Some(session) = state.sessions.get(&self.session_id)
            && session.client_id == self.client_id
            && Arc::ptr_eq(&session.marker, &self.marker)
            && session
                .claim
                .as_ref()
                .is_some_and(|claim| Arc::ptr_eq(claim, &self.slot))
            && state
                .owners
                .get(&self.slot.profile.character_id)
                .is_some_and(|owner| Arc::ptr_eq(owner, &self.slot))
        {
            let activated = self
                .slot
                .phase
                .compare_exchange(PENDING, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
            if activated {
                state
                    .sessions
                    .get_mut(&self.session_id)
                    .expect("validated session")
                    .activity = Some(CharacterActivity {
                    afk: false,
                    reported_idle_seconds: 0,
                    observed_filetime: 0,
                });
            }
        }
    }
}

impl Drop for PendingCharacterSelection {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock()
            && self.slot.phase.load(Ordering::Acquire) == PENDING
        {
            release_slot(&mut state, self.session_id, self.client_id, &self.slot);
        }
    }
}

impl Drop for CharacterControlSession {
    fn drop(&mut self) {
        if let Ok(mut state) = self.handle.inner.state.lock()
            && state
                .sessions
                .get(&self.handle.session_id)
                .is_some_and(|s| {
                    s.client_id == self.handle.client_id
                        && Arc::ptr_eq(&s.marker, &self.handle.marker)
                })
        {
            if let Some(lifecycle) = self.handle.inner.lifecycle.get().cloned()
                && state
                    .sessions
                    .get(&self.handle.session_id)
                    .and_then(public_presence)
                    .is_some()
            {
                let station = public_presence(
                    state
                        .sessions
                        .get(&self.handle.session_id)
                        .expect("validated session"),
                )
                .expect("validated presence")
                .station_id;
                if let Some(gate) = station
                    .and_then(|station| state.station_gates.get(&station))
                    .and_then(std::sync::Weak::upgrade)
                {
                    let _ = gate.state.compare_exchange(
                        GATE_PREPARED,
                        GATE_CANCELLED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                state
                    .sessions
                    .get_mut(&self.handle.session_id)
                    .expect("validated session")
                    .closing = true;
                self.handle.inner.changes.signal();
                self.handle.inner.memberships.signal();
                drop(state);
                lifecycle.detach(self.handle.clone());
                return;
            }
            if let Some(gate) = state
                .sessions
                .get(&self.handle.session_id)
                .and_then(|entry| {
                    entry.claim.as_ref().map(|claim| {
                        entry
                            .committed_presence
                            .as_ref()
                            .map_or(&claim.profile, |p| &p.profile)
                    })
                })
                .and_then(|profile| {
                    profile
                        .station_id
                        .and_then(|station| state.station_gates.get(&station))
                })
                .and_then(std::sync::Weak::upgrade)
            {
                match gate.state.compare_exchange(
                    GATE_PREPARED,
                    GATE_CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Err(value) if value & GATE_PHASE_MASK == GATE_CLAIMED => {
                        // Atomically win against gate completion before queuing
                        // cleanup, so readers never observe a finished empty gate.
                        if gate
                            .state
                            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                                (value & GATE_PHASE_MASK == GATE_CLAIMED)
                                    .then(|| value + GATE_CLEANUP)
                            })
                            .is_err()
                        {
                            finish_control_session(
                                &mut state,
                                self.handle.session_id,
                                self.handle.client_id,
                                &self.handle.marker,
                            );
                            self.handle.inner.changes.signal();
                            self.handle.inner.memberships.signal();
                            return;
                        }
                        state
                            .sessions
                            .get_mut(&self.handle.session_id)
                            .expect("validated session")
                            .closing = true;
                        let task = DeferredStationCleanup {
                            inner: Arc::downgrade(&self.handle.inner),
                            gate,
                            session_id: self.handle.session_id,
                            client_id: self.handle.client_id,
                            marker: Arc::clone(&self.handle.marker),
                        };
                        // At most one queued cleanup per still-registered session;
                        // the channel has the registry's entire session capacity.
                        self.handle
                            .inner
                            .cleanup
                            .try_send(task)
                            .expect("station cleanup worker unavailable");
                        return;
                    }
                    _ => {}
                }
            }
            finish_control_session(
                &mut state,
                self.handle.session_id,
                self.handle.client_id,
                &self.handle.marker,
            );
            self.handle.inner.changes.signal();
            self.handle.inner.memberships.signal();
        }
    }
}

fn finish_control_session(state: &mut State, session_id: u64, client_id: u64, marker: &Arc<()>) {
    if !state.sessions.get(&session_id).is_some_and(|session| {
        session.client_id == client_id && Arc::ptr_eq(&session.marker, marker)
    }) {
        return;
    }
    leave_room(state, session_id);
    if let Some(slot) = state
        .sessions
        .get_mut(&session_id)
        .and_then(|session| session.claim.take())
    {
        release_slot(state, session_id, client_id, &slot);
    }
    state.sessions.remove(&session_id);
}

fn release_slot(state: &mut State, session_id: u64, client_id: u64, slot: &Arc<Slot>) {
    let station = state
        .sessions
        .get(&session_id)
        .and_then(|entry| entry.committed_presence.as_ref())
        .map_or(slot.profile.station_id, |presence| {
            presence.profile.station_id
        });
    if slot.phase.load(Ordering::Acquire) == ACTIVE
        && let Some(gate) = station
            .and_then(|station| state.station_gates.get(&station))
            .and_then(std::sync::Weak::upgrade)
    {
        let _ = gate.state.compare_exchange(
            GATE_PREPARED,
            GATE_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    slot.phase.store(CANCELLED, Ordering::Release);
    if let Some(session) = state.sessions.get_mut(&session_id)
        && session.client_id == client_id
        && session
            .claim
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, slot))
    {
        session.claim = None;
        {
            session.activity = None;
        }
    }
    if state
        .owners
        .get(&slot.profile.character_id)
        .is_some_and(|current| Arc::ptr_eq(current, slot))
    {
        state.owners.remove(&slot.profile.character_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_move_is_a_valid_station_handoff_and_staying_put_is_not() {
        assert!(station_handoff_valid(Some(6), Some(7)), "relocation");
        assert!(station_handoff_valid(Some(6), None), "undock");
        assert!(station_handoff_valid(None, Some(6)), "dock");
        assert!(station_handoff_valid(None, None), "stargate jump: no station either side");
        assert!(!station_handoff_valid(Some(6), Some(6)), "the same station");
        assert!(!station_handoff_valid(Some(6), Some(0)), "no station 0");
    }

    #[test]
    fn a_jump_moves_the_pilot_though_no_station_changes() {
        let base = crate::chat::tests::profile(1);
        let place = |station: Option<u64>, system: u64| CharacterStateSnapshot {
            station_id: station,
            solar_system_id: system,
            ..base.clone()
        };
        assert!(place_changed(&place(Some(6), 7), &place(None, 7)), "undock");
        assert!(place_changed(&place(None, 7), &place(Some(6), 7)), "dock");
        assert!(place_changed(&place(Some(6), 7), &place(Some(8), 9)), "relocation");
        assert!(place_changed(&place(None, 7), &place(None, 11)), "stargate jump");
        assert!(!place_changed(&place(Some(6), 7), &place(Some(6), 7)), "a ship switch");
        assert!(!place_changed(&place(None, 7), &place(None, 7)), "nowhere new");
    }
    use rusqlite::{Connection, params};
    use std::{path::Path, sync::Barrier, thread};
    use tempfile::tempdir;

    fn fixture(path: &Path) -> Result<(Storage, u64, u64)> {
        let db = Storage::open(path, 8)?;
        let account = db.lookup_or_create_development_account("first".into())?.id;
        let other = db.lookup_or_create_development_account("second".into())?.id;
        for (character, ship, name) in [
            (90_000_001, 100_000_001, "First Pilot"),
            (90_000_002, 100_000_002, "Second Pilot"),
        ] {
            db.create_character(character, account, name.into())?;
            db.create_item(crucysian_storage::Item {
                id: ship,
                type_id: 10,
                owner_id: character,
                location_id: 16,
                quantity: 1,
            })?;
            db.create_wallet(character, false)?;
            let c = Connection::open(path)?;
            crucysian_storage::character_publication::register_unfenced(&c)?;
            c.execute_batch("PRAGMA foreign_keys=ON")?;
            let tx = c.unchecked_transaction()?;
            tx.execute("INSERT INTO character_profiles VALUES(?1,1,2,0,3,4,5,6,7,8,9,10,?2,1,1,zeroblob(32),1)",params![character as i64,ship as i64])?;
            // Current corporation membership has its own canonical authority;
            // a creation-origin corporation is never a legacy-state fallback.
            tx.execute_batch("INSERT INTO corporation_affiliations SELECT 5,NULL,NULL,NULL,1 WHERE NOT EXISTS(SELECT 1 FROM corporation_affiliations WHERE corporation_id=5);")?;
            tx.execute(
                "INSERT INTO current_corporation_memberships VALUES(?1,5,1,'',zeroblob(80))",
                [character as i64],
            )?;
            // Current context intentionally differs from immutable creation origin.
            tx.execute(
                "INSERT INTO character_runtime(character_id,station_id,solar_system_id,constellation_id,region_id,active_ship_id,context_revision,data_revision,context_valid) VALUES(?1,16,17,18,19,?2,1,1,1)",
                params![character as i64,ship as i64],
            )?;
            tx.execute(
                "INSERT INTO character_wallets VALUES(?1,?1)",
                [character as i64],
            )?;
            tx.execute(
                "INSERT INTO character_customization(character_id,format_version,appearance,portrait,paperdoll_state) VALUES(?1,1,x'43434131',x'43435031',0)",
                [character as i64],
            )?;
            tx.commit()?;
        }
        Ok((db, account, other))
    }

    #[test]
    fn claim_commit_cancel_and_session_drop_control_exclusivity() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, _) = fixture(&dir.path().join("db.sqlite"))?;
        let registry = CharacterControlRegistry::new(2)?;
        let first = registry.register(db.clone(), account, 11, 21)?;
        let second = registry.register(db.clone(), account, 12, 22)?;
        let pending = first.handle().reserve(90_000_001)?;
        assert_eq!(pending.profile().character_id, 90_000_001);
        assert_eq!(pending.profile().station_id, Some(16));
        assert_eq!(pending.profile().solar_system_id, 17);
        assert_eq!(pending.profile().ship_location_id, 16);
        assert_eq!(pending.profile().context_revision, 1);
        assert!(first.active()?.is_none());
        assert!(second.handle().reserve(90_000_001).is_err());
        assert!(first.handle().reserve(90_000_002).is_err());
        drop(pending);
        let next = second.handle().reserve(90_000_001)?;
        Box::new(next).commit();
        assert_eq!(second.active()?.unwrap().character_id, 90_000_001);
        assert!(first.handle().reserve(90_000_001).is_err());
        drop(second);
        let pending = first.handle().reserve(90_000_001)?;
        Box::new(pending).commit();
        assert_eq!(first.active()?.unwrap().character_id, 90_000_001);
        drop(first);
        drop(registry);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn stale_handle_and_late_commit_cannot_affect_reused_identity() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, _) = fixture(&dir.path().join("db.sqlite"))?;
        let registry = CharacterControlRegistry::new(1)?;
        let old = registry.register(db.clone(), account, 11, 21)?;
        let stale = old.handle();
        let old_pending = stale.reserve(90_000_001)?;
        drop(old);
        // Even accidental reuse of both numeric values has a distinct marker.
        let new = registry.register(db.clone(), account, 11, 21)?;
        // The abandoned publication still fences its snapshot until its final
        // token is dropped, even though the old session has been revoked.
        assert!(new.handle().reserve(90_000_001).is_err());
        assert!(stale.reserve(90_000_002).is_err());
        Box::new(old_pending).commit();
        assert!(new.active()?.is_none());
        let new_pending = new.handle().reserve(90_000_001)?;
        Box::new(new_pending).commit();
        assert_eq!(new.active()?.unwrap().character_id, 90_000_001);
        drop(new);
        drop(stale);
        drop(registry);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn activity_follows_exact_selected_lease_across_ship_switch() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, _) = fixture(&dir.path().join("activity.sqlite"))?;
        let registry = CharacterControlRegistry::new(1)?;
        let session = registry.register(db.clone(), account, 11, 21)?;
        assert_eq!(registry.activity(&db, 90_000_001)?, None);
        Box::new(session.handle().reserve(90_000_001)?).commit();
        let old = session.active()?.unwrap();
        session.handle().finish_selection_attachment(&old)?;
        let report = CharacterActivity {
            afk: true,
            reported_idle_seconds: 5,
            observed_filetime: 100_000_000,
        };
        session.handle().set_activity(&old, report)?;
        assert_eq!(registry.activity(&db, old.character_id)?, Some(report));
        let mut next = (*old).clone();
        next.ship_item_id += 1;
        next.context_revision += 1;
        next.data_revision += 1;
        let mut switch = session.handle().begin_ship_switch(&old)?;
        switch.set_profile(Arc::new(next))?;
        switch.commit_switch()?;
        assert_eq!(registry.activity(&db, old.character_id)?, Some(report));
        assert!(session.handle().set_activity(&old, report).is_err());
        drop(session);
        assert_eq!(registry.activity(&db, old.character_id)?, None);
        db.flush()?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn station_handoff_gates_membership_and_invalidates_on_disconnect() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, _) = fixture(&dir.path().join("station-gate.sqlite"))?;
        let registry = CharacterControlRegistry::new(3)?;
        let first = registry.register(db.clone(), account, 11, 21)?;
        let second = registry.register(db.clone(), account, 12, 22)?;
        Box::new(first.handle().reserve(90_000_001)?).commit();
        let old = first.active()?.unwrap();
        first.handle().finish_selection_attachment(&old)?;
        let request = crate::docked_services::StationGuestRequest {
            account_id: account,
            session_id: 11,
            client_id: 21,
            character_id: old.character_id,
            station_id: old.station_id.unwrap(),
            context_revision: old.context_revision,
        };
        let (_, read) = registry.reserve_station_guest_read(&db, &request)?;
        assert!(first.handle().begin_docked_relocation(&old, Some(17)).is_err());
        drop(read);
        let (mut switch, gate) = first.handle().begin_docked_relocation(&old, Some(17))?;
        assert!(
            registry
                .reserve_station_guest_read(&db, &request)
                .err()
                .expect("gated read")
                .downcast_ref::<StationPresenceBusy>()
                .is_some()
        );
        assert!(gate.is_live());
        assert_eq!(gate.recipients.len(), 1);
        assert!(second.handle().reserve(90_000_002).is_err());
        let mut next = (*old).clone();
        next.station_id = Some(17);
        next.ship_location_id = 17;
        next.context_revision += 1;
        next.data_revision += 1;
        let committed_profile = Arc::new(next);
        switch.set_relocated_profile(Arc::clone(&committed_profile))?;
        assert!(switch.commit_switch().is_err());
        gate.claim()?;
        db.flush()?;
        let (_, guard) = db.reserve_character_publication(account, old.character_id)?;
        let guard = Arc::new(guard);
        switch.publish_committed_presence(&gate, Arc::clone(&guard))?;
        assert_eq!(first.active()?.unwrap().station_id, old.station_id);
        assert!(
            public_presence(
                registry
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .sessions
                    .get(&11)
                    .unwrap()
            )
            .is_none()
        );
        switch.publish_guest_presence(&gate, None)?;
        assert!(Arc::ptr_eq(
            public_presence(
                registry
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .sessions
                    .get(&11)
                    .unwrap()
            )
            .unwrap(),
            &committed_profile
        ));
        drop(gate);
        switch.commit_docked_relocation()?;
        drop(guard);
        assert_eq!(first.active()?.unwrap().station_id, Some(17));
        drop(switch);
        db.flush()?;
        Box::new(second.handle().reserve(90_000_002)?).commit();
        let peer = second.active()?.unwrap();
        second.handle().finish_selection_attachment(&peer)?;
        let current = first.active()?.unwrap();
        let (mut pending, gate) = first.handle().begin_docked_relocation(&current, Some(16))?;
        assert_eq!(gate.recipients.len(), 2);
        let mut back = (*current).clone();
        back.station_id = Some(16);
        back.ship_location_id = 16;
        back.context_revision += 1;
        back.data_revision += 1;
        pending.set_relocated_profile(Arc::new(back))?;
        drop(second);
        assert!(!gate.is_live());
        assert!(gate.claim().is_err());
        db.flush()?;
        let (_, guard) = db.reserve_character_publication(account, current.character_id)?;
        assert!(
            pending
                .publish_committed_presence(&gate, Arc::new(guard))
                .is_err()
        );
        assert!(pending.commit_docked_relocation().is_err());
        drop(pending);
        drop(gate);
        drop(first);
        drop(registry);
        db.flush()?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn claimed_station_handoff_defers_disconnect_cleanup_until_finished() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, _) = fixture(&dir.path().join("station-claimed.sqlite"))?;
        let registry = CharacterControlRegistry::new(2)?;
        let moving = registry.register(db.clone(), account, 11, 21)?;
        let peer = registry.register(db.clone(), account, 12, 22)?;
        Box::new(moving.handle().reserve(90_000_001)?).commit();
        Box::new(peer.handle().reserve(90_000_002)?).commit();
        let old = moving.active()?.unwrap();
        let other = peer.active()?.unwrap();
        moving.handle().finish_selection_attachment(&old)?;
        peer.handle().finish_selection_attachment(&other)?;
        let peer_handle = peer.handle();
        let (switch, gate) = moving.handle().begin_docked_relocation(&old, Some(17))?;
        gate.claim()?;
        drop(peer);
        assert!(gate.is_live());
        assert!(peer_handle.reserve(other.character_id).is_err());
        assert!(
            registry
                .inner
                .state
                .lock()
                .unwrap()
                .owners
                .contains_key(&other.character_id)
        );
        // Gate Drop must not wait for this lock, and its weak entry must still
        // fence reads while the deferred peer cleanup cannot acquire the lock.
        let state = registry.inner.state.lock().unwrap();
        let held_marker = Arc::clone(&gate.marker);
        drop(gate);
        assert!(station_gate_active(&state, old.station_id.unwrap()));
        drop(state);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while registry
            .inner
            .state
            .lock()
            .unwrap()
            .owners
            .contains_key(&other.character_id)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "deferred cleanup did not run"
            );
            std::thread::yield_now();
        }
        assert!(!station_gate_active(
            &registry.inner.state.lock().unwrap(),
            old.station_id.unwrap()
        ));
        // A temporary observer can still hold the Arc when the final wake is
        // delivered; that reference must not make the completed gate busy.
        assert_eq!(held_marker.state.load(Ordering::Acquire), GATE_FINISHED);
        drop(switch);
        let (mut next_switch, gate) = moving.handle().begin_docked_relocation(&old, Some(17))?;
        let mut destination = (*old).clone();
        destination.station_id = Some(17);
        destination.ship_location_id = 17;
        destination.context_revision += 1;
        destination.data_revision += 1;
        next_switch.set_relocated_profile(Arc::new(destination))?;
        gate.claim()?;
        db.flush()?;
        let (_, guard) = db.reserve_character_publication(account, old.character_id)?;
        next_switch.publish_committed_presence(&gate, Arc::new(guard))?;
        drop(moving);
        assert!(next_switch.publish_guest_presence(&gate, None).is_err());
        assert!(
            public_presence(
                registry
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .sessions
                    .get(&11)
                    .unwrap()
            )
            .is_none()
        );
        drop(gate);
        drop(next_switch);
        while registry
            .inner
            .state
            .lock()
            .unwrap()
            .sessions
            .contains_key(&11)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "hidden mover cleanup did not finish"
            );
            std::thread::yield_now();
        }
        drop(peer_handle);
        drop(registry);
        db.flush()?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn wallet_change_keeps_context_but_ship_change_invalidates_it() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("db.sqlite");
        let (db, account, _) = fixture(&path)?;
        let registry = CharacterControlRegistry::new(1)?;
        let session = registry.register(db.clone(), account, 11, 21)?;
        Box::new(session.handle().reserve(90_000_001)?).commit();
        let selected = session.active()?.unwrap();
        // Fences live in the writer, so the attempts run there, as all mutation does.
        let wallet = "UPDATE wallets SET balance=1 WHERE id=?1";
        assert!(
            db.execute_on_writer(wallet, vec![90_000_001]).is_err(),
            "selection must fence updates until outbound attachment"
        );
        session.handle().finish_selection_attachment(&selected)?;
        db.execute_on_writer(wallet, vec![90_000_001])?;
        let current = db.character_state_snapshot(account, selected.character_id)?;
        assert!(current.data_revision > selected.data_revision);
        assert!(crate::inventory_service::same_inventory_context(
            &selected, &current
        ));
        assert!(Arc::ptr_eq(&selected, &session.active()?.unwrap()));
        db.execute_on_writer(
            "UPDATE items SET location_id=17 WHERE id=?1",
            vec![100_000_001],
        )?;
        assert!(
            db.character_state_snapshot(account, selected.character_id)
                .is_err()
        );
        assert!(
            db.inventory_snapshot_docked(
                account,
                selected.character_id,
                selected.station_id.unwrap(),
                selected.ship_item_id,
                selected.context_revision,
                10,
            )
            .is_err()
        );
        drop(selected);
        drop(session);
        drop(registry);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn simultaneous_claims_are_bounded_owned_and_deletion_aware() -> Result<()> {
        let dir = tempdir()?;
        let (db, account, other) = fixture(&dir.path().join("db.sqlite"))?;
        let other_db = Storage::open(dir.path().join("other.sqlite"), 2)?;
        let registry = CharacterControlRegistry::new(3)?;
        let first = registry.register(db.clone(), account, 1, 11)?;
        let second = registry.register(db.clone(), account, 2, 12)?;
        let foreign = registry.register(db.clone(), other, 3, 13)?;
        assert!(registry.register(other_db.clone(), account, 4, 14).is_err());
        assert!(foreign.handle().reserve(90_000_001).is_err());
        db.set_character_delete_prepare_time(account, 90_000_001, Some(1))?;
        assert!(first.handle().reserve(90_000_001).is_err());
        db.set_character_delete_prepare_time(account, 90_000_001, Some(0))?;
        // Clearing a deletion marker cannot revive an invalidated context.
        assert!(first.handle().reserve(90_000_001).is_err());
        let gate = Arc::new(Barrier::new(3));
        let jobs = [first.handle(), second.handle()]
            .into_iter()
            .map(|handle| {
                let gate = Arc::clone(&gate);
                thread::spawn(move || {
                    gate.wait();
                    handle.reserve(90_000_002)
                })
            })
            .collect::<Vec<_>>();
        gate.wait();
        let results = jobs
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        drop(results);
        drop(first);
        drop(second);
        drop(foreign);
        drop(registry);
        db.shutdown()?;
        other_db.shutdown()?;
        Ok(())
    }
}
