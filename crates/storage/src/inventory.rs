//! Bounded inventory facts alongside the existing item authority.
//! A missing metadata row is unknown, never an implicit packaged stack.
use super::{Error, Item, Result, Storage, characters::StaticIdCheck, id, sqlite_integer};
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

const MAX_PAGE: usize = 1000;
const MAX_SNAPSHOT: usize = 10_000;

/// A metadata row represents an explicitly known `customInfo=None` only.
/// `encoded_singleton` is zero for a positive wire quantity; otherwise the
/// wire quantity is its negation and the stack quantity must be one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryItem {
    pub item: Item,
    pub flag_id: u32,
    pub encoded_singleton: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InventoryPlace {
    pub owner_id: u64,
    pub location_id: u64,
    pub flag_id: u32,
}

/// Each page is consistent on its own. Concurrent changes can affect later pages.
pub struct InventoryPage {
    pub items: Vec<InventoryItem>,
    pub next_after: Option<u64>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
        CREATE TABLE item_metadata(
            item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            flag_id INTEGER NOT NULL CHECK(flag_id BETWEEN 0 AND 32767),
            encoded_singleton INTEGER NOT NULL CHECK(encoded_singleton BETWEEN 0 AND 2147483647)
        );
        CREATE TRIGGER validate_item_metadata_insert BEFORE INSERT ON item_metadata
          WHEN NOT EXISTS(SELECT 1 FROM items WHERE id=NEW.item_id AND quantity BETWEEN 1 AND 2147483647 AND (NEW.encoded_singleton=0 OR quantity=1))
          BEGIN SELECT RAISE(ABORT,'invalid inventory quantity'); END;
        CREATE TRIGGER validate_item_metadata_update BEFORE UPDATE ON item_metadata
          WHEN NOT EXISTS(SELECT 1 FROM items WHERE id=NEW.item_id AND quantity BETWEEN 1 AND 2147483647 AND (NEW.encoded_singleton=0 OR quantity=1))
          BEGIN SELECT RAISE(ABORT,'invalid inventory quantity'); END;
        -- Preserve metadata even when a different connection disables foreign
        -- keys and recursive triggers. There is no item-deletion API yet.
        CREATE TRIGGER prevent_known_item_replace BEFORE INSERT ON items
          WHEN EXISTS(SELECT 1 FROM item_metadata WHERE item_id=NEW.id)
          BEGIN SELECT RAISE(ABORT,'known item cannot be replaced'); END;
        CREATE TRIGGER prevent_known_item_delete BEFORE DELETE ON items
          WHEN EXISTS(SELECT 1 FROM item_metadata WHERE item_id=OLD.id)
          BEGIN SELECT RAISE(ABORT,'known item cannot be deleted'); END;
        CREATE INDEX items_owner_location_page ON items(owner_id,location_id,id);
        CREATE INDEX item_moves_item ON item_moves(item_id);
        CREATE TABLE item_move_metadata(
            op TEXT PRIMARY KEY REFERENCES item_moves(op),
            item_type INTEGER NOT NULL CHECK(item_type>0),
            quantity INTEGER NOT NULL CHECK(quantity BETWEEN 1 AND 2147483647),
            encoded_singleton INTEGER NOT NULL CHECK(encoded_singleton BETWEEN 0 AND 2147483647),
            from_flag INTEGER NOT NULL CHECK(from_flag BETWEEN 0 AND 32767),
            to_flag INTEGER NOT NULL CHECK(to_flag BETWEEN 0 AND 32767),
            CHECK(encoded_singleton=0 OR quantity=1)
        );
        -- Project policy reconstructs only untouched v6 rookie ships whose
        -- creation receipts and present item facts agree. This is not a claim
        -- about historical server data or privileged changes outside the API.
        INSERT INTO item_metadata(item_id,flag_id,encoded_singleton)
        SELECT i.id,4,1 FROM character_profiles p
        JOIN character_creation_receipts r ON r.character_id=p.character_id AND r.ship_item_id=p.ship_item_id
        JOIN characters c ON c.id=p.character_id AND c.account_id=r.account_id AND c.name=r.name COLLATE NOCASE
        JOIN items i ON i.id=p.ship_item_id AND i.type_id=p.ship_type_id
          AND i.owner_id=p.character_id AND i.location_id=p.station_id AND i.quantity=1
        WHERE p.policy_version=1 AND NOT EXISTS(SELECT 1 FROM item_moves m WHERE m.item_id=i.id);
    "#)?;
    Ok(())
}

