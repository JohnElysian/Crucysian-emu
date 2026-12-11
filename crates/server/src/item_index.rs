//! The items of the pilots in play, held in memory as ready-to-send rows.
//!
//! SQLite stays the authority. A pilot's items are read the first time a reply
//! needs them, on the writer thread between commits, so startup never reads the
//! universe and memory follows the pilots in play, not every pilot there is.
//! `item_feed` keeps every held owner current before a writer call returns. Each
//! batch holds all affected owner locks until every row has changed; a revision
//! guard rejects reads spanning a commit or refresh. When more owners are held
//! than the limit allows, the least recently read are dropped; a later read loads
//! them again. A snapshot shares chunks rather than copying all rows, while
//! snapshot and response costs still grow with the returned data.
//!
//! Rows sit in immutable chunks of up to `CHUNK_ROWS`. A change copies one chunk, and a
//! reader only ever holds references, so readers and the writer never wait on each
//! other for longer than it takes to swap a pointer.
use crate::{
    inventory_descriptor::{ROW_BYTES, RowsetTemplate, prepared_row},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::Result;
use crucysian_protocol::Limits;
use crucysian_storage::{
    docked_inventory::{MAX_STATION, MIN_STATION},
    item_feed::{ItemChange, ItemFeed, ProjectedItem},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{BuildHasherDefault, Hasher},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

const CHUNK_ROWS: usize = 256;

/// Item and owner IDs are unique integers, so one multiply is all the mixing needed.
#[derive(Default)]
struct IdHasher(u64);
impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}
type IdMap<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;

#[derive(Clone, Default)]
struct Chunk {
    ids: Vec<u64>,
    bytes: Vec<u8>,
}
impl Chunk {
    fn row(&self, index: usize) -> std::ops::Range<usize> {
        index * ROW_BYTES..(index + 1) * ROW_BYTES
    }
    fn insert(&mut self, id: u64, row: &[u8; ROW_BYTES]) -> bool {
        match self.ids.binary_search(&id) {
            Ok(index) => {
                let range = self.row(index);
                self.bytes[range].copy_from_slice(row);
                false
            }
            Err(index) => {
                self.ids.insert(index, id);
                let at = index * ROW_BYTES;
                self.bytes.splice(at..at, row.iter().copied());
                true
            }
        }
    }
    fn remove(&mut self, id: u64) -> bool {
        let Ok(index) = self.ids.binary_search(&id) else {
            return false;
        };
        self.ids.remove(index);
        let range = self.row(index);
        self.bytes.drain(range);
        true
    }
}

/// One owner's rows in one location, in item ID order.
#[derive(Default)]
struct Place {
    chunks: Vec<Arc<Chunk>>,
    rows: usize,
}
impl Place {
    fn chunk_for(&self, id: u64) -> usize {
        self.chunks
            .partition_point(|chunk| chunk.ids.first().is_some_and(|first| *first <= id))
            .saturating_sub(1)
    }
    fn insert(&mut self, id: u64, row: &[u8; ROW_BYTES]) {
        if self.chunks.is_empty() {
            self.chunks.push(Arc::new(Chunk::default()));
        }
        let mut at = self.chunk_for(id);
        if self.chunks[at].ids.len() >= CHUNK_ROWS {
            if at + 1 == self.chunks.len() && self.chunks[at].ids.last().is_some_and(|l| *l < id) {
                // New items arrive in rising ID order, so a bulk grant fills chunks.
                self.chunks.push(Arc::new(Chunk::default()));
                at += 1;
            } else {
                let full = Arc::make_mut(&mut self.chunks[at]);
                let half = full.ids.len() / 2;
                let right = Chunk {
                    ids: full.ids.split_off(half),
                    bytes: full.bytes.split_off(half * ROW_BYTES),
                };
                self.chunks.insert(at + 1, Arc::new(right));
                at = self.chunk_for(id);
            }
        }
        if Arc::make_mut(&mut self.chunks[at]).insert(id, row) {
            self.rows += 1;
        }
    }
    fn remove(&mut self, id: u64) {
        if self.chunks.is_empty() {
            return;
        }
        let at = self.chunk_for(id);
        if Arc::make_mut(&mut self.chunks[at]).remove(id) {
            self.rows -= 1;
            if self.chunks[at].ids.is_empty() {
                self.chunks.remove(at);
            }
        }
    }
}

#[derive(Default)]
struct OwnerRows {
    places: BTreeMap<u64, Place>,
    named: IdMap<Arc<crucysian_storage::location_lookup::DockedItemLocation>>,
}
/// One held owner: its rows, and when a reader last asked for them.
struct OwnerEntry {
    rows: RwLock<OwnerRows>,
    used: AtomicU64,
}

/// A consistent set of rows, held by reference. Copying them happens later, on the
/// reply's own worker, and holds no lock at all.
#[derive(Clone, Default)]
pub struct RowSnapshot {
    chunks: Vec<Arc<Chunk>>,
    rows: usize,
}
impl RowSnapshot {
    pub fn rows(&self) -> usize {
        self.rows
    }
    fn add(&mut self, place: &Place) {
        self.chunks.extend(place.chunks.iter().cloned());
        self.rows += place.rows;
    }
}

/// A reply ready to encode: its template plus the rows that go in it.
pub struct PreparedRows {
    pub template: Arc<RowsetTemplate>,
    pub rows: RowSnapshot,
}
impl PreparedRows {
    pub fn encode(&self, limits: Limits) -> Result<Vec<u8>> {
        self.template.encode(
            self.rows.rows,
            self.rows.chunks.iter().map(|chunk| chunk.bytes.as_slice()),
            limits,
        )
    }
    pub fn encoded_len_estimate(&self) -> usize {
        self.rows.rows.saturating_mul(ROW_BYTES)
    }
}

/// Reads an owner's items into the index the first time a reply needs them.
struct Loader {
    storage: crucysian_storage::Storage,
    work: crate::blocking_work::BlockingWork,
}

pub struct ItemIndex {
    types: Arc<InventoryTypeCatalog>,
    plain: Arc<RowsetTemplate>,
    owners: RwLock<IdMap<Arc<OwnerEntry>>>,
    /// Where each held item is now, used only by the writer thread to find the old row.
    places: Mutex<IdMap<(u64, u64)>>,
    skipped: AtomicU64,
    // Odd while a committed change has not reached this projection.
    revision: AtomicU64,
    published: tokio::sync::Notify,
    /// Owners held at most (`limits.item_owners`).
    capacity: usize,
    /// Orders reads, so the least recently read owner can be found.
    clock: AtomicU64,
    loader: OnceLock<Loader>,
}
impl ItemIndex {
    pub fn new(types: Arc<InventoryTypeCatalog>, plain: RowsetTemplate, capacity: usize) -> Self {
        Self {
            types,
            plain: Arc::new(plain),
            owners: RwLock::default(),
            places: Mutex::default(),
            skipped: AtomicU64::new(0),
            revision: AtomicU64::new(0),
            published: tokio::sync::Notify::new(),
            capacity: capacity.max(1),
            clock: AtomicU64::new(0),
            loader: OnceLock::new(),
        }
    }
    /// Follow `storage`'s commits and read owners from it on demand.
    pub fn attach(
        self: &Arc<Self>,
        storage: &crucysian_storage::Storage,
        work: crate::blocking_work::BlockingWork,
    ) -> Result<()> {
        storage.attach_item_feed(self)?;
        self.loader
            .set(Loader {
                storage: storage.clone(),
                work,
            })
            .map_err(|_| anyhow::anyhow!("item index already attached"))?;
        Ok(())
    }
    /// Rows the type catalog could not describe, so no client could display them.
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }
    /// Owners held now.
    pub fn held(&self) -> usize {
        self.owners.read().map_or(0, |owners| owners.len())
    }
    fn read_owner<T>(
        &self,
        owner: u64,
        read: impl FnOnce(&OwnerRows) -> T,
    ) -> crucysian_storage::Result<T> {
        use crucysian_storage::Error;
        let revision = self.revision.load(Ordering::Acquire);
        if revision & 1 != 0 {
            return Err(Error::PublicationBusy);
        }
        let entry = self
            .owners
            .read()
            .map_err(|_| Error::Integrity("item owner index poisoned".into()))?
            .get(&owner)
            .cloned()
            .ok_or(Error::ItemOwnerUnloaded)?;
        entry
            .used
            .store(self.clock.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        let rows = entry
            .rows
            .read()
            .map_err(|_| Error::Integrity("item rows poisoned".into()))?;
        let result = read(&rows);
        if self.revision.load(Ordering::Acquire) != revision {
            return Err(Error::PublicationBusy);
        }
        Ok(result)
    }
    /// Read `owner`'s rows. Wait on publication, not on SQL or a polling loop: a
    /// read racing a commit retries coherently rather than reporting Server busy,
    /// and an owner not held yet is read in first.
    pub(crate) async fn read_consistent<T>(
        &self,
        owner: u64,
        mut read: impl FnMut() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = self.published.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            match read() {
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::PublicationBusy)
                    ) =>
                {
                    tokio::time::timeout_at(deadline, ready)
                        .await
                        .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::ItemOwnerUnloaded)
                    ) =>
                {
                    anyhow::ensure!(
                        tokio::time::Instant::now() < deadline,
                        crucysian_storage::Error::PublicationBusy
                    );
                    self.load(owner).await?;
                }
                result => return result,
            }
        }
    }
    /// Read `owner`'s items in the background, as the dogma world is prefetched while
    /// character selection is shown: the first in-game read (a location lookup, logged
    /// in in space) then finds them held. Best effort: a busy pool or an error leaves
    /// the load to that first read.
    pub fn prefetch(&self, owner: u64) {
        let held = self
            .owners
            .read()
            .is_ok_and(|owners| owners.get(&owner).is_some());
        if held {
            return;
        }
        if let Some(loader) = self.loader.get() {
            let storage = loader.storage.clone();
            let _ = loader.work.submit(move || storage.load_item_owner(owner));
        }
    }
    /// Read `owner`'s items in from storage (a no-op if another read did first).
    async fn load(&self, owner: u64) -> anyhow::Result<()> {
        let loader = self
            .loader
            .get()
            .ok_or_else(|| anyhow::anyhow!("item index is not attached to storage"))?;
        let storage = loader.storage.clone();
        loader
            .work
            .submit(move || storage.load_item_owner(owner))?
            .await??;
        Ok(())
    }
    pub fn stations(&self, owner: u64) -> crucysian_storage::Result<Vec<(u64, u64)>> {
        self.read_owner(owner, |rows| {
            rows.places
                .range(MIN_STATION as u64..MAX_STATION as u64)
                .filter(|(_, place)| place.rows > 0)
                .map(|(station, place)| (*station, place.rows as u64))
                .collect()
        })
    }
    pub fn location(&self, owner: u64, location: u64) -> crucysian_storage::Result<RowSnapshot> {
        self.read_owner(owner, |rows| {
            let mut snapshot = RowSnapshot::default();
            if let Some(place) = rows.places.get(&location) {
                snapshot.add(place);
            }
            snapshot
        })
    }
    pub fn all_stations(&self, owner: u64) -> crucysian_storage::Result<RowSnapshot> {
        self.read_owner(owner, |rows| {
            let mut snapshot = RowSnapshot::default();
            for (_, place) in rows.places.range(MIN_STATION as u64..MAX_STATION as u64) {
                snapshot.add(place);
            }
            snapshot
        })
    }
    /// Own named singleton identities at any station, including a ship's contents.
    /// Names share the item commit/revision and never require a writer turn.
    pub fn names(
        &self,
        owner: u64,
        requested: &[u64],
    ) -> crucysian_storage::Result<
        Vec<(
            Arc<crucysian_storage::location_lookup::DockedItemLocation>,
            u64,
        )>,
    > {
        self.read_owner(owner, |rows| {
            requested
                .iter()
                .filter_map(|id| {
                    let named = rows.named.get(id)?;
                    let mut location = named.item.item.location_id;
                    for _ in 0..8 {
                        if (MIN_STATION as u64..MAX_STATION as u64).contains(&location) {
                            return Some((Arc::clone(named), location));
                        }
                        location = rows.named.get(&location)?.item.item.location_id;
                    }
                    None
                })
                .collect()
        })
    }
    /// Encode a SQL-authorized bulk snapshot without materializing a graph node
    /// arena per row. The writer remains free while this bounded worker prepares
    /// immutable chunks, and outbound encoding shares the same rowset template.
    pub(crate) fn prepare_items(
        &self,
        items: Vec<crucysian_storage::inventory::InventoryItem>,
    ) -> Result<PreparedRows> {
        let mut snapshot = RowSnapshot::default();
        let mut chunk = Chunk::default();
        for item in items {
            let row = prepared_row(&item, &self.types.classify(item.item.type_id)?)?;
            chunk.ids.push(item.item.id);
            chunk.bytes.extend_from_slice(&row);
            snapshot.rows += 1;
            if chunk.ids.len() == CHUNK_ROWS {
                snapshot.chunks.push(Arc::new(std::mem::take(&mut chunk)));
            }
        }
        if !chunk.ids.is_empty() {
            snapshot.chunks.push(Arc::new(chunk));
        }
        Ok(self.plain_reply(snapshot))
    }
    /// A ready reply holding these rows as the whole result.
    pub fn plain_reply(&self, rows: RowSnapshot) -> PreparedRows {
        PreparedRows {
            template: Arc::clone(&self.plain),
            rows,
        }
    }

    /// A ready row for this item, or None (counted) when no client could show it.
    fn row(&self, projected: &ProjectedItem) -> Option<[u8; ROW_BYTES]> {
        let item = &projected.item;
        match self
            .types
            .classify(item.item.type_id)
            .and_then(|kind| prepared_row(item, &kind))
        {
            Ok(row) => Some(row),
            Err(_) => {
                self.skipped.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
    /// Drop the least recently read owners, an eighth of the limit at a time so the
    /// scan is rare. The owner just read in is the most recent, so it stays.
    fn evict(&self, owners: &mut IdMap<Arc<OwnerEntry>>, places: &mut IdMap<(u64, u64)>) {
        let keep = self.capacity - self.capacity / 8;
        if owners.len() <= self.capacity {
            return;
        }
        let mut by_use: Vec<(u64, u64)> = owners
            .iter()
            .map(|(id, entry)| (entry.used.load(Ordering::Relaxed), *id))
            .collect();
        let excess = owners.len() - keep;
        by_use.select_nth_unstable(excess - 1);
        for (_, id) in &by_use[..excess] {
            let Some(entry) = owners.remove(id) else { continue };
            // Readers holding this entry keep reading the rows they already have.
            if let Ok(rows) = entry.rows.read() {
                for place in rows.places.values() {
                    for chunk in &place.chunks {
                        for item in &chunk.ids {
                            places.remove(item);
                        }
                    }
                }
            }
        }
    }

    fn update<'a>(
        &self,
        changes: impl Iterator<Item = (u64, Option<&'a ProjectedItem>)>,
    ) -> crucysian_storage::Result<()> {
        use crucysian_storage::Error;
        let mut places = self
            .places
            .lock()
            .map_err(|_| Error::Integrity("item place index poisoned".into()))?;
        let mut prepared = Vec::new();
        let mut affected = BTreeSet::new();
        let entries: Vec<_> = {
            // Only held owners follow changes; the rest are read in when needed.
            let owners = self
                .owners
                .read()
                .map_err(|_| Error::Integrity("item owner index poisoned".into()))?;
            for (id, item) in changes {
                let old = places.get(&id).copied();
                let new = item
                    .filter(|projected| owners.contains_key(&projected.item.item.owner_id))
                    .and_then(|projected| {
                        let item = &projected.item;
                        self.row(projected)
                            .map(|row| (item.item.owner_id, item.item.location_id, row))
                    });
                if old.is_none() && new.is_none() {
                    continue;
                }
                if let Some((owner, _)) = old {
                    affected.insert(owner);
                }
                if let Some((owner, _, _)) = &new {
                    affected.insert(*owner);
                }
                let named = item.and_then(named);
                prepared.push((id, old, new, named));
            }
            affected
                .into_iter()
                .filter_map(|id| owners.get(&id).map(|entry| (id, Arc::clone(entry))))
                .collect()
        };
        // Stable ID order; acquire ALL affected owners before changing any row.
        // Unrelated players keep reading their own owner without this lock set.
        let mut locked = entries
            .iter()
            .map(|(id, entry)| {
                entry
                    .rows
                    .write()
                    .map(|rows| (*id, rows))
                    .map_err(|_| Error::Integrity("item rows poisoned".into()))
            })
            .collect::<crucysian_storage::Result<Vec<_>>>()?;
        for (id, old, new, named) in prepared {
            if let Some((owner, location)) = old
                && new.as_ref().map(|(o, l, _)| (*o, *l)) != old
            {
                if let Ok(at) = locked.binary_search_by_key(&owner, |(id, _)| *id) {
                    let rows = &mut locked[at].1;
                    rows.named.remove(&id);
                    if let Some(place) = rows.places.get_mut(&location) {
                        place.remove(id);
                        if place.rows == 0 {
                            rows.places.remove(&location);
                        }
                    }
                }
                places.remove(&id);
            }
            if let Some((owner, location, row)) = new
                && let Ok(at) = locked.binary_search_by_key(&owner, |(id, _)| *id)
            {
                let rows = &mut locked[at].1;
                rows.places.entry(location).or_default().insert(id, &row);
                if let Some(named) = named {
                    rows.named.insert(id, named);
                } else {
                    rows.named.remove(&id);
                }
                places.insert(id, (owner, location));
            }
        }
        // No fallible work follows publication. Readers also compare revisions
        // so a snapshot cannot cross an invalidate/publish cycle unnoticed.
        if self.revision.load(Ordering::Acquire) & 1 != 0 {
            self.revision.fetch_add(1, Ordering::Release);
            self.published.notify_waiters();
        }
        Ok(())
    }
}
/// A named singleton's identity, kept so its location can be named.
fn named(projected: &ProjectedItem) -> Option<Arc<crucysian_storage::location_lookup::DockedItemLocation>> {
    if projected.item.encoded_singleton != 1 {
        return None;
    }
    projected.custom_name.as_ref().map(|name| {
        Arc::new(crucysian_storage::location_lookup::DockedItemLocation {
            item: projected.item.clone(),
            custom_name: name.clone(),
        })
    })
}
impl ItemFeed for ItemIndex {
    fn load_owner(&self, owner: u64, items: &[ProjectedItem]) -> crucysian_storage::Result<()> {
        use crucysian_storage::Error;
        // Rows are built before any lock, so other pilots' reads never wait on it.
        let mut rows = OwnerRows::default();
        let mut held = Vec::with_capacity(items.len());
        for projected in items {
            let item = &projected.item.item;
            if item.owner_id != owner {
                continue;
            }
            let Some(row) = self.row(projected) else { continue };
            rows.places.entry(item.location_id).or_default().insert(item.id, &row);
            if let Some(named) = named(projected) {
                rows.named.insert(item.id, named);
            }
            held.push((item.id, item.location_id));
        }
        let mut places = self
            .places
            .lock()
            .map_err(|_| Error::Integrity("item place index poisoned".into()))?;
        let mut owners = self
            .owners
            .write()
            .map_err(|_| Error::Integrity("item owner index poisoned".into()))?;
        if owners.contains_key(&owner) {
            return Ok(());
        }
        for (item, location) in held {
            places.insert(item, (owner, location));
        }
        owners.insert(
            owner,
            Arc::new(OwnerEntry {
                rows: RwLock::new(rows),
                used: AtomicU64::new(self.clock.fetch_add(1, Ordering::Relaxed)),
            }),
        );
        self.evict(&mut owners, &mut places);
        Ok(())
    }
    fn has_owner(&self, owner: u64) -> bool {
        self.owners
            .read()
            .is_ok_and(|owners| owners.contains_key(&owner))
    }
    fn apply(&self, changes: &[ItemChange]) -> crucysian_storage::Result<()> {
        self.invalidate();
        self.update(changes.iter().map(|change| match change {
            ItemChange::Present(item) => (item.item.item.id, Some(item)),
            ItemChange::Gone(id) => (*id, None),
        }))
    }
    fn invalidate(&self) {
        self.revision.fetch_or(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(fill: u8) -> [u8; ROW_BYTES] {
        [fill; ROW_BYTES]
    }

    #[test]
    fn a_place_stays_ordered_through_inserts_moves_and_removals() {
        let mut place = Place::default();
        // Rising IDs fill chunks, then inserts land in the middle and force splits.
        for id in (10..3010u64).step_by(2) {
            place.insert(id, &row(1));
        }
        for id in (11..3011u64).step_by(2) {
            place.insert(id, &row(2));
        }
        assert_eq!(place.rows, 3000);
        let ids: Vec<u64> = place.chunks.iter().flat_map(|c| c.ids.clone()).collect();
        assert_eq!(ids, (10..3010u64).collect::<Vec<_>>());
        assert!(
            place
                .chunks
                .iter()
                .all(|c| c.ids.len() <= CHUNK_ROWS && c.bytes.len() == c.ids.len() * ROW_BYTES)
        );
        // Replacing a row keeps the count; removing one drops it.
        place.insert(10, &row(9));
        assert_eq!(place.rows, 3000);
        assert_eq!(place.chunks[0].bytes[0], 9);
        for id in 10..3010u64 {
            place.remove(id);
        }
        assert_eq!(place.rows, 0);
        assert!(place.chunks.is_empty());
    }

    #[test]
    fn a_reader_keeps_its_rows_while_the_writer_changes_them() {
        let mut place = Place::default();
        place.insert(1, &row(1));
        let mut snapshot = RowSnapshot::default();
        snapshot.add(&place);
        place.insert(1, &row(2));
        place.insert(2, &row(3));
        assert_eq!(snapshot.rows(), 1);
        assert_eq!(snapshot.chunks[0].bytes, row(1));
        assert_eq!(place.chunks[0].bytes[0], 2);
    }
}
