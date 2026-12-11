//! Short, authority-bound publication fences without a transaction across I/O.
//! Snapshot-affecting mutations must advance character_runtime revisions; its
//! fence trigger then rejects their entire SQL statement while a guard is live.
//! Reads publish current state and may overlap. A mutation's own publication is
//! exclusive, so no later read can overtake the notification it is delivering.
//!
//! Fences live in memory, never in the database: taking or dropping one writes
//! nothing and costs the writer no transaction. The writer connection's
//! `publication_fenced(character)` SQL function lets the runtime trigger see them.
//!
//! A read's fence is granted without the writer. The same trigger call that asks
//! "is this pilot fenced?" tells the registry which pilots the writer's current
//! job is changing, so the registry itself knows when a pilot is quiet: not being
//! changed now, and unchanged since a reader read them. It grants the fence at
//! that moment, under its one lock, which every trigger call also takes. The
//! exclusion is the one the writer's queue used to give (no mutation in flight
//! when the fence is taken, none let through while it is held), but a fence no
//! longer waits behind every other pilot's writes: a login takes about 22.
use super::{CharacterStateSnapshot, Error, Job, Result, Shared, Storage, characters, id};
use rusqlite::{Connection, Transaction, TransactionBehavior, functions::FunctionFlags, params};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

/// One live fence per connected session at most, so the session ceiling bounds them.
/// Tries to take a fence off the writer before queueing for one between its jobs:
/// each try is lost only to a job that changed this very pilot meanwhile.
const QUIET_GRANT_TRIES: usize = 4;
/// Longest a fence waits for the writer's current job to finish with its pilot.
/// A job is milliseconds; this only bounds a stopped writer.
const QUIET_WAIT: Duration = Duration::from_secs(30);
/// The SQL function the runtime fence trigger calls (character_runtime.rs).
pub(super) const FENCE_FUNCTION: &str = "publication_fenced";

/// Armed after the durable transition commits; an armed abandoned response must
/// revoke its old/new selected stream rather than publish a fictitious rollback.
pub trait TransitionPublication: Send + 'static {
    fn committed(&mut self);
}


/// Fences are transient and cleared on every exclusive open, so the old
/// one-per-character table holds nothing worth carrying over.
pub(super) fn migrate_shared_reads(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
      "#,
    )?;
    Ok(())
}

/// One live fence: a plain read's (shared) or an exclusive publication's.
#[derive(Clone, Copy)]
struct Release {
    character: i64,
    exclusive: bool,
}
/// A character's live fences: plain reads overlap; an exclusive one (a selection, or
/// a mutation delivering its own notification) stands alone.
#[derive(Default, Clone, Copy)]
struct FenceCounts {
    shared: u32,
    exclusive: u32,
}
enum Cleanup {
    ClosedPortraitSession { account: i64, session: [u8; 8] },
}