impl InventoryItem {
    /// Encode the target's signed `quantity` field without losing singleton=2.
    pub fn wire_quantity(&self) -> Result<i64> {
        let quantity = id(self.item.quantity)?;
        let singleton = sqlite_integer(self.encoded_singleton)?;
        if quantity > i32::MAX as i64
            || singleton > i32::MAX as i64
            || self.flag_id > i16::MAX as u32
        {
            return Err(Error::Invalid("inventory field exceeds wire range"));
        }
        if singleton != 0 {
            if quantity != 1 {
                return Err(Error::Invalid("singleton requires one item"));
            }
            Ok(-singleton)
        } else {
            Ok(quantity)
        }
    }

    /// Apply the target's additional solar-system singleton rule.
    pub fn effective_singleton(&self) -> Result<u64> {
        self.wire_quantity()?;
        Ok(if self.encoded_singleton != 0 {
            self.encoded_singleton
        } else if (30_000_000..40_000_000).contains(&self.item.location_id) {
            1
        } else {
            0
        })
    }
}

/// Check ownership and read at most limit rows plus one overflow sentinel.
/// The caller owns the transaction, so both queries share the same snapshot.
pub(super) fn read_inventory(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    location: i64,
    after: i64,
    limit: usize,
) -> Result<(Vec<InventoryItem>, bool)> {
    let owns: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1 AND account_id=?2)")?.query_row(params![character, account],
        |row| row.get(0),
    )?;
    if !owns {
        return Err(Error::NotFound);
    }
    read_location(tx, character, location, after, limit)
}

