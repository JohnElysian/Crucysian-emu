//! Session-bound object capabilities for the host.
//!
//! Object IDs route packets; they do not authorize access. Publication takes
//! effect only after the corresponding complete reply has been written.
use crate::service_registry::ReplyCommit;
use anyhow::{Result, anyhow, ensure};
use crucysian_storage::Storage;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_OBJECT: AtomicU64 = AtomicU64::new(1);

/// Source-shaped routing ID. It is not a bearer capability.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BoundObjectId {
    node: u64,
    counter: u64,
}

impl BoundObjectId {
    /// Accept only the canonical bounded form emitted by this registry.
    pub fn parse(value: &str) -> Result<Self> {
        ensure!(value.len() <= 33, "invalid bound object ID");
        let rest = value
            .strip_prefix("N=")
            .ok_or_else(|| anyhow!("invalid bound object ID"))?;
        let (node, counter) = rest
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid bound object ID"))?;
        ensure!(
            !node.is_empty()
                && !counter.is_empty()
                && node.bytes().all(|c| c.is_ascii_digit())
                && counter.bytes().all(|c| c.is_ascii_digit())
                && !node.starts_with('0')
                && !counter.starts_with('0'),
            "invalid bound object ID"
        );
        let node = node.parse::<u64>()?;
        let counter = counter.parse::<u64>()?;
        ensure!(
            (1..10_000_000_000).contains(&node) && (1..=i64::MAX as u64).contains(&counter),
            "invalid bound object ID"
        );
        Ok(Self { node, counter })
    }
}

impl fmt::Display for BoundObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "N={}:{}", self.node, self.counter)
    }
}

/// Release is deliberately retryable while a reply publication is in flight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseOutcome {
    Released,
    Stale,
    /// This login does not own an active or pending object with this ID.
    Absent,
    Busy,
}

/// Process-local identity for a cache entry. The strong anchor prevents
/// pointer reuse while a slot exists; comparing keys never calls user code.
pub(crate) struct BoundCacheKey {
    kind: u8,
    item: u64,
    anchor: Arc<dyn Send + Sync>,
}
impl BoundCacheKey {
    pub(crate) fn new<T: Send + Sync + 'static>(kind: u8, anchor: Arc<T>) -> Self {
        Self::for_item(kind, 0, anchor)
    }
    /// One selected generation can bind many item containers.
    pub(crate) fn for_item<T: Send + Sync + 'static>(kind: u8, item: u64, anchor: Arc<T>) -> Self {
        Self { kind, item, anchor }
    }
    fn matches(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.item == other.item
            && Arc::ptr_eq(&self.anchor, &other.anchor)
    }
}

#[derive(Debug)]
pub(crate) enum BoundReserveError {
    Busy,
}
impl fmt::Display for BoundReserveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("bound object publication busy"),
        }
    }
}
impl std::error::Error for BoundReserveError {}

struct Pending {
    marker: Arc<()>,
    reference_id: u64,
}
struct Object<T> {
    payload: Arc<T>,
    cache_key: Option<BoundCacheKey>,
    active: bool,
    latest: u64,
    pending: Option<Pending>,
}
struct Session<T> {
    client_id: u64,
    account_id: u64,
    marker: Arc<()>,
    objects: HashMap<BoundObjectId, Object<T>>,
}
struct State<T> {
    authority: Option<Storage>,
    sessions: HashMap<u64, Session<T>>,
    object_count: usize,
}
struct Inner<T> {
    node: u64,
    max_sessions: usize,
    max_objects: usize,
    per_session: usize,
    state: Mutex<State<T>>,
}

/// One registry belongs to one login registry and one storage authority.
pub struct BoundRegistry<T> {
    inner: Arc<Inner<T>>,
}
impl<T> Clone for BoundRegistry<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// The authenticated login owns this non-clone lease.
pub struct BoundSession<T> {
    handle: BoundHandle<T>,
}

/// A handle can be copied, but cannot keep the login lease alive.
pub struct BoundHandle<T> {
    inner: Arc<Inner<T>>,
    sid: u64,
    client_id: u64,
    account_id: u64,
    marker: Arc<()>,
}
impl<T> Clone for BoundHandle<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            sid: self.sid,
            client_id: self.client_id,
            account_id: self.account_id,
            marker: Arc::clone(&self.marker),
        }
    }
}

/// One reference publication. Drop cancels it; commit is called after write.
pub struct PendingBoundReference<T> {
    inner: Arc<Inner<T>>,
    sid: u64,
    client_id: u64,
    account_id: u64,
    session_marker: Arc<()>,
    pending_marker: Arc<()>,
    object_id: BoundObjectId,
    reference_id: u64,
}

/// A bounded collection published atomically after a single reply is written.
pub struct PendingBoundBatch<T> {
    members: Vec<PendingBoundReference<T>>,
}

