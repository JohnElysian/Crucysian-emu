//! The general destruction journal: one
//! terminal custody for items that end anywhere, docked or in space, by any cause.
//! The hangar trash journal (`inventory_trash.rs`) needs a station and refuses an
//! item that still holds items, so it stays only for a pilot trashing hangar items.
//! A destroyed item keeps its identity at the junk location (10, flag 147); its
//! children are destroyed first; nothing changes it afterwards.
use super::{CharacterStateSnapshot, Error, Result, id, inventory::InventoryItem};
use crate::inventory_trash::{JUNKYARD_LOCATION, TRASHED_FLAG};
use rusqlite::{OptionalExtension, Transaction, params};

/// Why items were destroyed (D.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestructionKind {
    ShipLoss,
    PodLoss,
    ContainerExpiry,
    JetcanEmptied,
    StackMerge,
    /// A fitted crystal worn out by firing.
    CrystalDestroyed,
    AmmunitionSpent,
    /// A game master emptied a hangar (`/shipclear`, `/itemclear`).
    GmClear,
}
impl DestructionKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ShipLoss => "ship_loss",
            Self::PodLoss => "pod_loss",
            Self::ContainerExpiry => "container_expiry",
            Self::JetcanEmptied => "jetcan_emptied",
            Self::StackMerge => "stack_merge",
            Self::CrystalDestroyed => "crystal_destroyed",
            Self::AmmunitionSpent => "ammunition_spent",
            Self::GmClear => "gm_clear",
        }
    }
}

/// Schema 33 (with fitting): the journal, its immutability and terminal rules, and
/// the same "destroyed is terminal" guards the trash tombstones have.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE item_destruction_operations(
        operation TEXT PRIMARY KEY CHECK(length(operation) BETWEEN 1 AND 128),
        kind TEXT NOT NULL CHECK(kind IN ('ship_loss','pod_loss','container_expiry','jetcan_emptied','stack_merge','crystal_destroyed','ammunition_spent','gm_clear')),
        character_id INTEGER,
        solar_system_id INTEGER,
        at_sim INTEGER NOT NULL CHECK(at_sim>0),
        item_count INTEGER NOT NULL CHECK(item_count BETWEEN 1 AND 65536));
      CREATE TABLE item_destructions(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        operation TEXT NOT NULL REFERENCES item_destruction_operations(operation),
        ordinal INTEGER NOT NULL CHECK(ordinal>=0),
        UNIQUE(operation,ordinal));
      CREATE TRIGGER item_destruction_operation_immutable_update BEFORE UPDATE ON item_destruction_operations
       BEGIN SELECT RAISE(ABORT,'destruction journal is immutable'); END;
      CREATE TRIGGER item_destruction_operation_immutable_delete BEFORE DELETE ON item_destruction_operations
       BEGIN SELECT RAISE(ABORT,'destruction journal is immutable'); END;
      CREATE TRIGGER item_destruction_immutable_update BEFORE UPDATE ON item_destructions
       BEGIN SELECT RAISE(ABORT,'destruction journal is immutable'); END;
      CREATE TRIGGER item_destruction_immutable_delete BEFORE DELETE ON item_destructions
       BEGIN SELECT RAISE(ABORT,'destruction journal is immutable'); END;
      CREATE TRIGGER item_destruction_terminal BEFORE INSERT ON item_destructions
       WHEN NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id
            JOIN item_destruction_operations p ON p.operation=NEW.operation
            WHERE i.id=NEW.item_id AND i.location_id=10 AND m.flag_id=147 AND NEW.ordinal<p.item_count)
         OR EXISTS(SELECT 1 FROM items WHERE location_id=NEW.item_id)
         OR EXISTS(SELECT 1 FROM character_runtime WHERE active_ship_id=NEW.item_id)
         OR EXISTS(SELECT 1 FROM skill_progress WHERE item_id=NEW.item_id)
         OR EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'destruction lacks terminal item custody'); END;
      CREATE TRIGGER item_destruction_revision AFTER INSERT ON item_destructions
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id=(SELECT character_id FROM item_destruction_operations WHERE operation=NEW.operation); END;
      CREATE TRIGGER destroyed_item_no_update BEFORE UPDATE ON items WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'destroyed item is terminal'); END;
      CREATE TRIGGER destroyed_item_no_delete BEFORE DELETE ON items WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'destroyed item identity is retained'); END;
      CREATE TRIGGER destroyed_destination_no_insert BEFORE INSERT ON items
       WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=NEW.location_id)
       BEGIN SELECT RAISE(ABORT,'destroyed container cannot receive items'); END;
      CREATE TRIGGER destroyed_destination_no_update BEFORE UPDATE OF location_id ON items
       WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=NEW.location_id)
       BEGIN SELECT RAISE(ABORT,'destroyed container cannot receive items'); END;
      CREATE TRIGGER destroyed_item_metadata_INSERT BEFORE INSERT ON item_metadata WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
      CREATE TRIGGER destroyed_item_metadata_UPDATE BEFORE UPDATE ON item_metadata WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.item_id OR item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
      CREATE TRIGGER destroyed_item_metadata_DELETE BEFORE DELETE ON item_metadata WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
      CREATE TRIGGER destroyed_item_custom_names_INSERT BEFORE INSERT ON item_custom_names WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
      CREATE TRIGGER destroyed_item_custom_names_UPDATE BEFORE UPDATE ON item_custom_names WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.item_id OR item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
      CREATE TRIGGER destroyed_item_custom_names_DELETE BEFORE DELETE ON item_custom_names WHEN EXISTS(SELECT 1 FROM item_destructions WHERE item_id=OLD.item_id)
       BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;
    "#)?;
    Ok(())
}