/// One owner's stacks in one place, whoever is asking. The caller has decided they may.
pub(super) fn read_location(
    tx: &Transaction<'_>,
    character: i64,
    location: i64,
    after: i64,
    limit: usize,
) -> Result<(Vec<InventoryItem>, bool)> {
    let key = (character, location, after, limit);
    if let Some(kept) = crate::writer_memo::location(tx, key) {
        return Ok(kept);
    }
    let (items, more) = read_location_rows(tx, character, location, after, limit)?;
    crate::writer_memo::keep_location(tx, key, &items, more);
    Ok((items, more))
}
fn read_location_rows(
    tx: &Transaction<'_>,
    character: i64,
    location: i64,
    after: i64,
    limit: usize,
) -> Result<(Vec<InventoryItem>, bool)> {
    let mut statement = tx.prepare_cached(r#"SELECT i.id, i.type_id, i.quantity, m.flag_id, m.encoded_singleton
           FROM items i
           LEFT JOIN item_metadata m ON m.item_id=i.id
           WHERE i.owner_id=?1 AND i.location_id=?2 AND i.id>?3
           ORDER BY i.id LIMIT ?4"#)?;
    let mut rows = statement.query(params![character, location, after, (limit + 1) as i64])?;
    let mut items = Vec::with_capacity(limit.min(1024));
    while let Some(row) = rows.next()? {
        if items.len() == limit {
            return Ok((items, true));
        }
        items.push(decode_item(row, character as u64, location as u64)?);
    }
    Ok((items, false))
}

pub(super) fn decode_item(row: &Row<'_>, owner_id: u64, location_id: u64) -> Result<InventoryItem> {
    let item_id: i64 = row.get(0)?;
    let type_id: i64 = row.get(1)?;
    let quantity: i64 = row.get(2)?;
    let flag: Option<i64> = row.get(3)?;
    let singleton: Option<i64> = row.get(4)?;
    let (Some(flag), Some(singleton)) = (flag, singleton) else {
        return Err(Error::Conflict("inventory metadata unknown"));
    };
    if item_id <= 0
        || type_id <= 0
        || !(1..=i32::MAX as i64).contains(&quantity)
        || !(0..=i32::MAX as i64).contains(&singleton)
        || !(0..=i16::MAX as i64).contains(&flag)
        || (singleton > 0 && quantity != 1)
    {
        return Err(Error::Integrity("invalid inventory metadata".into()));
    }
    Ok(InventoryItem {
        item: Item {
            id: item_id as u64,
            type_id: type_id as u64,
            owner_id,
            location_id,
            quantity: quantity as u64,
        },
        flag_id: flag as u32,
        encoded_singleton: singleton as u64,
    })
}

impl Storage {
    /// Explicitly creates an item and its known metadata in one authority transaction.
    pub fn create_inventory_item(&self, value: InventoryItem) -> Result<()> {
        value.wire_quantity()?;
        let item_id = id(value.item.id)?;
        let type_id = id(value.item.type_id)?;
        let owner_id = id(value.item.owner_id)?;
        let location_id = id(value.item.location_id)?;
        let quantity = id(value.item.quantity)?;
        let singleton = sqlite_integer(value.encoded_singleton)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            StaticIdCheck::load(&tx)?.ensure_available(&tx, item_id)?;
            tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![item_id, type_id, owner_id, location_id, quantity],
            )?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?.execute(params![item_id, value.flag_id, singleton],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Returns owned items at one location. Unknown metadata fails the page.
    pub fn inventory_page(
        &self,
        account_id: u64,
        character_id: u64,
        location_id: u64,
        after_item_id: u64,
        limit: usize,
    ) -> Result<InventoryPage> {
        let (account, character, location, after) = (
            id(account_id)?,
            id(character_id)?,
            id(location_id)?,
            sqlite_integer(after_item_id)?,
        );
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Invalid("inventory page limit"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let (items, more) = read_inventory(&tx, account, character, location, after, limit)?;
            let next_after = if more {
                items.last().map(|item| item.item.id)
            } else {
                None
            };
            tx.commit()?;
            Ok(InventoryPage { items, next_after })
        })
    }

    /// Read a complete, account-owned location in one transaction.
    /// The 10,000-item ceiling is a server resource policy, not a game limit.
    /// Returns an error on overflow, unknown metadata, or corrupt item facts.
    pub fn inventory_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        location_id: u64,
        max_items: usize,
    ) -> Result<Vec<InventoryItem>> {
        let (account, character, location) = (id(account_id)?, id(character_id)?, id(location_id)?);
        if !(1..=MAX_SNAPSHOT).contains(&max_items) {
            return Err(Error::Invalid("inventory snapshot limit"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let (items, more) = read_inventory(&tx, account, character, location, 0, max_items)?;
            if more {
                return Err(Error::Conflict("inventory snapshot exceeds limit"));
            }
            tx.commit()?;
            Ok(items)
        })
    }

    /// Read the owned docked station inventory and verify its persisted ship
    /// against the selected profile in the same SQLite read transaction.
    /// This checks the current starting-station model, not ship boarding or
    /// the wider movement/session lifecycle.
    pub fn inventory_snapshot_docked(
        &self,
        account_id: u64,
        character_id: u64,
        station_id: u64,
        expected_ship_id: u64,
        expected_context_revision: u64,
        max_items: usize,
    ) -> Result<Vec<InventoryItem>> {
        let (account, character, station, expected_ship) = (
            id(account_id)?,
            id(character_id)?,
            id(station_id)?,
            id(expected_ship_id)?,
        );
        let expected_context_revision = id(expected_context_revision)?;
        if !(1..=MAX_SNAPSHOT).contains(&max_items) {
            return Err(Error::Invalid("inventory snapshot limit"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            // This first query checks account ownership and establishes the
            // read snapshot used by the following profile/ship validation.
            let (items, more) = read_inventory(&tx, account, character, station, 0, max_items)?;
            if more {
                return Err(Error::Conflict("inventory snapshot exceeds limit"));
            }
            let consistent: Option<bool> = tx
                .prepare_cached(r#"SELECT CASE WHEN
                         rt.station_id=?2 AND rt.active_ship_id=?3 AND rt.context_valid=1
                         AND rt.context_revision=?4
                         AND i.id=rt.active_ship_id AND i.type_id>0
                         AND i.owner_id=rt.character_id AND i.location_id=rt.station_id
                         AND i.quantity=1 AND wc.kind='character' AND wi.kind='item'
                       THEN 1 ELSE 0 END
                       FROM character_runtime rt
                       LEFT JOIN items i ON i.id=rt.active_ship_id
                       LEFT JOIN world_ids wc ON wc.id=rt.character_id
                       LEFT JOIN world_ids wi ON wi.id=rt.active_ship_id
                       WHERE rt.character_id=?1"#)?.query_row(params![character, station, expected_ship, expected_context_revision],
                    |row| row.get(0),
                )
                .optional()?;
            match consistent {
                None => return Err(Error::IncompleteCharacterProfile),
                Some(false) => {
                    return Err(Error::Integrity(
                        "character ship does not match docked inventory context".into(),
                    ));
                }
                Some(true) => {}
            }
            tx.commit()?;
            Ok(items)
        })
    }

    /// Whole-stack move. The expected item includes its exact source metadata.
    /// Successful operation keys may be retried only with identical inputs.
    pub fn move_inventory_item(
        &self,
        operation: String,
        expected: InventoryItem,
        destination: InventoryPlace,
    ) -> Result<()> {
        if operation.is_empty() || operation.len() > 128 || operation.as_bytes().contains(&0) {
            return Err(Error::Invalid("invalid operation key"));
        }
        if destination.flag_id > i16::MAX as u32 {
            return Err(Error::Invalid("inventory flag exceeds wire range"));
        }
        expected.wire_quantity()?;
        let (item, type_id, owner, location, quantity, singleton, to_owner, to_location) = (
            id(expected.item.id)?,
            id(expected.item.type_id)?,
            id(expected.item.owner_id)?,
            id(expected.item.location_id)?,
            id(expected.item.quantity)?,
            sqlite_integer(expected.encoded_singleton)?,
            id(destination.owner_id)?,
            id(destination.location_id)?,
        );
        let effective_filetime = if owner != to_owner || (to_location == 10 && location != 10) {
            Some(
                crucysian_domain::clock::filetime_now()
                    .map_err(|_| Error::Invalid("inventory move clock unavailable"))?,
            )
        } else {
            None
        };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let old: Option<(i64, i64, i64, i64, i64)> = tx
                .prepare_cached(r#"SELECT item_id, from_owner, from_location, to_owner, to_location
                   FROM item_moves WHERE op=?1"#)?.query_row([&operation],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;
            if let Some(old) = old {
                let extra: Option<(i64, i64, i64, i64, i64)> = tx
                    .prepare_cached(r#"SELECT item_type, quantity, encoded_singleton, from_flag, to_flag
                       FROM item_move_metadata WHERE op=?1"#)?.query_row([&operation],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()?;
                let expected_place = (item, owner, location, to_owner, to_location);
                let expected_metadata = (
                    type_id,
                    quantity,
                    singleton,
                    expected.flag_id as i64,
                    destination.flag_id as i64,
                );
                if old != expected_place || extra != Some(expected_metadata) {
                    return Err(Error::Conflict("operation key reused"));
                }
                return Ok(());
            }
            let matched: bool = tx.prepare_cached(r#"SELECT EXISTS(
                       SELECT 1 FROM items i
                       JOIN item_metadata m ON m.item_id=i.id
                       WHERE i.id=?1 AND i.type_id=?2 AND i.owner_id=?3
                         AND i.location_id=?4 AND i.quantity=?5
                         AND m.flag_id=?6 AND m.encoded_singleton=?7
                   )"#)?.query_row(params![
                    item,
                    type_id,
                    owner,
                    location,
                    quantity,
                    expected.flag_id,
                    singleton
                ],
                |row| row.get(0),
            )?;
            if !matched {
                return Err(Error::Conflict(
                    "item missing, changed, or metadata unknown",
                ));
            }
            if let Some(at) = effective_filetime {
                crate::insurance::invalidate_for_item_lifecycle(
                    &tx,
                    item as u64,
                    owner as u64,
                    at,
                )?;
            }
            tx.prepare_cached("UPDATE items SET owner_id=?1, location_id=?2 WHERE id=?3")?.execute(params![to_owner, to_location, item],
            )?;
            let updated = tx.prepare_cached("UPDATE item_metadata SET flag_id=?2,encoded_singleton=?3 WHERE item_id=?1")?.execute(params![item, destination.flag_id, singleton],
            )?;
            if updated == 0 {
                tx.prepare_cached("INSERT INTO item_metadata(item_id,flag_id,encoded_singleton) VALUES(?1,?2,?3)")?.execute(params![item, destination.flag_id, singleton],
                )?;
            }
            tx.prepare_cached("INSERT INTO item_moves VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![operation, item, owner, location, to_owner, to_location],
            )?;
            tx.prepare_cached("INSERT INTO item_move_metadata VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![
                    operation,
                    type_id,
                    quantity,
                    singleton,
                    expected.flag_id,
                    destination.flag_id
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Place;
    use rusqlite::Connection;
    use tempfile::tempdir;

    fn item(id: u64, quantity: u64, singleton: u64) -> InventoryItem {
        InventoryItem {
            item: Item {
                id,
                type_id: 10,
                owner_id: 11,
                location_id: 20,
                quantity,
            },
            flag_id: 4,
            encoded_singleton: singleton,
        }
    }

    fn setup(db: &Storage) -> Result<()> {
        db.call(|c| {c.execute_batch("INSERT INTO accounts VALUES(1,'one','hash'),(2,'two','hash'); INSERT INTO characters(id,account_id,name) VALUES(11,1,'One'),(12,2,'Two');")?;Ok(())})
    }

    #[test]
    fn owner_paging_unknown_and_wire_singleton() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("authority.sqlite"), 4)?;
        setup(&db)?;
        let original = item(100, 1, 2);
        assert_eq!(original.wire_quantity()?, -2);
        assert_eq!(original.effective_singleton()?, 2);
        let mut space = item(101, 3, 0);
        space.item.location_id = 30_000_000;
        assert_eq!(space.effective_singleton()?, 1);
        assert!(item(102, 2, 2).wire_quantity().is_err());
        assert!(item(102, i32::MAX as u64 + 1, 0).wire_quantity().is_err());
        db.create_inventory_item(original.clone())?;
        db.create_inventory_item(item(101, 3, 0))?;
        let page = db.inventory_page(1, 11, 20, 0, 1)?;
        assert_eq!(page.items, vec![original]);
        assert_eq!(page.next_after, Some(100));
        assert_eq!(
            db.inventory_page(1, 11, 20, 100, 1)?.items,
            vec![item(101, 3, 0)]
        );
        assert!(matches!(
            db.inventory_page(2, 11, 20, 0, 2),
            Err(Error::NotFound)
        ));
        assert!(db.inventory_page(1, 11, 20, 0, 1001).is_err());
        db.create_item(item(102, 1, 0).item)?;
        assert!(matches!(
            db.inventory_page(1, 11, 20, 0, 4),
            Err(Error::Conflict(_))
        ));
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn bounded_snapshot_distinguishes_empty_overflow_ownership_and_bad_metadata() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("authority.sqlite"), 4)?;
        setup(&db)?;
        assert!(db.inventory_snapshot(1, 11, 20, 2)?.is_empty());
        assert!(matches!(
            db.inventory_snapshot(2, 11, 20, 2),
            Err(Error::NotFound)
        ));
        assert!(db.inventory_snapshot(1, 11, 20, 0).is_err());
        assert!(db.inventory_snapshot(1, 11, 20, 10_001).is_err());

        db.create_inventory_item(item(100, 1, 2))?;
        db.create_inventory_item(item(101, 3, 0))?;
        assert_eq!(
            db.inventory_snapshot(1, 11, 20, 2)?,
            vec![item(100, 1, 2), item(101, 3, 0)]
        );
        assert!(matches!(
            db.inventory_snapshot(1, 11, 20, 1),
            Err(Error::Conflict("inventory snapshot exceeds limit"))
        ));

        db.create_item(item(102, 1, 0).item)?;
        assert!(matches!(
            db.inventory_snapshot(1, 11, 20, 3),
            Err(Error::Conflict("inventory metadata unknown"))
        ));
        db.move_item(
            "move unknown".into(),
            102,
            Place {
                owner_id: 11,
                location_id: 20,
            },
            Place {
                owner_id: 11,
                location_id: 21,
            },
        )?;
        db.call(|conn| {
            conn.execute_batch("PRAGMA ignore_check_constraints=ON; UPDATE item_metadata SET flag_id=-1 WHERE item_id=100; PRAGMA ignore_check_constraints=OFF;")?;
            Ok(())
        })?;
        assert!(matches!(
            db.inventory_snapshot(1, 11, 20, 2),
            Err(Error::Integrity(_))
        ));
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn docked_snapshot_rechecks_persisted_profile_and_ship_with_all_flags() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("authority.sqlite"), 4)?;
        setup(&db)?;
        let ship = item(100, 1, 1);
        db.create_inventory_item(ship.clone())?;
        let mut other = item(101, 3, 0);
        other.flag_id = 5;
        db.create_inventory_item(other.clone())?;
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO character_profiles VALUES(
                  11,1,1,0,1,1,1,20,30,40,50,10,100,1,1,zeroblob(32),1); INSERT INTO character_runtime VALUES(11,20,30,40,50,100,1,1,1)",
            )?;
            Ok(())
        })?;

        assert_eq!(
            db.inventory_snapshot_docked(1, 11, 20, 100, 1, 2)?,
            vec![ship.clone(), other]
        );
        assert!(matches!(
            db.inventory_snapshot_docked(2, 11, 20, 100, 1, 2),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            db.inventory_snapshot_docked(2, 12, 20, 100, 1, 2),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(db.inventory_snapshot_docked(1, 11, 20, 101, 1, 2).is_err());
        // Even a location with no inventory must not produce a false empty
        // success when it differs from the persisted docked profile.
        assert!(db.inventory_snapshot_docked(1, 11, 21, 100, 1, 2).is_err());

        db.call(|conn| {
            conn.prepare_cached("UPDATE items SET type_id=11 WHERE id=100")?.execute([])?;
            Ok(())
        })?;
        assert!(db.inventory_snapshot_docked(1, 11, 20, 100, 1, 2).is_err());
        db.call(|conn| {
            conn.execute_batch(
                "UPDATE items SET type_id=10 WHERE id=100;
                 INSERT INTO item_metadata VALUES(100,4,1);",
            )?;
            Ok(())
        })?;
        db.call(|conn| {
            conn.prepare_cached("UPDATE items SET location_id=21 WHERE id=100")?.execute([])?;
            Ok(())
        })?;
        assert!(db.inventory_snapshot_docked(1, 11, 20, 100, 1, 2).is_err());
        db.call(|conn| {
            conn.execute_batch(
                "UPDATE items SET location_id=20 WHERE id=100;
                 INSERT INTO item_metadata VALUES(100,4,1);",
            )?;
            Ok(())
        })?;
        db.move_inventory_item(
            "ship move".into(),
            ship,
            InventoryPlace {
                owner_id: 11,
                location_id: 21,
                flag_id: 4,
            },
        )?;
        assert!(db.inventory_snapshot_docked(1, 11, 20, 100, 1, 2).is_err());
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn flag_only_move_preserves_known_metadata_and_replays() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("authority.sqlite"), 4)?;
        setup(&db)?;
        let initial = item(100, 1, 1);
        db.create_inventory_item(initial.clone())?;
        let to = InventoryPlace {
            owner_id: initial.item.owner_id,
            location_id: initial.item.location_id,
            flag_id: 7,
        };
        db.move_inventory_item("flag-only".into(), initial.clone(), to)?;
        db.move_inventory_item("flag-only".into(), initial, to)?;
        let stored = db.inventory_page(1, 11, 20, 0, 1)?.items;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].flag_id, 7);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn moves_bind_full_state_replay_rollback_and_invalidate() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = Storage::open(&path, 4)?;
        setup(&db)?;
        let original = item(100, 1, 2);
        db.create_inventory_item(original.clone())?;
        let destination = InventoryPlace {
            owner_id: 11,
            location_id: 21,
            flag_id: 5,
        };
        db.move_inventory_item("typed".into(), original.clone(), destination)?;
        db.move_inventory_item("typed".into(), original.clone(), destination)?;
        let mut stale = original.clone();
        stale.encoded_singleton = 1;
        assert!(
            db.move_inventory_item("typed".into(), stale, destination)
                .is_err()
        );
        assert!(
            db.move_item(
                "typed".into(),
                100,
                Place {
                    owner_id: 11,
                    location_id: 20
                },
                Place {
                    owner_id: 11,
                    location_id: 21
                }
            )
            .is_err()
        );
        let current = db.inventory_page(1, 11, 21, 0, 1)?.items.remove(0);
        db.call(|c| {c.execute_batch("CREATE TRIGGER fail_inventory_receipt BEFORE INSERT ON item_move_metadata WHEN NEW.op='fail' BEGIN SELECT RAISE(ABORT,'test'); END;")?; Ok(())})?;
        assert!(
            db.move_inventory_item(
                "fail".into(),
                current.clone(),
                InventoryPlace {
                    owner_id: 11,
                    location_id: 22,
                    flag_id: 6
                }
            )
            .is_err()
        );
        assert_eq!(
            db.inventory_page(1, 11, 21, 0, 1)?.items,
            vec![current.clone()]
        );
        db.move_item(
            "legacy".into(),
            100,
            Place {
                owner_id: 11,
                location_id: 21,
            },
            Place {
                owner_id: 11,
                location_id: 22,
            },
        )?;
        assert!(
            db.move_inventory_item(
                "legacy".into(),
                current,
                InventoryPlace {
                    owner_id: 11,
                    location_id: 22,
                    flag_id: 6
                }
            )
            .is_err()
        );
        assert!(db.inventory_page(1, 11, 22, 0, 1).is_err());
        db.create_inventory_item(item(101, 1, 1))?;
        db.call(|c| {
            c.prepare_cached("UPDATE items SET location_id=21 WHERE id=101")?.execute([])?;
            Ok(())
        })?;
        assert!(db.inventory_page(1, 11, 21, 0, 1).is_err());
        db.shutdown()?;
        let db = Storage::open(&path, 4)?;
        assert!(db.inventory_page(1, 11, 22, 0, 1).is_err());
        db.move_inventory_item("typed".into(), original, destination)?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn foreign_key_disabled_connection_cannot_replace_delete_or_rename_known_item() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = Storage::open(&path, 4)?;
        setup(&db)?;
        let expected = item(100, 1, 2);
        db.create_inventory_item(expected.clone())?;

        let other = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&other)?;
        other.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        for verb in ["REPLACE", "IGNORE"] {
            let sql = format!(
                "INSERT OR {verb} INTO items(id,type_id,owner_id,location_id,quantity) VALUES(100,99,11,21,1)"
            );
            let error = other
                .execute(&sql, [])
                .expect_err("known item must not be replaced");
            assert!(error.to_string().contains("known item cannot be replaced"));
        }
        let error = other
            .prepare_cached("DELETE FROM items WHERE id=100")?.execute([])
            .expect_err("known item must not be deleted");
        assert!(error.to_string().contains("known item cannot be deleted"));
        assert!(
            other
                .prepare_cached("UPDATE items SET id=101 WHERE id=100")?.execute([])
                .is_err()
        );
        drop(other);

        assert_eq!(db.inventory_page(1, 11, 20, 0, 2)?.items, vec![expected]);
        db.shutdown()?;
        Ok(())
    }


}
