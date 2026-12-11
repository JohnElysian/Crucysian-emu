//! Commit-ordered feed of item changes for the in-memory read projection.
//!
//! SQLite stays the only authority. The writer connection's hooks note which items a
//! transaction touched. Before a writer call returns, it reads the committed rows
//! back and hands them to the feed. Commit hooks invalidate reads before SQL becomes
//! visible; a failed refresh keeps the dirty IDs and the projection unavailable.
use super::{Error, Result, Storage, inventory::InventoryItem, inventory::decode_item};
use rusqlite::Connection;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

const ROW_COLUMNS: &str = "i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.owner_id,i.location_id,m.item_id,n.item_id,n.custom_name FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id LEFT JOIN item_custom_names n ON n.item_id=i.id";

/// Item and optional naming authority read in the same committed snapshot.
/// Outer None means uninitialized; inner None is an explicitly unnamed item.
pub struct ProjectedItem {
    pub item: InventoryItem,
    pub custom_name: Option<Option<String>>,
}
pub enum ItemChange {
    Present(ProjectedItem),
    Gone(u64),
}

/// These run on the writer thread, so they must stay fast and never block.
pub trait ItemFeed: Send + Sync + 'static {
    /// Install an owner's items at a writer boundary, so subsequent commits all
    /// reach the new owner projection.
    fn load_owner(&self, owner: u64, items: &[ProjectedItem]) -> Result<()>;
    /// Whether the feed already holds this owner's items.
    fn has_owner(&self, owner: u64) -> bool;
    /// Committed changes. A feed keeps only those of owners it holds.
    fn apply(&self, changes: &[ItemChange]) -> Result<()>;
    /// Called by the commit hook: atomic state only, no locks or allocation.
    fn invalidate(&self);
}

#[derive(Default)]
struct Dirty {
    pending: Vec<i64>,
    committed: Vec<i64>,
}

#[derive(Default)]
pub(crate) struct ItemProjection {
    dirty: Mutex<Dirty>,
    any: AtomicBool,
    revision: AtomicU64,
    feed: OnceLock<Weak<dyn ItemFeed>>,
}
/// The writer connection's change hooks, installed once when it opens: every row
/// change reaches the writer's read memo, and once a feed is attached the item
/// projection records the items it must publish after each commit.
pub(crate) fn install_writer_hooks(
    conn: &mut Connection,
    projection: &Arc<ItemProjection>,
    rosters: &Arc<crate::corporation_lookup::RosterGeneration>,
) -> Result<()> {
    let hooks = Arc::clone(projection);
    let roster = Arc::clone(rosters);
    conn.update_hook(Some(move |_, _: &str, table: &str, rowid: i64| {
        crate::writer_memo::changed(table, rowid);
        roster.changed(table);
        if matches!(table, "items" | "item_metadata" | "item_custom_names")
            && hooks.feed.get().is_some_and(|feed| feed.strong_count() > 0)
        {
            match hooks.dirty.lock() {
                Ok(mut dirty) => dirty.pending.push(rowid),
                Err(_) => {
                    if let Some(feed) = hooks.live_feed() {
                        feed.invalidate();
                    }
                    hooks.any.store(true, Ordering::Release);
                }
            }
        }
    }))?;
    let hooks = Arc::clone(projection);
    let roster = Arc::clone(rosters);
    conn.commit_hook(Some(move || {
        roster.committing();
        match hooks.dirty.lock() {
            Ok(mut dirty) if !dirty.pending.is_empty() => {
                let Dirty { pending, committed } = &mut *dirty;
                committed.append(pending);
                hooks.revision.fetch_add(1, Ordering::Relaxed);
                if let Some(feed) = hooks.live_feed() {
                    feed.invalidate();
                }
                hooks.any.store(true, Ordering::Release);
            }
            Err(_) => {
                hooks.revision.fetch_add(1, Ordering::Relaxed);
                if let Some(feed) = hooks.live_feed() {
                    feed.invalidate();
                }
                hooks.any.store(true, Ordering::Release);
            }
            _ => {}
        }
        false
    }))?;
    let hooks = Arc::clone(projection);
    let roster = Arc::clone(rosters);
    conn.rollback_hook(Some(move || {
        crate::writer_memo::rolled_back();
        roster.rolled_back();
        if let Ok(mut dirty) = hooks.dirty.lock() {
            dirty.pending.clear();
        }
    }))?;
    // This thread's writes are now all reported: its reads may be kept.
    crate::writer_memo::watch();
    Ok(())
}
impl ItemProjection {
    fn live_feed(&self) -> Option<Arc<dyn ItemFeed>> {
        self.feed.get().and_then(Weak::upgrade)
    }