impl<T> PendingBoundBatch<T> {
    /// Reject mixed registries, logins and duplicate object IDs. On failure,
    /// all supplied tokens are dropped and their reservations are cancelled.
    pub fn new(members: Vec<PendingBoundReference<T>>) -> Result<Self> {
        let first = members
            .first()
            .ok_or_else(|| anyhow!("empty bound publication batch"))?;
        ensure!(
            members.len() <= first.inner.per_session && members.len() <= first.inner.max_objects,
            "bound publication batch exceeds capacity"
        );
        let mut ids = HashSet::with_capacity(members.len());
        for member in &members {
            ensure!(
                Arc::ptr_eq(&first.inner, &member.inner)
                    && first.sid == member.sid
                    && first.client_id == member.client_id
                    && first.account_id == member.account_id
                    && Arc::ptr_eq(&first.session_marker, &member.session_marker)
                    && ids.insert(member.object_id),
                "bound publication batch identity mismatch or duplicate"
            );
        }
        Ok(Self { members })
    }

    /// Reference values are available for encoding before publication.
    pub fn references(&self) -> impl ExactSizeIterator<Item = (BoundObjectId, u64)> + '_ {
        self.members
            .iter()
            .map(|member| (member.object_id, member.reference_id))
    }
}

fn pending_matches<T>(object: &Object<T>, pending: &PendingBoundReference<T>) -> bool {
    object.pending.as_ref().is_some_and(|state| {
        Arc::ptr_eq(&state.marker, &pending.pending_marker)
            && state.reference_id == pending.reference_id
    })
}

fn publish<T>(object: &mut Object<T>, pending: &PendingBoundReference<T>) {
    object.active = true;
    object.latest = pending.reference_id;
    object.pending = None;
}

fn valid_identity(value: u64) -> bool {
    (1..=i64::MAX as u64).contains(&value)
}
fn allocate_counter(counter: &AtomicU64) -> Result<u64> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            if valid_identity(value) {
                Some(value + 1)
            } else {
                None
            }
        })
        .map_err(|_| anyhow!("bound object identity space exhausted"))
}
fn session_mut<'a, T>(
    state: &'a mut State<T>,
    sid: u64,
    client_id: u64,
    account_id: u64,
    marker: &Arc<()>,
) -> Result<&'a mut Session<T>> {
    let session = state
        .sessions
        .get_mut(&sid)
        .ok_or_else(|| anyhow!("bound session no longer active"))?;
    ensure!(
        session.client_id == client_id
            && session.account_id == account_id
            && Arc::ptr_eq(&session.marker, marker),
        "bound session no longer active"
    );
    Ok(session)
}