/// What the registry knows of the pilots, under its one lock.
#[derive(Default)]
struct FenceState {
    fences: HashMap<i64, FenceCounts>,
    /// Pilots the writer's current job is changing: the fence trigger let an update
    /// of their runtime row through. Emptied when that job ends.
    changing: HashSet<i64>,
    /// How many writer jobs have changed each pilot since this authority opened
    /// (absent: none). A reader's view of a pilot is current while this is unmoved.
    changes: HashMap<i64, u64>,
    /// Shutdown has begun: no further fence is granted.
    closed: bool,
}
pub(super) struct PublicationReleases {
    /// Pilots being published to clients at once (`[limits] character_publications`).
    max: usize,
    pending: Mutex<VecDeque<Cleanup>>,
    state: Mutex<FenceState>,
    /// Told when the writer's job ends and the pilots it changed are quiet again.
    settled: Condvar,
    /// The writer's current job has changed some pilot (so `settle` has work).
    changed: AtomicBool,
    live: AtomicUsize,
    outstanding: AtomicUsize,
    failed: AtomicBool,
    wake_subscriber: OnceLock<SyncSender<()>>,
    /// Told whenever a fence is dropped, so a request refused as busy can try
    /// again the moment the fence that refused it is gone.
    release_listener: OnceLock<Box<dyn Fn() + Send + Sync>>,
}
impl PublicationReleases {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max,
            pending: Mutex::new(VecDeque::with_capacity(max)),
            state: Mutex::new(FenceState {
                fences: HashMap::with_capacity(max),
                ..FenceState::default()
            }),
            settled: Condvar::new(),
            changed: AtomicBool::new(false),
            live: AtomicUsize::new(0),
            outstanding: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
            wake_subscriber: OnceLock::new(),
            release_listener: OnceLock::new(),
        }
    }
    pub(super) fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
    /// Whether any fence holds this character: the runtime trigger's question, asked
    /// by the writer for every update of a pilot's runtime row. An update let through
    /// marks the pilot as changing until the writer's job ends (`settle`).
    fn fenced(&self, character: i64) -> bool {
        let Ok(mut state) = self.state.lock() else {
            // A poisoned registry fences everything: never let a mutation through blind.
            return true;
        };
        if state.fences.contains_key(&character) {
            return true;
        }
        if state.changing.insert(character) {
            self.changed.store(true, Ordering::Release);
        }
        false
    }
    /// The writer's job has ended, committed or not: the pilots it changed are
    /// quiet again, and each counts one more change (a rolled-back one too, which
    /// only costs a waiting fence one more read).
    pub(super) fn settle(&self) {
        if !self.changed.swap(false, Ordering::AcqRel) {
            return;
        }
        match self.state.lock() {
            Ok(mut state) => {
                let state = &mut *state;
                for character in state.changing.drain() {
                    *state.changes.entry(character).or_default() += 1;
                }
            }
            Err(_) => self.failed.store(true, Ordering::SeqCst),
        }
        self.settled.notify_all();
    }
    /// Once the writer is not changing this pilot: how many times it has. A reader
    /// that starts after this sees every one of those changes.
    fn quiet(&self, character: i64) -> Result<u64> {
        let deadline = Instant::now() + QUIET_WAIT;
        let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
        loop {
            if self.failed.load(Ordering::SeqCst) || state.closed {
                return Err(Error::WorkerStopped);
            }
            if !state.changing.contains(&character) {
                return Ok(state.changes.get(&character).copied().unwrap_or(0));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Conflict("the writer did not finish with this character"));
            }
            state = self
                .settled
                .wait_timeout(state, left)
                .map_err(|_| Error::WorkerStopped)?
                .0;
        }
    }
    /// Take the fence if the pilot is still as a reader found them: `seen` changes
    /// and none under way. `false` when a writer job has touched them since.
    fn grant(&self, release: Release, seen: u64) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
        if self.failed.load(Ordering::SeqCst) || state.closed {
            return Err(Error::WorkerStopped);
        }
        if state.changing.contains(&release.character)
            || state.changes.get(&release.character).copied().unwrap_or(0) != seen
        {
            return Ok(false);
        }
        self.admit(&mut state, release)?;
        // Counted under the lock `close` takes, so shutdown never misses a grant.
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
    /// Shutdown: refuse while any fence is live, then grant no more.
    pub(super) fn close(&self) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
        if self.live.load(Ordering::SeqCst) != 0 {
            return Err(Error::Conflict("character publication is still active"));
        }
        state.closed = true;
        self.settled.notify_all();
        Ok(())
    }
    /// Take a fence. A plain read is refused only by an exclusive one; an exclusive
    /// fence is refused by any.
    fn register(&self, release: Release) -> Result<()> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(Error::WorkerStopped);
        }
        let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
        self.admit(&mut state, release)
    }
    fn admit(&self, state: &mut FenceState, release: Release) -> Result<()> {
        if self.live.load(Ordering::SeqCst) >= self.max {
            return Err(Error::Conflict("too many character publications"));
        }
        let counts = state.fences.entry(release.character).or_default();
        let blocked = if release.exclusive {
            counts.shared > 0 || counts.exclusive > 0
        } else {
            counts.exclusive > 0
        };
        if blocked {
            return Err(Error::PublicationBusy);
        }
        if release.exclusive {
            counts.exclusive += 1;
        } else {
            counts.shared += 1;
        }
        Ok(())
    }
    /// Drop a fence. A release that matches no live fence is an integrity failure:
    /// the writer then refuses all further work.
    fn unregister(&self, release: Release) {
        let removed = self.state.lock().is_ok_and(|mut state| {
            let fences = &mut state.fences;
            let Some(counts) = fences.get_mut(&release.character) else {
                return false;
            };
            let count = if release.exclusive {
                &mut counts.exclusive
            } else {
                &mut counts.shared
            };
            if *count == 0 {
                return false;
            }
            *count -= 1;
            if counts.shared == 0 && counts.exclusive == 0 {
                fences.remove(&release.character);
            }
            true
        });
        if !removed {
            self.failed.store(true, Ordering::SeqCst);
        } else if let Some(listener) = self.release_listener.get() {
            listener();
        }
    }
    pub(super) fn drain(&self, conn: &mut Connection) -> Result<()> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(Error::WorkerStopped);
        }
        if self.outstanding.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        // Keep the preallocated queue's capacity and never hold its mutex
        // during SQL. Guard drops perform only bounded in-memory work.
        let releases = {
            let mut pending = self.pending.lock().map_err(|_| Error::WorkerStopped)?;
            pending.drain(..).collect::<Vec<_>>()
        };
        if releases.is_empty() {
            return Ok(());
        }
        let result = (|| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for release in &releases {
                match release {
                    Cleanup::ClosedPortraitSession { account, session } => {
                        tx.prepare_cached("DELETE FROM recustomization_pending WHERE account_id=?1 AND session=?2")?.execute(params![account, session.as_slice()],
                        )?;
                    }
                }
            }
            tx.commit()?;
            self.outstanding.fetch_sub(releases.len(), Ordering::SeqCst);
            Ok(())
        })();
        if result.is_err() {
            // Never execute another job after a failed cleanup.
            self.failed.store(true, Ordering::SeqCst);
        }
        result
    }
}