    fn install_owner(&self, conn: &Connection, owner: u64, version: u64, items: Vec<ProjectedItem>) -> Result<usize> {
        let feed = self.live_feed().ok_or(Error::Conflict("item feed not attached"))?;
        if feed.has_owner(owner) {
            return Ok(0);
        }
        let items = if self.revision.load(Ordering::Relaxed) == version {
            items
        } else {
            read_owner(conn, i64::try_from(owner).map_err(|_| Error::Invalid("item owner"))?)?
        };
        feed.load_owner(owner, &items)?;
        Ok(items.len())
    }

    /// Publish whatever the last transaction committed. A no-op without one.
    pub(crate) fn sync(&self, conn: &Connection) {
        if !self.any.swap(false, Ordering::AcqRel) {
            return;
        }
        let feed = self.live_feed();
        let mut ids = match self.dirty.lock() {
            Ok(mut dirty) => std::mem::take(&mut dirty.committed),
            Err(_) => {
                if let Some(feed) = feed {
                    feed.invalidate();
                    self.any.store(true, Ordering::Release);
                }
                return;
            }
        };
        let Some(feed) = feed else { return };
        ids.sort_unstable();
        ids.dedup();
        if let Err(error) = read_changes(conn, &ids).and_then(|changes| feed.apply(&changes)) {
            feed.invalidate();
            if let Ok(mut dirty) = self.dirty.lock() {
                dirty.committed.extend(ids);
            }
            self.any.store(true, Ordering::Release);
            // Preserve the authoritative operation's result and its reserved
            // notifications. Subsequent cache reads fail closed until recovery.
            eprintln!("item feed failed to read committed rows: {error}");
        }
    }
}

fn decode_row(row: &rusqlite::Row<'_>) -> Result<ProjectedItem> {
    let owner: i64 = row.get(5)?;
    let location: i64 = row.get(6)?;
    if owner <= 0 || location <= 0 {
        return Err(Error::Integrity("invalid item place".into()));
    }
    let custom_name = row
        .get::<_, Option<i64>>(8)?
        .map(|_| row.get::<_, Option<String>>(9))
        .transpose()?;
    if custom_name
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|name| name.len() > 4096 || name.contains('\0'))
    {
        return Err(Error::Integrity("invalid custom item name".into()));
    }
    Ok(ProjectedItem {
        item: decode_item(row, owner as u64, location as u64)?,
        custom_name,
    })
}

fn read_owner(conn: &Connection, owner: i64) -> Result<Vec<ProjectedItem>> {
    let mut statement = conn.prepare_cached(&format!("SELECT {ROW_COLUMNS} WHERE i.owner_id=?1"))?;
    let mut rows = statement.query([owner])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        if row.get::<_, Option<i64>>(7)?.is_some() {
            items.push(decode_row(row)?);
        }
    }
    Ok(items)
}