impl<T> BoundRegistry<T> {
    /// Read active subscription identities without retaining a login lease.
    /// The selector must be a pure in-memory inspection; no callbacks or I/O.
    pub(crate) fn active_matching(
        &self,
        select: impl Fn(&T) -> Option<u64>,
    ) -> Result<Vec<(u64, String)>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("bound registry unavailable"))?;
        Ok(state
            .sessions
            .values()
            .flat_map(|session| session.objects.iter())
            .filter(|(_, object)| object.active)
            .filter_map(|(id, object)| {
                select(&object.payload).map(|character| (character, id.to_string()))
            })
            .collect())
    }
    pub fn new(
        node: u64,
        max_sessions: usize,
        max_objects: usize,
        per_session: usize,
    ) -> Result<Self> {
        ensure!((1..10_000_000_000).contains(&node), "invalid bound node ID");
        ensure!(
            max_sessions > 0 && max_objects > 0 && per_session > 0 && per_session <= max_objects,
            "invalid bound registry capacity"
        );
        Ok(Self {
            inner: Arc::new(Inner {
                node,
                max_sessions,
                max_objects,
                per_session,
                state: Mutex::new(State {
                    authority: None,
                    sessions: HashMap::new(),
                    object_count: 0,
                }),
            }),
        })
    }

    /// Called only by login integration with its authenticated identities.
    pub(crate) fn register(
        &self,
        storage: Storage,
        account_id: u64,
        sid: u64,
        client_id: u64,
    ) -> Result<BoundSession<T>> {
        ensure!(
            [account_id, sid, client_id].into_iter().all(valid_identity),
            "invalid bound login identity"
        );
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("bound registry unavailable"))?;
        if let Some(authority) = &state.authority {
            ensure!(
                authority.same_authority(&storage),
                "bound authority mismatch"
            );
        }
        ensure!(
            state.sessions.len() < self.inner.max_sessions,
            "bound session capacity reached"
        );
        ensure!(
            !state.sessions.contains_key(&sid)
                && !state.sessions.values().any(|s| s.client_id == client_id),
            "bound login identity already registered"
        );
        if state.authority.is_none() {
            state.authority = Some(storage);
        }
        let marker = Arc::new(());
        state.sessions.insert(
            sid,
            Session {
                client_id,
                account_id,
                marker: Arc::clone(&marker),
                objects: HashMap::new(),
            },
        );
        Ok(BoundSession {
            handle: BoundHandle {
                inner: Arc::clone(&self.inner),
                sid,
                client_id,
                account_id,
                marker,
            },
        })
    }
}
impl<T> BoundSession<T> {
    pub fn handle(&self) -> BoundHandle<T> {
        self.handle.clone()
    }
}
impl<T> BoundHandle<T> {
    /// Reserve a new object; it remains invisible until the reply commits.
    pub fn reserve_new(
        &self,
        payload: Arc<T>,
        reference_id: u64,
    ) -> Result<PendingBoundReference<T>> {
        ensure!(valid_identity(reference_id), "invalid bound reference ID");
        let mut payload = Some(payload);
        let mut key = None;
        let result = (|| {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("bound registry unavailable"))?;
            self.reserve_new_locked(&mut state, &mut payload, &mut key, reference_id)
        })();
        drop(payload);
        result
    }

    /// Reserve the existing binding for this exact identity, or create one.
    /// Rejected or unused candidates are dropped after releasing the mutex.
    pub(crate) fn reserve_cached(
        &self,
        key: BoundCacheKey,
        payload: Arc<T>,
        reference_id: u64,
    ) -> Result<PendingBoundReference<T>> {
        ensure!(valid_identity(reference_id), "invalid bound reference ID");
        let mut candidate = Some(payload);
        let mut key = Some(key);
        let result = (|| {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("bound registry unavailable"))?;
            let session = session_mut(
                &mut state,
                self.sid,
                self.client_id,
                self.account_id,
                &self.marker,
            )?;
            let mut matching = session
                .objects
                .iter()
                .filter(|(_, object)| {
                    object.cache_key.as_ref().is_some_and(|existing| {
                        existing.matches(key.as_ref().expect("candidate key"))
                    })
                })
                .map(|(object_id, _)| *object_id);
            let object_id = matching.next();
            ensure!(matching.next().is_none(), "duplicate bound cache key");
            drop(matching);
            if let Some(object_id) = object_id {
                self.reserve_reference_locked(session, object_id, reference_id)
            } else {
                self.reserve_new_locked(&mut state, &mut candidate, &mut key, reference_id)
            }
        })();
        drop(candidate);
        drop(key);
        result
    }

    fn reserve_new_locked(
        &self,
        state: &mut State<T>,
        payload: &mut Option<Arc<T>>,
        key: &mut Option<BoundCacheKey>,
        reference_id: u64,
    ) -> Result<PendingBoundReference<T>> {
        ensure!(
            state.object_count < self.inner.max_objects,
            "bound object capacity reached"
        );
        let session = session_mut(
            state,
            self.sid,
            self.client_id,
            self.account_id,
            &self.marker,
        )?;
        ensure!(
            session.objects.len() < self.inner.per_session,
            "bound session object capacity reached"
        );
        let object_id = BoundObjectId {
            node: self.inner.node,
            counter: allocate_counter(&NEXT_OBJECT)?,
        };
        ensure!(
            !session.objects.contains_key(&object_id),
            "duplicate bound object ID"
        );
        let pending_marker = Arc::new(());
        session.objects.insert(
            object_id,
            Object {
                payload: payload.take().expect("candidate payload"),
                cache_key: key.take(),
                active: false,
                latest: 0,
                pending: Some(Pending {
                    marker: Arc::clone(&pending_marker),
                    reference_id,
                }),
            },
        );
        state.object_count += 1;
        Ok(self.pending(object_id, reference_id, pending_marker))
    }

    /// Re-expose an active object with a strictly newer reference ID.
    pub fn reserve_reference(
        &self,
        object_id: BoundObjectId,
        reference_id: u64,
    ) -> Result<PendingBoundReference<T>> {
        ensure!(valid_identity(reference_id), "invalid bound reference ID");
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("bound registry unavailable"))?;
        let session = session_mut(
            &mut state,
            self.sid,
            self.client_id,
            self.account_id,
            &self.marker,
        )?;
        self.reserve_reference_locked(session, object_id, reference_id)
    }

    fn reserve_reference_locked(
        &self,
        session: &mut Session<T>,
        object_id: BoundObjectId,
        reference_id: u64,
    ) -> Result<PendingBoundReference<T>> {
        let object = session
            .objects
            .get_mut(&object_id)
            .ok_or_else(|| anyhow!("bound object unavailable"))?;
        if object.pending.is_some() {
            return Err(BoundReserveError::Busy.into());
        }
        ensure!(object.active, "bound object unavailable");
        ensure!(
            reference_id > object.latest,
            "bound reference must increase"
        );
        let pending_marker = Arc::new(());
        object.pending = Some(Pending {
            marker: Arc::clone(&pending_marker),
            reference_id,
        });
        Ok(self.pending(object_id, reference_id, pending_marker))
    }
    fn pending(
        &self,
        object_id: BoundObjectId,
        reference_id: u64,
        pending_marker: Arc<()>,
    ) -> PendingBoundReference<T> {
        PendingBoundReference {
            inner: Arc::clone(&self.inner),
            sid: self.sid,
            client_id: self.client_id,
            account_id: self.account_id,
            session_marker: Arc::clone(&self.marker),
            pending_marker,
            object_id,
            reference_id,
        }
    }
    pub fn lookup(&self, object_id: BoundObjectId) -> Result<Arc<T>> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| anyhow!("bound registry unavailable"))?;
        let session = session_mut(
            &mut state,
            self.sid,
            self.client_id,
            self.account_id,
            &self.marker,
        )?;
        let object = session
            .objects
            .get(&object_id)
            .filter(|o| o.active)
            .ok_or_else(|| anyhow!("bound object unavailable"))?;
        Ok(Arc::clone(&object.payload))
    }
    /// Busy must be retried/serialized by the caller; it is not a release.
    pub fn release(&self, object_id: BoundObjectId, reference_id: u64) -> Result<ReleaseOutcome> {
        ensure!(valid_identity(reference_id), "invalid bound reference ID");
        let removed = {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("bound registry unavailable"))?;
            let session = session_mut(
                &mut state,
                self.sid,
                self.client_id,
                self.account_id,
                &self.marker,
            )?;
            let object = session
                .objects
                .get(&object_id)
                .ok_or_else(|| anyhow!("bound object unavailable"))?;
            if object.pending.is_some() {
                return Ok(ReleaseOutcome::Busy);
            }
            ensure!(object.active, "bound object unavailable");
            if reference_id < object.latest {
                return Ok(ReleaseOutcome::Stale);
            }
            let removed = session.objects.remove(&object_id);
            state.object_count -= 1;
            removed
        };
        drop(removed);
        Ok(ReleaseOutcome::Released)
    }

    /// Atomically process one bounded release notification. Entries must have
    /// unique IDs and positive reference IDs. If any target has a pending
    /// publication, every returned outcome is Busy and nothing is released;
    /// the caller must retry or serialize the entire notification.
    pub fn release_batch(&self, entries: &[(BoundObjectId, u64)]) -> Result<Vec<ReleaseOutcome>> {
        ensure!(entries.len() <= 4096, "bound release batch exceeds limit");
        let mut seen = HashSet::with_capacity(entries.len());
        for &(id, reference) in entries {
            ensure!(valid_identity(reference), "invalid bound reference ID");
            ensure!(seen.insert(id), "duplicate bound release ID");
        }
        // Reserve all result and removal capacity before acquiring the lock.
        let mut results = Vec::with_capacity(entries.len());
        let mut removed = Vec::with_capacity(entries.len());
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("bound registry unavailable"))?;
            let session = session_mut(
                &mut state,
                self.sid,
                self.client_id,
                self.account_id,
                &self.marker,
            )?;

            // Preflight the entire set before removing anything. IDs absent
            // from this login (including another login's objects) are inert.
            let mut busy = false;
            for &(id, _) in entries {
                if let Some(object) = session.objects.get(&id) {
                    if object.pending.is_some() {
                        busy = true;
                    } else {
                        ensure!(object.active, "bound object unavailable");
                    }
                }
            }
            if busy {
                results.resize(entries.len(), ReleaseOutcome::Busy);
                return Ok(results);
            }

            for &(id, reference) in entries {
                match session.objects.get(&id) {
                    None => results.push(ReleaseOutcome::Absent),
                    Some(object) if reference < object.latest => {
                        results.push(ReleaseOutcome::Stale);
                    }
                    Some(_) => {
                        // The preceding lookup and removal share this mutex.
                        let object = session.objects.remove(&id).expect("validated object");
                        removed.push(object);
                        results.push(ReleaseOutcome::Released);
                    }
                }
            }
            state.object_count -= removed.len();
        }
        // Payload destructors are never run while the registry mutex is held.
        drop(removed);
        Ok(results)
    }
}
impl<T> PendingBoundReference<T> {
    pub fn object_id(&self) -> BoundObjectId {
        self.object_id
    }
    pub fn reference_id(&self) -> u64 {
        self.reference_id
    }
}
impl<T: Send + Sync + 'static> ReplyCommit for PendingBoundReference<T> {
    fn commit(self: Box<Self>) {
        if let Ok(mut state) = self.inner.state.lock()
            && let Ok(session) = session_mut(
                &mut state,
                self.sid,
                self.client_id,
                self.account_id,
                &self.session_marker,
            )
            && let Some(object) = session.objects.get_mut(&self.object_id)
            && pending_matches(object, &self)
        {
            publish(object, &self);
        }
    }
}