/// Let the writer's runtime fence trigger read the in-memory fences.
pub(super) fn install_fence_function(
    conn: &Connection,
    releases: Arc<PublicationReleases>,
) -> Result<()> {
    conn.create_scalar_function(
        FENCE_FUNCTION,
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
        move |context| Ok(releases.fenced(context.get::<i64>(0)?)),
    )?;
    Ok(())
}

/// For any connection that is not the running server's writer (offline tools, tests):
/// fences live only in that writer, which holds the database's exclusive lock, so this
/// connection sees none and the runtime trigger never refuses on a fence.
pub fn register_unfenced(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        FENCE_FUNCTION,
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(false),
    )?;
    Ok(())
}

// This token may be dropped on the writer when an acquisition reply is
// abandoned. It must not retain Shared or try to join that same writer.
pub(super) struct ReleaseToken {
    release: Option<Release>,
    releases: Arc<PublicationReleases>,
}

/// Non-owning writer resources: no Shared/Storage is retained by a token that
/// might be dropped on the authority writer after its caller disconnects.
pub(super) struct PublicationResources {
    releases: Arc<PublicationReleases>,
}
/// A mutation's exclusive fence, taken inside its transaction. Dropped before
/// `committed` (the transaction rolled back), it lets the fence go, as the rollback
/// of a fence row did.
pub(super) struct PendingPublication {
    release: Option<Release>,
    resources: PublicationResources,
}
impl PendingPublication {
    /// Call immediately after the transaction containing the fence commits.
    pub(super) fn committed(mut self) -> ReleaseToken {
        let release = self.release.take();
        self.resources.releases.live.fetch_add(1, Ordering::SeqCst);
        ReleaseToken {
            release,
            releases: Arc::clone(&self.resources.releases),
        }
    }
}
impl Drop for PendingPublication {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            self.resources.releases.unregister(release);
        }
    }
}
pub(super) fn fence_in_transaction(
    _tx: &rusqlite::Transaction<'_>,
    character: i64,
    resources: PublicationResources,
) -> Result<PendingPublication> {
    let release = Release {
        character,
        exclusive: true,
    };
    resources.releases.register(release)?;
    Ok(PendingPublication {
        release: Some(release),
        resources,
    })
}
impl Drop for ReleaseToken {
    fn drop(&mut self) {
        let Some(release) = self.release.take() else {
            return;
        };
        self.releases.unregister(release);
        self.releases.live.fetch_sub(1, Ordering::SeqCst);
        if let Some(subscriber) = self.releases.wake_subscriber.get() {
            let _ = subscriber.try_send(());
        }
    }
}