fn read_changes(conn: &Connection, ids: &[i64]) -> Result<Vec<ItemChange>> {
    let mut changes = Vec::with_capacity(ids.len());
    // A transaction may touch thousands of items. Fetch bounded batches instead
    // of doing a SQL dispatch for every ID while the commit projection is gated.
    for chunk in ids.chunks(512) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {ROW_COLUMNS} WHERE i.id IN ({placeholders}) ORDER BY i.id"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk))?;
        let mut at = 0;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            while at < chunk.len() && chunk[at] < id {
                changes.push(ItemChange::Gone(chunk[at] as u64));
                at += 1;
            }
            if row.get::<_, Option<i64>>(7)?.is_none() {
                changes.push(ItemChange::Gone(id as u64));
            } else {
                changes.push(ItemChange::Present(decode_row(row)?));
            }
            at += 1;
        }
        for &id in &chunk[at..] {
            changes.push(ItemChange::Gone(id as u64));
        }
    }
    Ok(changes)
}

impl Storage {
    /// Start following commits for `feed`. The caller owns the feed, which may
    /// itself retain a storage handle or a static publication lease. Items are
    /// read on demand through `load_item_owner`.
    pub fn attach_item_feed<T: ItemFeed>(&self, feed: &Arc<T>) -> Result<()> {
        let projection = Arc::clone(&self.shared.item_projection);
        let feed = Arc::downgrade(feed);
        self.call(move |_| {
            projection
                .feed
                .set(feed)
                .map_err(|_| Error::Conflict("item feed already attached"))
        })
    }
    /// Read a cold owner's items on a reader. Publish at a writer boundary only
    /// if no item commit intervened. Under contention the writer refreshes from
    /// its current snapshot before installing the owner, just as it does for a
    /// normal commit feed. Returns the items installed.
    pub fn load_item_owner(&self, owner: u64) -> Result<usize> {
        let owner_id = i64::try_from(owner).map_err(|_| Error::Invalid("item owner"))?;
        let projection = Arc::clone(&self.shared.item_projection);
        let version = self.call(move |_| {
            let feed = projection.live_feed().ok_or(Error::Conflict("item feed not attached"))?;
            Ok((!feed.has_owner(owner)).then(|| projection.revision.load(Ordering::Relaxed)))
        })?;
        let Some(version) = version else { return Ok(0) };
        let items = self.read(move |conn| read_owner(conn, owner_id))?;
        let projection = Arc::clone(&self.shared.item_projection);
        self.call(move |conn| projection.install_owner(conn, owner, version, items))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Names {
        by_item: Mutex<std::collections::BTreeMap<u64, Option<Option<String>>>>,
        _publication: Option<crate::static_lease::StaticPublicationGuard>,
    }
    impl ItemFeed for Names {
        fn load_owner(&self, _: u64, items: &[ProjectedItem]) -> Result<()> {
            let mut names = self.by_item.lock().unwrap();
            for item in items {
                names.insert(item.item.item.id, item.custom_name.clone());
            }
            Ok(())
        }
        fn has_owner(&self, _: u64) -> bool {
            false
        }
        fn apply(&self, changes: &[ItemChange]) -> Result<()> {
            for change in changes {
                match change {
                    ItemChange::Present(item) => self.load_owner(0, std::slice::from_ref(item))?,
                    ItemChange::Gone(id) => {
                        self.by_item.lock().unwrap().remove(id);
                    }
                }
            }
            Ok(())
        }
        fn invalidate(&self) {}
    }
    #[test]
    fn committed_renames_refresh_names_and_rolled_back_renames_do_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("names.sqlite"))?;
        let character = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Named Pilot",
            1,
        ))?;
        let ship = character.ship_item_id;
        let names = Arc::new(Names::default());
        db.attach_item_feed(&names)?;
        assert!(names.by_item.lock().unwrap().is_empty(), "nothing is read until asked");
        assert!(db.load_item_owner(character.character_id)? > 0);
        assert_eq!(names.by_item.lock().unwrap().get(&ship), Some(&Some(None)));
        let projection = Arc::clone(&db.shared.item_projection);
        let before_rename = Arc::clone(&projection);
        let version = db.call(move |_| Ok(before_rename.revision.load(Ordering::Relaxed)))?;
        let owner = character.character_id;
        let old_rows = db.read(move |conn| read_owner(conn, owner as i64))?;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE item_custom_names SET custom_name='Actual ship' WHERE item_id=?1")?.execute([ship as i64],
            )?;
            Ok(())
        })?;
        assert_eq!(
            names.by_item.lock().unwrap().get(&ship),
            Some(&Some(Some("Actual ship".into())))
        );
        db.call(move |conn| projection.install_owner(conn, owner, version, old_rows))?;
        assert_eq!(names.by_item.lock().unwrap().get(&ship), Some(&Some(Some("Actual ship".into()))));
        db.call(move |conn| {
            let tx = conn.transaction()?;
            tx.prepare_cached("UPDATE item_custom_names SET custom_name='Not committed' WHERE item_id=?1")?.execute([ship as i64],
            )?;
            tx.rollback()?;
            Ok(())
        })?;
        assert_eq!(
            names.by_item.lock().unwrap().get(&ship),
            Some(&Some(Some("Actual ship".into())))
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn dropping_the_item_feed_releases_its_static_publication_lease() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("leased-feed.sqlite"))?;
        let published = db.published_static()?.expect("static fixture publication");
        let feed = Arc::new(Names {
            _publication: Some(db.lease_static_publication(published.generation, &published.manifest_sha256)?),
            ..Names::default()
        });
        db.attach_item_feed(&feed)?;
        assert!(matches!(db.shutdown(), Err(Error::Conflict("static publication lease still active"))));
        drop(feed);
        db.shutdown()
    }

    struct FlakyFeed {
        fail: AtomicBool,
        ready: AtomicBool,
        quantity: std::sync::atomic::AtomicU64,
    }
    impl ItemFeed for FlakyFeed {
        fn load_owner(&self, _: u64, _: &[ProjectedItem]) -> Result<()> {
            Ok(())
        }
        fn has_owner(&self, _: u64) -> bool {
            true
        }
        fn invalidate(&self) {
            self.ready.store(false, Ordering::Release);
        }
        fn apply(&self, changes: &[ItemChange]) -> Result<()> {
            if self.fail.swap(false, Ordering::AcqRel) {
                return Err(Error::Invalid("injected refresh failure"));
            }
            let [ItemChange::Present(item)] = changes else {
                panic!("unexpected batch")
            };
            self.quantity
                .store(item.item.item.quantity, Ordering::Release);
            self.ready.store(true, Ordering::Release);
            Ok(())
        }
    }
    #[test]
    fn failed_refresh_keeps_dirty_ids_and_recovers_before_reopening_reads() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY,type_id INTEGER,quantity INTEGER,
            owner_id INTEGER,location_id INTEGER);
            CREATE TABLE item_metadata(item_id INTEGER PRIMARY KEY,flag_id INTEGER,encoded_singleton INTEGER);
            CREATE TABLE item_custom_names(item_id INTEGER PRIMARY KEY,custom_name TEXT);
            INSERT INTO items VALUES(1,2,9,3,4); INSERT INTO item_metadata VALUES(1,4,0);")?;
        let feed = Arc::new(FlakyFeed {
            fail: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            quantity: std::sync::atomic::AtomicU64::new(1),
        });
        let projection = ItemProjection::default();
        let registered = Arc::downgrade(&feed);
        assert!(projection.feed.set(registered).is_ok());
        projection.dirty.lock().unwrap().committed.push(1);
        projection.any.store(true, Ordering::Release);
        projection.sync(&conn);
        assert!(!feed.ready.load(Ordering::Acquire));
        assert!(projection.any.load(Ordering::Acquire));
        assert_eq!(projection.dirty.lock().unwrap().committed, [1]);
        projection.sync(&conn);
        assert!(feed.ready.load(Ordering::Acquire));
        assert_eq!(feed.quantity.load(Ordering::Acquire), 9);
        assert!(!projection.any.load(Ordering::Acquire));
        assert!(projection.dirty.lock().unwrap().committed.is_empty());
        Ok(())
    }
}