impl<T: Send + Sync + 'static> ReplyCommit for PendingBoundBatch<T> {
    fn commit(self: Box<Self>) {
        let first = &self.members[0];
        if let Ok(mut state) = first.inner.state.lock()
            && let Ok(session) = session_mut(
                &mut state,
                first.sid,
                first.client_id,
                first.account_id,
                &first.session_marker,
            )
            && self.members.iter().all(|member| {
                session
                    .objects
                    .get(&member.object_id)
                    .is_some_and(|object| pending_matches(object, member))
            })
        {
            // All identities were validated while holding this same lock;
            // no slot can disappear until the entire batch is published.
            for member in &self.members {
                let object = session
                    .objects
                    .get_mut(&member.object_id)
                    .expect("validated object");
                publish(object, member);
            }
        }
        // After the mutex guard is released, member drops abort any
        // reservations that were not published.
    }
}
impl<T> Drop for PendingBoundReference<T> {
    fn drop(&mut self) {
        let removed = if let Ok(mut state) = self.inner.state.lock() {
            if let Ok(session) = session_mut(
                &mut state,
                self.sid,
                self.client_id,
                self.account_id,
                &self.session_marker,
            ) {
                if let Some(object) = session.objects.get_mut(&self.object_id)
                    && pending_matches(object, self)
                {
                    if object.active {
                        object.pending = None;
                        None
                    } else {
                        let removed = session.objects.remove(&self.object_id);
                        state.object_count -= 1;
                        removed
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        drop(removed);
    }
}
impl<T> Drop for BoundSession<T> {
    fn drop(&mut self) {
        let removed = if let Ok(mut state) = self.handle.inner.state.lock() {
            if session_mut(
                &mut state,
                self.handle.sid,
                self.handle.client_id,
                self.handle.account_id,
                &self.handle.marker,
            )
            .is_ok()
            {
                let removed = state.sessions.remove(&self.handle.sid);
                if let Some(session) = &removed {
                    state.object_count -= session.objects.len();
                }
                removed
            } else {
                None
            }
        } else {
            None
        };
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct Payload(u64);

    #[test]
    fn publication_release_and_session_lifetime() -> Result<()> {
        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let other = Storage::open(dir.path().join("other.sqlite"), 4)?;
        let registry = BoundRegistry::<Payload>::new(17, 2, 2, 1)?;
        let first = registry.register(storage.clone(), 1, 11, 101)?;
        assert!(registry.register(other.clone(), 1, 12, 102).is_err());
        let second = registry.register(storage.clone(), 2, 12, 102)?;
        let h = first.handle();
        let foreign = second.handle();
        let pending = h.reserve_new(Arc::new(Payload(7)), 100)?;
        let abandoned_id = pending.object_id();
        assert!(h.lookup(abandoned_id).is_err());
        assert_eq!(h.release(abandoned_id, 100)?, ReleaseOutcome::Busy);
        assert!(foreign.lookup(abandoned_id).is_err());
        assert!(h.reserve_new(Arc::new(Payload(8)), 101).is_err());
        drop(pending);

        let pending = h.reserve_new(Arc::new(Payload(7)), 100)?;
        let object_id = pending.object_id();
        assert_ne!(object_id, abandoned_id);
        assert_eq!(BoundObjectId::parse(&object_id.to_string())?, object_id);
        assert!(BoundObjectId::parse("N=017:1").is_err());
        assert!(BoundObjectId::parse("N=17:+1").is_err());
        Box::new(pending).commit();
        assert_eq!(h.lookup(object_id)?.0, 7);
        assert!(foreign.lookup(object_id).is_err());
        assert!(h.reserve_reference(object_id, 100).is_err());
        let next = h.reserve_reference(object_id, 101)?;
        assert_eq!(h.lookup(object_id)?.0, 7);
        assert_eq!(h.release(object_id, 100)?, ReleaseOutcome::Busy);
        assert!(h.reserve_reference(object_id, 102).is_err());
        drop(next);
        assert_eq!(h.release(object_id, 99)?, ReleaseOutcome::Stale);
        let next = h.reserve_reference(object_id, 101)?;
        Box::new(next).commit();
        assert_eq!(h.release(object_id, 100)?, ReleaseOutcome::Stale);
        assert_eq!(h.release(object_id, 101)?, ReleaseOutcome::Released);
        assert!(h.lookup(object_id).is_err());

        let pending = h.reserve_new(Arc::new(Payload(9)), 200)?;
        let pending_id = pending.object_id();
        Box::new(pending).commit();
        let late_reference = h.reserve_reference(pending_id, 201)?;
        drop(first);
        let replacement = registry.register(storage.clone(), 1, 11, 101)?;
        let replacement_pending = replacement
            .handle()
            .reserve_new(Arc::new(Payload(10)), 202)?;
        let replacement_id = replacement_pending.object_id();
        Box::new(replacement_pending).commit();
        Box::new(late_reference).commit();
        assert!(h.lookup(pending_id).is_err());
        assert!(replacement.handle().lookup(pending_id).is_err());
        assert_eq!(replacement.handle().lookup(replacement_id)?.0, 10);
        drop(replacement);
        drop(second);
        drop(registry);
        drop(h);
        drop(foreign);
        storage.shutdown()?;
        other.shutdown()?;
        Ok(())
    }

    #[test]
    fn identity_counter_exhaustion_and_global_capacity() -> Result<()> {
        let counter = AtomicU64::new(i64::MAX as u64);
        assert_eq!(allocate_counter(&counter)?, i64::MAX as u64);
        assert!(allocate_counter(&counter).is_err());
        counter.store(u64::MAX, Ordering::Relaxed);
        assert!(allocate_counter(&counter).is_err());

        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let registry = BoundRegistry::<Payload>::new(17, 2, 1, 1)?;
        let first = registry.register(storage.clone(), 1, 11, 101)?;
        let second = registry.register(storage.clone(), 2, 12, 102)?;
        let pending = first.handle().reserve_new(Arc::new(Payload(1)), 1)?;
        assert!(
            second
                .handle()
                .reserve_new(Arc::new(Payload(2)), 1)
                .is_err()
        );
        drop(first);
        let replacement = second.handle().reserve_new(Arc::new(Payload(2)), 1)?;
        assert_ne!(pending.object_id(), replacement.object_id());
        let another_registry = BoundRegistry::<Payload>::new(17, 1, 1, 1)?;
        let another_session = another_registry.register(storage.clone(), 3, 13, 103)?;
        let other = another_session
            .handle()
            .reserve_new(Arc::new(Payload(3)), 1)?;
        assert_ne!(replacement.object_id(), other.object_id());
        drop(other);
        drop(another_session);
        drop(another_registry);
        drop(pending);
        drop(replacement);
        drop(second);
        drop(registry);
        storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn batch_publication_is_atomic_and_rejects_mixed_sessions() -> Result<()> {
        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let registry = BoundRegistry::<Payload>::new(17, 2, 6, 3)?;
        let first = registry.register(storage.clone(), 1, 11, 101)?;
        let second = registry.register(storage.clone(), 2, 12, 102)?;
        let handle = first.handle();
        assert!(PendingBoundBatch::<Payload>::new(Vec::new()).is_err());

        let one = handle.reserve_new(Arc::new(Payload(1)), 100)?;
        let two = handle.reserve_new(Arc::new(Payload(2)), 101)?;
        let one_id = one.object_id();
        let two_id = two.object_id();
        let batch = PendingBoundBatch::new(vec![one, two])?;
        assert_eq!(
            batch.references().collect::<Vec<_>>(),
            vec![(one_id, 100), (two_id, 101)]
        );
        assert!(handle.lookup(one_id).is_err() && handle.lookup(two_id).is_err());
        assert_eq!(handle.release(one_id, 100)?, ReleaseOutcome::Busy);
        Box::new(batch).commit();
        assert_eq!(handle.lookup(one_id)?.0, 1);
        assert_eq!(handle.lookup(two_id)?.0, 2);

        // A dropped batch leaves existing references active and cancels only
        // their attempted re-exposure.
        let one = handle.reserve_reference(one_id, 102)?;
        let two = handle.reserve_reference(two_id, 103)?;
        drop(PendingBoundBatch::new(vec![one, two])?);
        assert_eq!(handle.release(one_id, 99)?, ReleaseOutcome::Stale);
        assert_eq!(handle.release(two_id, 100)?, ReleaseOutcome::Stale);

        // Simulate one independently revoked member after reservation.
        assert_eq!(handle.release(one_id, 100)?, ReleaseOutcome::Released);
        assert_eq!(handle.release(two_id, 101)?, ReleaseOutcome::Released);
        let one = handle.reserve_new(Arc::new(Payload(3)), 104)?;
        let two = handle.reserve_new(Arc::new(Payload(4)), 105)?;
        let one_id = one.object_id();
        let two_id = two.object_id();
        let batch = PendingBoundBatch::new(vec![one, two])?;
        let removed = {
            let mut state = registry
                .inner
                .state
                .lock()
                .map_err(|_| anyhow!("test lock"))?;
            let removed = state.sessions.get_mut(&11).unwrap().objects.remove(&two_id);
            state.object_count -= 1;
            removed
        };
        drop(removed);
        Box::new(batch).commit();
        assert!(handle.lookup(one_id).is_err());
        assert!(handle.lookup(two_id).is_err());
        // The valid member was aborted and its capacity was returned.
        let local = handle.reserve_new(Arc::new(Payload(5)), 106)?;
        let local_id = local.object_id();
        let remote = second.handle().reserve_new(Arc::new(Payload(6)), 107)?;
        let remote_id = remote.object_id();
        assert!(PendingBoundBatch::new(vec![local, remote]).is_err());
        assert!(handle.lookup(local_id).is_err());
        assert!(second.handle().lookup(remote_id).is_err());

        let another_registry = BoundRegistry::<Payload>::new(17, 1, 1, 1)?;
        let another_session = another_registry.register(storage.clone(), 1, 11, 101)?;
        let local = handle.reserve_new(Arc::new(Payload(7)), 108)?;
        let remote = another_session
            .handle()
            .reserve_new(Arc::new(Payload(8)), 109)?;
        assert!(PendingBoundBatch::new(vec![local, remote]).is_err());
        drop(another_session);
        drop(another_registry);

        // Only the private test can construct a duplicate non-clone token.
        let pending = handle.reserve_new(Arc::new(Payload(9)), 110)?;
        let duplicate = PendingBoundReference {
            inner: Arc::clone(&pending.inner),
            sid: pending.sid,
            client_id: pending.client_id,
            account_id: pending.account_id,
            session_marker: Arc::clone(&pending.session_marker),
            pending_marker: Arc::clone(&pending.pending_marker),
            object_id: pending.object_id,
            reference_id: pending.reference_id,
        };
        assert!(PendingBoundBatch::new(vec![pending, duplicate]).is_err());
        let reused_capacity = handle.reserve_new(Arc::new(Payload(7)), 108)?;
        drop(reused_capacity);
        drop(first);
        drop(second);
        drop(handle);
        drop(registry);
        storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn release_batch_is_atomic_bounded_and_session_scoped() -> Result<()> {
        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let registry = BoundRegistry::<Payload>::new(17, 2, 6, 3)?;
        let first = registry.register(storage.clone(), 1, 11, 101)?;
        let second = registry.register(storage.clone(), 2, 12, 102)?;
        let handle = first.handle();
        let foreign = second.handle();
        let one = handle.reserve_new(Arc::new(Payload(1)), 100)?;
        let one_id = one.object_id();
        let two = handle.reserve_new(Arc::new(Payload(2)), 200)?;
        let two_id = two.object_id();
        let other = foreign.reserve_new(Arc::new(Payload(3)), 300)?;
        let other_id = other.object_id();
        Box::new(PendingBoundBatch::new(vec![one, two])?).commit();
        Box::new(other).commit();

        let pending = handle.reserve_reference(two_id, 201)?;
        let entries = [(one_id, 100), (two_id, 200), (other_id, 300)];
        assert_eq!(
            handle.release_batch(&entries)?,
            vec![ReleaseOutcome::Busy; 3]
        );
        assert_eq!(handle.lookup(one_id)?.0, 1);
        assert_eq!(handle.lookup(two_id)?.0, 2);
        drop(pending);

        assert!(
            handle
                .release_batch(&[(one_id, 100), (one_id, 101)])
                .is_err()
        );
        assert!(handle.release_batch(&[(one_id, 0)]).is_err());
        let too_many = (1..=4097)
            .map(|counter| (BoundObjectId { node: 17, counter }, 1))
            .collect::<Vec<_>>();
        assert!(handle.release_batch(&too_many).is_err());
        assert_eq!(handle.lookup(one_id)?.0, 1);
        assert_eq!(
            handle.release_batch(&[(one_id, 100), (two_id, 199), (other_id, 300)])?,
            vec![
                ReleaseOutcome::Released,
                ReleaseOutcome::Stale,
                ReleaseOutcome::Absent
            ]
        );
        assert_eq!(
            handle.release_batch(&[(one_id, 100), (two_id, 200)])?,
            vec![ReleaseOutcome::Absent, ReleaseOutcome::Released]
        );
        assert_eq!(foreign.lookup(other_id)?.0, 3);

        let pending = handle.reserve_new(Arc::new(Payload(4)), 400)?;
        let pending_id = pending.object_id();
        assert_eq!(
            handle.release_batch(&[(pending_id, 400)])?,
            vec![ReleaseOutcome::Busy]
        );
        drop(pending);
        assert_eq!(
            handle.release_batch(&[(pending_id, 400)])?,
            vec![ReleaseOutcome::Absent]
        );
        drop(first);
        assert!(handle.release_batch(&[]).is_err());
        drop(second);
        drop(handle);
        drop(foreign);
        drop(registry);
        storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn cached_rebind_reuses_identity_without_crossing_session_or_losing_reference() -> Result<()> {
        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let registry = BoundRegistry::<Payload>::new(17, 2, 2, 1)?;
        let first = registry.register(storage.clone(), 1, 11, 101)?;
        let second = registry.register(storage.clone(), 2, 12, 102)?;
        let handle = first.handle();
        let anchor = Arc::new(());
        let key = || BoundCacheKey::new(1, Arc::clone(&anchor));
        let initial = handle.reserve_cached(key(), Arc::new(Payload(1)), 100)?;
        let id = initial.object_id();
        let busy = handle
            .reserve_cached(key(), Arc::new(Payload(99)), 101)
            .err()
            .expect("pending cache entry must be busy");
        assert!(matches!(
            busy.downcast_ref::<BoundReserveError>(),
            Some(BoundReserveError::Busy)
        ));
        Box::new(initial).commit();

        // Reuse must succeed even when the session has reached its slot cap.
        let renewal = handle.reserve_cached(key(), Arc::new(Payload(99)), 101)?;
        assert_eq!(renewal.object_id(), id);
        assert_eq!(handle.lookup(id)?.0, 1);
        assert_eq!(handle.release(id, 100)?, ReleaseOutcome::Busy);
        drop(renewal);
        assert_eq!(handle.release(id, 99)?, ReleaseOutcome::Stale);
        let renewal = handle.reserve_cached(key(), Arc::new(Payload(98)), 101)?;
        assert_eq!(renewal.object_id(), id);
        Box::new(renewal).commit();
        assert_eq!(handle.release(id, 100)?, ReleaseOutcome::Stale);
        assert!(
            handle
                .reserve_cached(key(), Arc::new(Payload(0)), 101)
                .is_err()
        );
        assert!(
            handle
                .reserve_cached(
                    BoundCacheKey::new(2, Arc::clone(&anchor)),
                    Arc::new(Payload(0)),
                    102
                )
                .is_err()
        );

        let foreign = second
            .handle()
            .reserve_cached(key(), Arc::new(Payload(2)), 101)?;
        assert_ne!(foreign.object_id(), id);
        drop(foreign);
        assert_eq!(handle.release(id, 101)?, ReleaseOutcome::Released);
        let new_entry = handle.reserve_cached(key(), Arc::new(Payload(3)), 102)?;
        assert_ne!(new_entry.object_id(), id);
        drop(new_entry);
        drop(handle);
        drop(first);
        drop(second);
        drop(registry);
        storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn cached_candidates_are_dropped_after_unlock() -> Result<()> {
        use std::sync::{Weak, atomic::AtomicBool};

        struct DropProbe {
            inner: Weak<Inner<DropProbe>>,
            unlocked: Arc<AtomicBool>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                let available = self
                    .inner
                    .upgrade()
                    .is_none_or(|inner| inner.state.try_lock().is_ok());
                self.unlocked.store(available, Ordering::SeqCst);
            }
        }
        struct AnchorProbe {
            inner: Weak<Inner<DropProbe>>,
            unlocked: Arc<AtomicBool>,
        }
        impl Drop for AnchorProbe {
            fn drop(&mut self) {
                let available = self
                    .inner
                    .upgrade()
                    .is_none_or(|inner| inner.state.try_lock().is_ok());
                self.unlocked.store(available, Ordering::SeqCst);
            }
        }

        let dir = tempdir()?;
        let storage = Storage::open(dir.path().join("one.sqlite"), 4)?;
        let registry = BoundRegistry::<DropProbe>::new(17, 1, 1, 1)?;
        let session = registry.register(storage.clone(), 1, 11, 101)?;
        let handle = session.handle();
        let anchor = Arc::new(());
        let probe = |unlocked| {
            Arc::new(DropProbe {
                inner: Arc::downgrade(&registry.inner),
                unlocked,
            })
        };
        let original_dropped = Arc::new(AtomicBool::new(false));
        let pending = handle.reserve_cached(
            BoundCacheKey::new(1, Arc::clone(&anchor)),
            probe(original_dropped),
            100,
        )?;
        Box::new(pending).commit();

        let candidate_dropped = Arc::new(AtomicBool::new(false));
        let renewal = handle.reserve_cached(
            BoundCacheKey::new(1, Arc::clone(&anchor)),
            probe(Arc::clone(&candidate_dropped)),
            101,
        )?;
        assert!(candidate_dropped.load(Ordering::SeqCst));
        let busy_dropped = Arc::new(AtomicBool::new(false));
        assert!(
            handle
                .reserve_cached(
                    BoundCacheKey::new(1, Arc::clone(&anchor)),
                    probe(Arc::clone(&busy_dropped)),
                    102
                )
                .is_err()
        );
        assert!(busy_dropped.load(Ordering::SeqCst));
        drop(renewal);

        let rejected_anchor_dropped = Arc::new(AtomicBool::new(false));
        let rejected_payload_dropped = Arc::new(AtomicBool::new(false));
        let rejected_anchor = Arc::new(AnchorProbe {
            inner: Arc::downgrade(&registry.inner),
            unlocked: Arc::clone(&rejected_anchor_dropped),
        });
        assert!(
            handle
                .reserve_cached(
                    BoundCacheKey::new(2, rejected_anchor),
                    probe(Arc::clone(&rejected_payload_dropped)),
                    103
                )
                .is_err()
        );
        assert!(rejected_anchor_dropped.load(Ordering::SeqCst));
        assert!(rejected_payload_dropped.load(Ordering::SeqCst));
        drop(handle);
        drop(session);
        drop(registry);
        storage.shutdown()?;
        Ok(())
    }
}