/// Owns only a writer wake and release queue, never a Storage/Shared reference.
/// Drop after the exact login has been revoked, before admitting a replacement.
pub struct RecustomizationSessionGuard {
    account: i64,
    session: [u8; 8],
    releases: Arc<PublicationReleases>,
    wake: Option<SyncSender<Job>>,
}
impl Drop for RecustomizationSessionGuard {
    fn drop(&mut self) {
        match self.releases.pending.lock() {
            Ok(mut pending) if pending.len() < self.releases.max => {
                self.releases.outstanding.fetch_add(1, Ordering::SeqCst);
                pending.push_back(Cleanup::ClosedPortraitSession {
                    account: self.account,
                    session: self.session,
                });
            }
            _ => self.releases.failed.store(true, Ordering::SeqCst),
        }
        if let Some(wake) = self.wake.take()
            && let Err(mpsc::TrySendError::Disconnected(_)) = wake.try_send(Box::new(|_| {}))
        {
            self.releases.failed.store(true, Ordering::SeqCst);
        }
        self.releases.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Non-clone reservation for one consistent, playable owned-character
/// snapshot. Drop releases its fence in memory, without SQL or a blocking send.
/// It is not durable selection state and does not implement session mutation.
pub struct CharacterPublicationGuard {
    token: Option<ReleaseToken>,
    _owner: Arc<Shared>,
}
impl Drop for CharacterPublicationGuard {
    fn drop(&mut self) {
        drop(self.token.take());
    }
}

/// The owned, playable pilot a publication is about: a read, nothing written.
/// Selection also refuses a pilot whose customization is forced or incomplete.
fn publishable(
    conn: &mut Connection,
    account: i64,
    character: i64,
    require_selection_ready: bool,
) -> Result<CharacterStateSnapshot> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let snapshot = characters::snapshot_in_transaction(&tx, account, character)?;
    if require_selection_ready {
        super::character_recustomization::require_ready_in_transaction(&tx, account, character)?;
    }
    if snapshot.delete_prepare_time.is_some_and(|time| time > 0) {
        return Err(Error::Conflict("character is pending deletion"));
    }
    tx.commit()?;
    Ok(snapshot)
}
/// The fence a publication takes. Selecting a character transitions its session,
/// so it excludes every other publication. Plain reads exclude only an exclusive one.
fn fence_for(character: i64, require_selection_ready: bool) -> Release {
    Release {
        character,
        exclusive: require_selection_ready,
    }
}
/// Take the fence on the writer, between its jobs: no mutation is in flight while
/// the snapshot is read and the fence is taken. The way a fence is taken when the
/// pilot would not stay quiet for a reader (`reserve_character_publication_kind`).
fn acquire(
    conn: &mut Connection,
    account: i64,
    character: i64,
    releases: Arc<PublicationReleases>,
    require_selection_ready: bool,
) -> Result<(CharacterStateSnapshot, ReleaseToken)> {
    let snapshot = publishable(conn, account, character, require_selection_ready)?;
    let release = fence_for(character, require_selection_ready);
    releases.register(release)?;
    releases.live.fetch_add(1, Ordering::SeqCst);
    Ok((
        snapshot,
        ReleaseToken {
            release: Some(release),
            releases,
        },
    ))
}

impl Storage {
    /// Called after every dropped publication fence (bounded work, no I/O): lets
    /// a request refused as busy retry as soon as the fence is gone. One listener.
    pub fn on_publication_release(&self, listener: Box<dyn Fn() + Send + Sync>) -> Result<()> {
        self.shared
            .character_publications
            .release_listener
            .set(listener)
            .map_err(|_| Error::Conflict("publication release listener already installed"))
    }
    /// One coalescing, bounded wake stream for an authority that must retry
    /// publication admission after guards are released. The writer still
    /// drains and validates all queued releases before executing its next job.
    pub fn subscribe_publication_releases(&self) -> Result<mpsc::Receiver<()>> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.shared
            .character_publications
            .wake_subscriber
            .set(sender)
            .map_err(|_| Error::Conflict("publication release subscriber already installed"))?;
        Ok(receiver)
    }
    /// Register a bounded exact-session cleanup before making the login visible.
    /// The guard must be dropped after its session is revoked.
    pub fn recustomization_session_guard(
        &self,
        account_id: u64,
        session_id: u64,
    ) -> Result<RecustomizationSessionGuard> {
        let account = id(account_id)?;
        if session_id == 0 {
            return Err(Error::Invalid("invalid portrait session"));
        }
        let state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        let wake = state.sender.as_ref().ok_or(Error::WorkerStopped)?.clone();
        let releases = Arc::clone(&self.shared.character_publications);
        if releases.failed.load(Ordering::SeqCst) {
            return Err(Error::WorkerStopped);
        }
        releases.live.fetch_add(1, Ordering::SeqCst);
        Ok(RecustomizationSessionGuard {
            account,
            session: session_id.to_le_bytes(),
            releases,
            wake: Some(wake),
        })
    }
    pub(super) fn publication_resources(&self) -> Result<PublicationResources> {
        let state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        state.sender.as_ref().ok_or(Error::WorkerStopped)?;
        Ok(PublicationResources {
            releases: Arc::clone(&self.shared.character_publications),
        })
    }
    pub(super) fn publication_guard(&self, token: ReleaseToken) -> CharacterPublicationGuard {
        CharacterPublicationGuard {
            token: Some(token),
            _owner: Arc::clone(&self.shared),
        }
    }
    /// Read the owned current pilot and take a fence that holds them as read: no
    /// mutation of that pilot is in flight when the fence is taken, and none is let
    /// through while it is held (see `reserve_character_publication_kind`).
    pub fn reserve_character_publication(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<(CharacterStateSnapshot, CharacterPublicationGuard)> {
        self.reserve_character_publication_kind(account_id, character_id, false)
    }
    /// Selection alone must reject forced/incomplete customization in the same
    /// transaction that reserves the initial character publication.
    pub fn reserve_character_selection_publication(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<(CharacterStateSnapshot, CharacterPublicationGuard)> {
        self.reserve_character_publication_kind(account_id, character_id, true)
    }
    /// Off the writer: wait until the writer is not changing this pilot, read them on
    /// a reader, then take the fence if no writer job has touched them since. The
    /// read is then exactly what the fence holds. Ownership and readiness are checked
    /// before any fence exists, so a request for someone else's pilot fences nobody.
    /// A pilot who will not stay quiet (rare: they are being written again and again)
    /// queues for a fence between the writer's jobs instead, as every fence once did.
    fn reserve_character_publication_kind(
        &self,
        account_id: u64,
        character_id: u64,
        require_selection_ready: bool,
    ) -> Result<(CharacterStateSnapshot, CharacterPublicationGuard)> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        let releases = &self.shared.character_publications;
        let release = fence_for(character, require_selection_ready);
        for _ in 0..QUIET_GRANT_TRIES {
            let seen = releases.quiet(character)?;
            let snapshot = self
                .read(move |conn| publishable(conn, account, character, require_selection_ready))?;
            if releases.grant(release, seen)? {
                return Ok((
                    snapshot,
                    CharacterPublicationGuard {
                        token: Some(ReleaseToken {
                            release: Some(release),
                            releases: Arc::clone(releases),
                        }),
                        _owner: Arc::clone(&self.shared),
                    },
                ));
            }
        }
        self.reserve_between_writer_jobs(account, character, require_selection_ready)
    }
    /// Acquire on the writer, between jobs: a read-only transaction reads owned
    /// current state and the fence is taken in memory, atomically with respect to
    /// every mutation. Holding lifecycle through the reply excludes queued-acquire
    /// shutdown races; the writer operation never acquires that mutex.
    fn reserve_between_writer_jobs(
        &self,
        account: i64,
        character: i64,
        require_selection_ready: bool,
    ) -> Result<(CharacterStateSnapshot, CharacterPublicationGuard)> {
        let (tx, rx) = mpsc::sync_channel(1);
        let state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        let sender = state.sender.as_ref().ok_or(Error::WorkerStopped)?;
        let releases = Arc::clone(&self.shared.character_publications);
        let profiled = self.shared.profile_storage.load(Ordering::Acquire);
        let queued = std::time::Instant::now();
        sender
            .send(Box::new(move |conn| {
                let started = std::time::Instant::now();
                let acquired = acquire(conn, account, character, releases, require_selection_ready);
                let _ = tx.send((acquired, started - queued, started.elapsed()));
            }))
            .map_err(|_| Error::WorkerStopped)?;
        let (acquired, waited, ran) = rx.recv().map_err(|_| Error::WorkerStopped)?;
        if self.shared.ledger.on.load(Ordering::Acquire) {
            self.shared
                .note(true, super::LEDGER_RESERVE, 0, ran, waited, false);
        }
        if profiled {
            let total = queued.elapsed();
            if total >= super::slow_storage() {
                eprintln!(
                    "slow storage: writer {:.2} ms publication reserve for {character} (queue {:.2}, run {:.2} ms)",
                    super::ms(total),
                    super::ms(waited),
                    super::ms(ran)
                );
            }
        }
        let (snapshot, token) = acquired?;
        let guard = CharacterPublicationGuard {
            token: Some(token),
            _owner: Arc::clone(&self.shared),
        };
        drop(state);
        Ok((snapshot, guard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use std::{thread, time::Duration};
    use tempfile::tempdir;

    #[test]
    fn owned_snapshot_fences_raw_mutations_then_releases_and_retries() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("publication.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Publication Pilot", 1))?;
        // Ownership alone does not identify every snapshot dependency: items
        // located in the active ship also affect the selected character.
        for (item, location) in [(800_000_001, 42), (800_000_002, created.ship_item_id)] {
            db.create_inventory_item(crate::inventory::InventoryItem {
                item: crate::Item {
                    id: item,
                    type_id: 34,
                    owner_id: 2,
                    location_id: location,
                    quantity: 1,
                },
                flag_id: 4,
                encoded_singleton: 0,
            })?;
        }
        let (snapshot, guard) = db.reserve_character_publication(1, created.character_id)?;
        assert!(
            db.reserve_character_publication(2, created.character_id)
                .is_err()
        );
        assert!(matches!(db.shutdown(), Err(Error::Conflict(_))));
        // Fences live in the writer, so every attempt runs there, as all mutation does.
        let refused = |sql: &'static str, location: Option<i64>| -> Result<bool> {
            db.call(move |conn| {
                Ok(match location {
                    Some(location) => conn.execute(sql, [location]),
                    None => conn.execute(sql, []),
                }
                .is_err())
            })
        };
        for location in [created.character_id, created.ship_item_id] {
            assert!(refused("INSERT INTO items VALUES(800000003,34,2,?1,1)", Some(location as i64))?);
            assert!(refused("UPDATE items SET location_id=?1 WHERE id=800000001", Some(location as i64))?);
        }
        assert!(refused("UPDATE item_metadata SET flag_id=5 WHERE item_id=800000002", None)?);
        assert!(refused("DELETE FROM item_metadata WHERE item_id=800000002", None)?);
        for statement in [
            "UPDATE wallets SET balance=42",
            "INSERT OR REPLACE INTO wallets(id,balance,allow_negative) SELECT id,42,0 FROM wallets",
            "UPDATE character_wallets SET wallet_id=wallet_id",
            "DELETE FROM character_wallets",
            "UPDATE items SET location_id=42",
            "UPDATE item_metadata SET flag_id=5",
            "UPDATE characters SET name='Changed Pilot'",
            "UPDATE characters SET account_id=2",
            "UPDATE characters SET delete_prepare_time=42",
            "UPDATE character_customization SET appearance=x'0001'",
            "DELETE FROM character_customization",
            "UPDATE character_runtime SET data_revision=data_revision+1",
        ] {
            assert!(refused(statement, None)?, "{statement}");
            assert_eq!(
                db.character_state_snapshot(1, created.character_id)?,
                snapshot
            );
        }
        drop(guard);
        db.flush()?; // also a barrier for the checked queued release
        let current = db.character_state_snapshot(1, created.character_id)?;
        assert_eq!(current, snapshot);
        let (_, retry) = db.reserve_character_publication(1, created.character_id)?;
        drop(retry);
        db.shutdown()?; // drains a queued release even if the wake has not run
        Ok(())
    }

    #[test]
    fn reads_overlap_but_exclude_mutations_and_exclusive_publications() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("shared.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Shared Pilot", 1))?;
        let character = created.character_id as i64;
        let exclusive = |db: &Storage| {
            let resources = db.publication_resources()?;
            db.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let pending = fence_in_transaction(&tx, character, resources)?;
                tx.commit()?;
                Ok(pending.committed())
            })
        };
        let (_, first) = db.reserve_character_publication(1, created.character_id)?;
        let (_, second) = db.reserve_character_publication(1, created.character_id)?;
        assert!(matches!(exclusive(&db), Err(Error::PublicationBusy)));
        drop(first);
        db.flush()?;
        // One remaining reader still holds the fence closed.
        assert!(matches!(exclusive(&db), Err(Error::PublicationBusy)));
        drop(second);
        db.flush()?;
        let token = exclusive(&db)?;
        assert!(matches!(
            db.reserve_character_publication(1, created.character_id),
            Err(Error::PublicationBusy)
        ));
        drop(token);
        db.flush()?;
        drop(db.reserve_character_publication(1, created.character_id)?);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn abandoned_writer_reply_and_last_owner_drop_release_without_join_deadlock() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("abandoned.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Abandoned Pilot", 1))?;
        let releases = Arc::clone(&db.shared.character_publications);
        db.call(move |conn| {
            let (_snapshot, token) =
                acquire(conn, 1, created.character_id as i64, releases, false)?;
            let (send, receive) = mpsc::sync_channel(1);
            assert!(send.send(token).is_ok());
            drop(receive); // the worker drops a token which owns no Shared
            Ok(())
        })?;
        let (_, guard) = db.reserve_character_publication(1, created.character_id)?;
        let releases = Arc::clone(&db.shared.character_publications);
        drop(db);
        let (done, completed) = mpsc::sync_channel(1);
        let dropper = thread::spawn(move || {
            drop(guard);
            done.send(()).unwrap();
        });
        completed
            .recv_timeout(Duration::from_secs(5))
            .expect("last owner drop deadlocked");
        dropper.join().unwrap();
        assert_eq!(releases.live(), 0);
        assert_eq!(releases.outstanding.load(Ordering::SeqCst), 0);
        let reopened = Storage::open(&path, 2)?;
        reopened.shutdown()?;
        Ok(())
    }

    #[test]
    fn plain_reads_overlap_and_an_exclusive_fence_stands_alone() {
        let fences = PublicationReleases::new(16);
        let read = Release { character: 7, exclusive: false };
        let exclusive = Release { character: 7, exclusive: true };
        assert!(fences.register(read).is_ok());
        assert!(fences.register(read).is_ok());
        assert!(matches!(fences.register(exclusive), Err(Error::PublicationBusy)));
        assert!(fences.fenced(7) && !fences.fenced(8));
        fences.unregister(read);
        fences.unregister(read);
        assert!(!fences.fenced(7));
        assert!(fences.register(exclusive).is_ok());
        assert!(matches!(fences.register(read), Err(Error::PublicationBusy)));
        fences.unregister(exclusive);
        assert!(!fences.failed.load(Ordering::SeqCst));
        // A release with no live fence is an integrity failure.
        fences.unregister(exclusive);
        assert!(fences.failed.load(Ordering::SeqCst));
        assert!(matches!(fences.register(read), Err(Error::WorkerStopped)));
    }

    #[test]
    fn a_fence_waits_for_the_job_changing_its_pilot_and_reads_what_it_committed() -> Result<()> {
        const BUMP: &str =
            "UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1";
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("quiet.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Quiet Pilot", 1))?;
        let other = db.create_character_transaction(command(2, "Other Pilot", 2))?;
        let before = db.character_state_snapshot(1, created.character_id)?;
        let character = created.character_id as i64;
        // A writer job changes the pilot, then stays inside its transaction.
        let (changed, changing) = mpsc::sync_channel(1);
        let (finish, finishing) = mpsc::sync_channel::<()>(1);
        let writing = db.clone();
        let writer = thread::spawn(move || {
            writing.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(BUMP, [character])?;
                changed.send(()).unwrap();
                finishing.recv().unwrap();
                tx.commit()?;
                Ok(())
            })
        });
        changing.recv_timeout(Duration::from_secs(5)).unwrap();
        // Another pilot's fence is granted at once: that job is not changing them.
        drop(db.reserve_character_publication(2, other.character_id)?);
        // This pilot's fence waits for the job, then reads what it committed.
        let reserving = db.clone();
        let (reserved, result) = mpsc::sync_channel(1);
        let reserve = thread::spawn(move || {
            reserved
                .send(reserving.reserve_character_publication(1, created.character_id))
                .ok();
        });
        assert!(
            result.recv_timeout(Duration::from_millis(200)).is_err(),
            "a fence was granted while its pilot was being changed"
        );
        finish.send(()).unwrap();
        writer.join().unwrap()?;
        let (snapshot, guard) = result.recv_timeout(Duration::from_secs(5)).unwrap()?;
        reserve.join().unwrap();
        assert_eq!(snapshot.data_revision, before.data_revision + 1);
        // Held, the fence refuses the next change of that pilot, and only theirs.
        let refused = |pilot: i64| db.call(move |conn| Ok(conn.execute(BUMP, [pilot]).is_err()));
        assert!(refused(character)?);
        assert!(!refused(other.character_id as i64)?);
        drop(guard);
        assert!(!refused(character)?);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn a_fence_skips_the_writers_queue_holds_off_shutdown_and_a_failed_release_stops_the_writer()
    -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("lifecycle.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Lifecycle Pilot", 1))?;
        // The writer is busy with a job that has nothing to do with this pilot.
        let (entered, active) = mpsc::sync_channel(1);
        let (finish, finishing) = mpsc::sync_channel(1);
        let blocking = db.clone();
        let blocker = thread::spawn(move || {
            blocking.call(move |_| {
                entered.send(()).unwrap();
                finishing.recv().unwrap();
                Ok(())
            })
        });
        active.recv_timeout(Duration::from_secs(5)).unwrap();
        // The fence does not wait for it, and a live fence refuses shutdown.
        let (_, guard) = db.reserve_character_publication(1, created.character_id)?;
        assert!(matches!(db.shutdown(), Err(Error::Conflict(_))));
        finish.send(()).unwrap();
        blocker.join().unwrap()?;
        // Take the guard's fence away under it, so its own release fails.
        db.shared.character_publications.unregister(Release {
            character: created.character_id as i64,
            exclusive: false,
        });
        drop(guard);
        assert!(matches!(db.status(), Err(Error::WorkerStopped)));
        assert!(db.shutdown().is_err());
        drop(db);
        let reopened = Storage::open(&path, 2)?;
        assert!(
            reopened
                .reserve_character_publication(1, created.character_id)
                .is_ok()
        );
        reopened.shutdown()?;
        Ok(())
    }
}