/// Destroy these items, children before their containers (`items_depth_first`),
/// under one operation: each moves to the junk location keeping its identity and
/// last quantity, and is journaled. The operation name makes a retry idempotent by
/// refusal (it can be journaled once). Returns each item's terminal row.
pub(crate) fn destroy(
    tx: &Transaction<'_>,
    operation: &str,
    kind: DestructionKind,
    character: Option<u64>,
    solar_system: Option<u64>,
    at_sim: i64,
    items_depth_first: &[u64],
) -> Result<Vec<InventoryItem>> {
    open_destruction(tx, operation, kind, character, solar_system, at_sim, items_depth_first.len())?;
    items_depth_first
        .iter()
        .enumerate()
        .map(|(ordinal, item)| destroy_item(tx, operation, ordinal, *item))
        .collect()
}

/// Journal a destruction operation of `count` items, to be destroyed one by one
/// with `destroy_item` (ordinals `0..count`) in the same transaction: a caller
/// that must do other work between them (a ship loss moves the dropped items into
/// the wreck before the modules and the hull go) opens it once.
pub(crate) fn open_destruction(
    tx: &Transaction<'_>,
    operation: &str,
    kind: DestructionKind,
    character: Option<u64>,
    solar_system: Option<u64>,
    at_sim: i64,
    count: usize,
) -> Result<()> {
    if count == 0 || count > 65_536 || at_sim <= 0 {
        return Err(Error::Invalid("invalid destruction"));
    }
    tx.prepare_cached("INSERT INTO item_destruction_operations VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![
        operation,
        kind.name(),
        character.map(id).transpose()?,
        solar_system.map(id).transpose()?,
        at_sim,
        count as i64
    ])?;
    Ok(())
}

/// Destroy one item of an open operation: it moves to the junk location keeping
/// its identity and last quantity, and is journaled at `ordinal`. A fitted module
/// leaves its fitting first (its state row goes; the custody triggers refuse that
/// while its slot still holds a charge or it is in a weapon bank).
pub(crate) fn destroy_item(tx: &Transaction<'_>, operation: &str, ordinal: usize, item: u64) -> Result<InventoryItem> {
    let item = id(item)?;
    let row: Option<(i64, i64, i64, i64)> = tx
        .prepare_cached("SELECT i.type_id,i.owner_id,i.quantity,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?
        .query_row([item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let (type_id, owner, quantity, singleton) = row.ok_or(Error::Conflict("destroyed item changed"))?;
    tx.prepare_cached("DELETE FROM fitted_module_states WHERE module_id=?1")?.execute([item])?;
    journal_item(tx, operation, ordinal, item, singleton)?;
    Ok(InventoryItem {
        item: crate::Item {
            id: item as u64,
            type_id: type_id as u64,
            owner_id: owner as u64,
            location_id: JUNKYARD_LOCATION,
            quantity: quantity as u64,
        },
        flag_id: TRASHED_FLAG,
        encoded_singleton: singleton as u64,
    })
}

/// Use an authoritative row already read in this write transaction. The caller
/// empties a fitted module's slot before passing a row with a module state.
pub(crate) fn destroy_snapshotted(
    tx: &Transaction<'_>, operation: &str, ordinal: usize, mut row: InventoryItem, fitted: bool,
) -> Result<InventoryItem> {
    let item = id(row.item.id)?;
    if fitted {
        tx.prepare_cached("DELETE FROM fitted_module_states WHERE module_id=?1")?.execute([item])?;
    }
    journal_item(tx, operation, ordinal, item, row.encoded_singleton as i64)?;
    row.item.location_id = JUNKYARD_LOCATION;
    row.flag_id = TRASHED_FLAG;
    Ok(row)
}

fn journal_item(tx: &Transaction<'_>, operation: &str, ordinal: usize, item: i64, singleton: i64) -> Result<()> {
    tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?
        .execute(params![item, JUNKYARD_LOCATION as i64])?;
    crate::item_moves::restore_metadata(tx, item, i64::from(TRASHED_FLAG), singleton)?;
    tx.prepare_cached("INSERT INTO item_destructions VALUES(?1,?2,?3)")?
        .execute(params![item, operation, ordinal as i64])?;
    Ok(())
}

/// A stack whose whole quantity merged into another (or topped up a loaded
/// charge) keeps its identity and last quantity in terminal custody, docked or in
/// space (root: always the general journal). `owner` is whose the stack must
/// still be: the merging pilot's, or a space container owner's (`space_cargo.rs`).
pub(crate) fn retire_merged_stack(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    owner: u64,
    item_id: u64,
    at_sim: i64,
) -> Result<InventoryItem> {
    let item = id(item_id)?;
    let valid: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND m.encoded_singleton=0 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id))")?
        .query_row(params![item, id(owner)?], |r| r.get(0))?;
    if !valid {
        return Err(Error::Conflict("merged stack custody changed"));
    }
    let operation = format!("stack_merge_{item_id}");
    let mut rows = destroy(
        tx,
        &operation,
        DestructionKind::StackMerge,
        Some(profile.character_id),
        Some(profile.solar_system_id),
        at_sim,
        &[item_id],
    )?;
    rows.pop().ok_or(Error::Integrity("destruction row missing".into()))
}
