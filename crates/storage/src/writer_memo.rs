//! What the writer has just read, kept until a change could reach it.
//!
//! A skill or worn-item transition reads the pilot's 423 skill rows and the items
//! inside the pilot five or six times in one writer job (before, settled, prior,
//! result, after), 0.3-1.4 ms each. Between those reads the job writes things that
//! change neither (the settlement clock, an implant leaving the hangar). These two
//! memos keep the last read and serve it again while nothing it was read from has
//! changed, so each read happens once.
//!
//! Exact because SQLite reports every row the writer connection inserts, updates
//! or deletes in a rowid table, trigger and foreign-key changes included
//! (`sqlite3_update_hook`, installed with the item feed), and every rollback. All
//! of `skill_progress`, `items`, `item_metadata` and `world_ids` are rowid tables
//! keyed by item ID, and every write goes through this one connection (readers are
//! read-only). A memo is dropped:
//! - skills: on any `skill_progress` change, on any `items`, `item_metadata` or
//!   `world_ids` change to one of its skill items, and when the count of skill-flag
//!   items in the pilot (checked on every use, one indexed count) differs;
//! - location: on any `items` change (an item may have moved in) and any
//!   `item_metadata` change to one of its items;
//! - both: on every rollback, and when another connection has committed since
//!   (`PRAGMA data_version`, checked on every use: a tool writing to the database
//!   from another process is not seen by the hooks).
//!
//! Only the writer thread keeps them: a reader has no hook, and its snapshot moves
//! with other commits.
use crate::{inventory::InventoryItem, skills::SkillProgress};
use rusqlite::Connection;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
};

/// Changes whenever another connection commits; `None` if it cannot be read.
fn data_version(conn: &Connection) -> Option<i64> {
    conn.prepare_cached("PRAGMA data_version")
        .and_then(|mut q| q.query_row([], |r| r.get(0)))
        .ok()
}

struct SkillsMemo {
    version: i64,
    character: i64,
    rules: usize,
    count: i64,
    ids: HashSet<i64>,
    skills: Vec<SkillProgress>,
}
struct LocationMemo {
    version: i64,
    key: (i64, i64, i64, usize),
    ids: HashSet<i64>,
    items: Vec<InventoryItem>,
    more: bool,
}
thread_local! {
    /// Set on the writer thread once the change hooks report its writes.
    static WATCHED: Cell<bool> = const { Cell::new(false) };
    static SKILLS: RefCell<Option<SkillsMemo>> = const { RefCell::new(None) };
    static LOCATION: RefCell<Option<LocationMemo>> = const { RefCell::new(None) };
    /// Reads served from a memo on this thread (tests check that reuse happens).
    static HITS: Cell<u64> = const { Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn hits() -> u64 {
    HITS.with(Cell::get)
}
fn hit<T>(value: Option<T>) -> Option<T> {
    if value.is_some() {
        HITS.with(|hits| hits.set(hits.get() + 1));
    }
    value
}

/// Called on the writer thread when its change hooks are installed.
pub(crate) fn watch() {
    WATCHED.with(|watched| watched.set(true));
}
/// From the writer's update hook: a row of `table` with this rowid changed.
pub(crate) fn changed(table: &str, rowid: i64) {
    let skill_item = |m: &SkillsMemo| m.ids.contains(&rowid);
    match table {
        "skill_progress" => drop_skills(|_| true),
        "items" => {
            drop_skills(skill_item);
            // Any item may have moved into the kept place.
            LOCATION.with(|memo| memo.borrow_mut().take());
        }
        "item_metadata" => {
            drop_skills(skill_item);
            LOCATION.with(|memo| {
                let mut memo = memo.borrow_mut();
                if memo.as_ref().is_some_and(|m| m.ids.contains(&rowid)) {
                    *memo = None;
                }
            });
        }
        "world_ids" => drop_skills(skill_item),
        _ => {}
    }
}
fn drop_skills(reached: impl FnOnce(&SkillsMemo) -> bool) {
    SKILLS.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.as_ref().is_some_and(reached) {
            *memo = None;
        }
    });
}
/// From the writer's rollback hook: whatever was read inside it may be undone.
pub(crate) fn rolled_back() {
    SKILLS.with(|memo| memo.borrow_mut().take());
    LOCATION.with(|memo| memo.borrow_mut().take());
}

/// The pilot's kept skill rows, if still exact for this skill-item `count`.
pub(crate) fn skills(
    conn: &Connection,
    character: i64,
    rules: usize,
    count: i64,
) -> Option<Vec<SkillProgress>> {
    if !WATCHED.with(Cell::get) {
        return None;
    }
    let candidate = SKILLS.with(|memo| {
        memo.borrow()
            .as_ref()
            .filter(|m| m.character == character && m.rules == rules && m.count == count)
            .map(|m| (m.version, m.skills.clone()))
    })?;
    hit((data_version(conn) == Some(candidate.0)).then_some(candidate.1))
}
pub(crate) fn keep_skills(
    conn: &Connection,
    character: i64,
    rules: usize,
    count: i64,
    skills: &[SkillProgress],
) {
    if !WATCHED.with(Cell::get) {
        return;
    }
    let Some(version) = data_version(conn) else {
        return;
    };
    SKILLS.with(|memo| {
        *memo.borrow_mut() = Some(SkillsMemo {
            version,
            character,
            rules,
            count,
            ids: skills.iter().map(|s| s.item_id as i64).collect(),
            skills: skills.to_vec(),
        });
    });
}
/// One owner's kept stacks in one place: `(character, location, after, limit)`.
pub(crate) fn location(
    conn: &Connection,
    key: (i64, i64, i64, usize),
) -> Option<(Vec<InventoryItem>, bool)> {
    if !WATCHED.with(Cell::get) {
        return None;
    }
    let candidate = LOCATION.with(|memo| {
        memo.borrow()
            .as_ref()
            .filter(|m| m.key == key)
            .map(|m| (m.version, m.items.clone(), m.more))
    })?;
    hit((data_version(conn) == Some(candidate.0)).then_some((candidate.1, candidate.2)))
}
pub(crate) fn keep_location(
    conn: &Connection,
    key: (i64, i64, i64, usize),
    items: &[InventoryItem],
    more: bool,
) {
    if !WATCHED.with(Cell::get) {
        return;
    }
    let Some(version) = data_version(conn) else {
        return;
    };
    LOCATION.with(|memo| {
        *memo.borrow_mut() = Some(LocationMemo {
            version,
            key,
            ids: items.iter().map(|i| i.item.id as i64).collect(),
            items: items.to_vec(),
            more,
        });
    });
}
