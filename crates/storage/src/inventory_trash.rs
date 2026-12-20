//! Irreversible, audited personal-hangar destruction in bounded writer turns.
//! Identities and issuance/move receipts remain; real items end in junkyard 10.
use crate::{
    Error, Storage, characters, id,
    inventory::{self, InventoryItem},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

pub const TRASH_CHUNK_ITEMS: usize = 32;
pub const MAX_TRASH_ITEMS: usize = 65_536;
pub const JUNKYARD_LOCATION: u64 = 10;
pub const TRASHED_FLAG: u32 = 147;

pub struct TrashCommand {
    pub server_nonce: [u8; 16],
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub station_id: u64,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
    pub effective_filetime: u64,
    pub item_ids: Vec<u64>,
}
pub struct PreparedTrash {
    command: TrashCommand,
    fingerprint: [u8; 32],
    chunks: u32,
    validation: Option<ValidatedSelection>,
}
struct ValidatedSelection {
    items: Vec<InventoryItem>,
    data_revision: u64,
}
impl PreparedTrash {
    /// Bounded input normalization/hashing runs before entering the writer.
    pub fn new(mut command: TrashCommand) -> crate::Result<Self> {
        for n in [
            command.account_id,
            command.character_id,
            command.expected_context_revision,
            command.station_id,
            command.catalog_generation,
            command.effective_filetime,
        ] {
            id(n)?;
        }
        if command.server_nonce == [0; 16]
            || command.item_ids.is_empty()
            || command.item_ids.len() > MAX_TRASH_ITEMS
        {
            return Err(Error::Invalid("invalid trash operation bounds"));
        }
        let mut unique = BTreeSet::new();
        for n in &command.item_ids {
            id(*n)?;
            if !unique.insert(*n) {
                return Err(Error::Invalid("duplicate trash item identity"));
            }
        }
        command.item_ids = unique.into_iter().collect();
        let chunks = command.item_ids.len().div_ceil(TRASH_CHUNK_ITEMS) as u32;
        let mut digest = Sha256::new();
        digest.update(b"crucysian-inventory-trash-v1\0");
        for n in [
            command.account_id,
            command.character_id,
            command.expected_context_revision,
            command.station_id,
            command.catalog_generation,
            command.effective_filetime,
        ] {
            digest.update(n.to_le_bytes());
        }
        digest.update(command.catalog_manifest_sha256);
        for n in &command.item_ids {
            digest.update(n.to_le_bytes());
        }
        Ok(Self {
            command,
            fingerprint: digest.finalize().into(),
            chunks,
            validation: None,
        })
    }
    pub fn chunk_count(&self) -> u32 {
        self.chunks
    }
    pub fn total_items(&self) -> u32 {
        self.command.item_ids.len() as u32
    }
}
pub struct TrashReceipt {
    pub replayed: bool,
    pub character_id: u64,
    pub station_id: u64,
    /// Actual new terminal item rows, retaining original quantities/singletons.
    pub trashed_items: Vec<InventoryItem>,
    pub completed_items: u32,
    pub total_items: u32,
    pub next_chunk: u32,
    pub complete: bool,
}
pub struct TrashExecution<P> {
    pub receipt: TrashReceipt,
    pub publication: Option<P>,
}
#[derive(Debug, thiserror::Error)]
pub enum TrashError {
    #[error(transparent)]
    Storage(#[from] Error),
    #[error("trash publication unavailable")]
    PublicationUnavailable,
}
impl From<rusqlite::Error> for TrashError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(Error::Sql(error))
    }
}
pub type TrashResult<T> = std::result::Result<T, TrashError>;

/// Only unfinished operations block travel. The immutable journal grows with
/// every consumed stack, so keep its open set in the same transaction. Chunk
/// order is enforced by trash_chunk_sequence. Rebuild once for existing worlds
/// or if either trigger is missing. No assumptions about nonce or commit order.
pub(crate) fn ensure_pending_index(tx: &Transaction<'_>) -> crate::Result<()> {
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS skill_events_pending
            ON skill_events(character_id,event_id) WHERE delivered=0;",
    )?;
    let installed: bool = tx.query_row(
        "SELECT count(*)=3 FROM sqlite_schema WHERE
          (type='table' AND name='inventory_trash_pending') OR
          (type='trigger' AND name IN ('trash_pending_start','trash_pending_finish'))",
        [], |r| r.get(0),
    )?;
    if !installed {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS inventory_trash_pending(
                character_id INTEGER NOT NULL,
                server_nonce BLOB NOT NULL REFERENCES inventory_trash_operations(server_nonce),
                PRIMARY KEY(character_id,server_nonce)
             ) WITHOUT ROWID;
             DELETE FROM inventory_trash_pending;
             INSERT INTO inventory_trash_pending(character_id,server_nonce)
                SELECT p.character_id,p.server_nonce FROM inventory_trash_operations p
                WHERE (SELECT count(*) FROM inventory_trash_chunks c
                       WHERE c.server_nonce=p.server_nonce)<p.chunk_count;
             CREATE TRIGGER IF NOT EXISTS trash_pending_start AFTER INSERT ON inventory_trash_operations
                BEGIN
                  INSERT INTO inventory_trash_pending VALUES(NEW.character_id,NEW.server_nonce);
                END;
             CREATE TRIGGER IF NOT EXISTS trash_pending_finish AFTER INSERT ON inventory_trash_chunks
                BEGIN
                  DELETE FROM inventory_trash_pending
                    WHERE character_id=(SELECT character_id FROM inventory_trash_operations
                      WHERE server_nonce=NEW.server_nonce AND chunk_count=NEW.chunk_index+1)
                      AND server_nonce=NEW.server_nonce;
                END;
             DROP INDEX IF EXISTS inventory_trash_pending_by_character;",
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pending_index_survives_upgrade_partial_completion_and_rollback() -> crate::Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE skill_events(character_id,event_id,delivered);
         CREATE TABLE inventory_trash_operations(server_nonce BLOB PRIMARY KEY,character_id,chunk_count);
         CREATE TABLE inventory_trash_chunks(server_nonce BLOB,chunk_index INTEGER,PRIMARY KEY(server_nonce,chunk_index));
         INSERT INTO inventory_trash_operations VALUES(x'01',100,1),(x'02',100,3),(x'03',101,1);
         INSERT INTO inventory_trash_chunks VALUES(x'01',0),(x'02',0);",
    )?;
    let mut tx = db.transaction()?;
    ensure_pending_index(&tx)?;
    let count = |conn: &Connection, character: i64| {
        conn.query_row("SELECT count(*) FROM inventory_trash_pending WHERE character_id=?1",
            [character], |r| r.get::<_, i64>(0))
    };
    assert_eq!(count(&tx, 100)?, 1);
    assert_eq!(count(&tx, 101)?, 1);
    tx.execute("INSERT INTO inventory_trash_chunks VALUES(x'02',1)", [])?;
    assert_eq!(count(&tx, 100)?, 1);
    {
        let save = tx.savepoint()?;
        save.execute("INSERT INTO inventory_trash_chunks VALUES(x'02',2)", [])?;
        assert_eq!(count(&save, 100)?, 0);
    }
    assert_eq!(count(&tx, 100)?, 1);
    tx.execute_batch(
        "INSERT INTO inventory_trash_chunks VALUES(x'02',2);
         INSERT INTO inventory_trash_operations VALUES(x'04',100,1);",
    )?;
    assert_eq!(count(&tx, 100)?, 1);
    tx.execute("INSERT INTO inventory_trash_chunks VALUES(x'04',0)", [])?;
    ensure_pending_index(&tx)?;
    assert_eq!(count(&tx, 100)?, 0);
    assert_eq!(count(&tx, 101)?, 1);
    tx.execute_batch("DROP TRIGGER trash_pending_finish;
                      INSERT INTO inventory_trash_chunks VALUES(x'03',0);")?;
    ensure_pending_index(&tx)?;
    assert_eq!(count(&tx, 101)?, 0);
    tx.commit()?;
    Ok(())
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> crate::Result<()> {
    tx.execute_batch(r#"
      CREATE INDEX items_location_children ON items(location_id,id);
      CREATE TABLE inventory_trash_operations(
        server_nonce BLOB PRIMARY KEY CHECK(typeof(server_nonce)='blob' AND length(server_nonce)=16),
        fingerprint BLOB NOT NULL CHECK(typeof(fingerprint)='blob' AND length(fingerprint)=32),
        account_id INTEGER NOT NULL REFERENCES accounts(id),character_id INTEGER NOT NULL REFERENCES characters(id),
        context_revision INTEGER NOT NULL CHECK(context_revision>0),station_id INTEGER NOT NULL CHECK(station_id>0),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),
        effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),
        total_items INTEGER NOT NULL CHECK(total_items BETWEEN 1 AND 65536),
        chunk_count INTEGER NOT NULL CHECK(chunk_count=(total_items+31)/32),policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE inventory_item_tombstones(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        server_nonce BLOB NOT NULL REFERENCES inventory_trash_operations(server_nonce),
        ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 65535),
        UNIQUE(server_nonce,ordinal));
      CREATE TABLE inventory_trash_chunks(
        server_nonce BLOB NOT NULL REFERENCES inventory_trash_operations(server_nonce),
        chunk_index INTEGER NOT NULL CHECK(chunk_index BETWEEN 0 AND 2047),
        first_ordinal INTEGER NOT NULL CHECK(first_ordinal=chunk_index*32),
        item_count INTEGER NOT NULL CHECK(item_count BETWEEN 1 AND 32),
        PRIMARY KEY(server_nonce,chunk_index));
      CREATE TRIGGER trash_parent_no_replace BEFORE INSERT ON inventory_trash_operations
       WHEN EXISTS(SELECT 1 FROM inventory_trash_operations WHERE server_nonce=NEW.server_nonce)
       BEGIN SELECT RAISE(ABORT,'trash operation cannot be replaced'); END;
      CREATE TRIGGER trash_identity_no_replace BEFORE INSERT ON inventory_item_tombstones
       WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=NEW.item_id OR (server_nonce=NEW.server_nonce AND ordinal=NEW.ordinal))
       BEGIN SELECT RAISE(ABORT,'destroyed identity cannot be replaced'); END;
      CREATE TRIGGER trash_identity_terminal BEFORE INSERT ON inventory_item_tombstones
       WHEN NOT EXISTS(SELECT 1 FROM inventory_trash_operations p JOIN items i ON i.id=NEW.item_id
            JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id
            WHERE p.server_nonce=NEW.server_nonce AND NEW.ordinal<p.total_items AND i.owner_id=p.character_id
              AND i.location_id=10 AND m.flag_id=147 AND w.kind='item')
         OR EXISTS(SELECT 1 FROM character_runtime WHERE active_ship_id=NEW.item_id)
         OR EXISTS(SELECT 1 FROM items WHERE location_id=NEW.item_id)
         OR EXISTS(SELECT 1 FROM skill_progress WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'trash tombstone lacks terminal item authority'); END;
      CREATE TRIGGER trash_chunk_sequence BEFORE INSERT ON inventory_trash_chunks
       WHEN NEW.chunk_index<>(SELECT count(*) FROM inventory_trash_chunks WHERE server_nonce=NEW.server_nonce)
         OR NEW.first_ordinal<>coalesce((SELECT sum(item_count) FROM inventory_trash_chunks WHERE server_nonce=NEW.server_nonce),0)
         OR NEW.item_count<>(SELECT min(32,total_items-NEW.first_ordinal) FROM inventory_trash_operations WHERE server_nonce=NEW.server_nonce)
         OR NEW.item_count<>(SELECT count(*) FROM inventory_item_tombstones WHERE server_nonce=NEW.server_nonce AND ordinal>=NEW.first_ordinal AND ordinal<NEW.first_ordinal+NEW.item_count)
       BEGIN SELECT RAISE(ABORT,'trash progress does not match destroyed items'); END;
      CREATE TRIGGER trash_parent_revision AFTER INSERT ON inventory_trash_operations
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER trash_tombstone_revision AFTER INSERT ON inventory_item_tombstones
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM inventory_trash_operations WHERE server_nonce=NEW.server_nonce); END;
      CREATE TRIGGER trash_chunk_revision AFTER INSERT ON inventory_trash_chunks
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM inventory_trash_operations WHERE server_nonce=NEW.server_nonce); END;
      CREATE TRIGGER trashed_item_no_update BEFORE UPDATE ON items WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'destroyed item is terminal'); END;
      CREATE TRIGGER trashed_item_no_delete BEFORE DELETE ON items WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'destroyed item identity is retained'); END;
      CREATE TRIGGER trashed_destination_no_insert BEFORE INSERT ON items
       WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=NEW.location_id)
       BEGIN SELECT RAISE(ABORT,'destroyed container cannot receive items'); END;
      CREATE TRIGGER trashed_destination_no_update BEFORE UPDATE OF location_id ON items
       WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=NEW.location_id)
       BEGIN SELECT RAISE(ABORT,'destroyed container cannot receive items'); END;
    "#)?;
    for table in [
        "inventory_trash_operations",
        "inventory_item_tombstones",
        "inventory_trash_chunks",
    ] {
        for action in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_immutable_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'trash journal is immutable'); END;"))?;
        }
    }
    for table in ["item_metadata", "item_custom_names"] {
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let row = if action == "INSERT" { "NEW" } else { "OLD" };
            let new_identity = if action == "UPDATE" {
                " OR item_id=NEW.item_id"
            } else {
                ""
            };
            tx.execute_batch(&format!("CREATE TRIGGER trashed_{table}_{action} BEFORE {action} ON {table} WHEN EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id={row}.item_id{new_identity}) BEGIN SELECT RAISE(ABORT,'destroyed item metadata is terminal'); END;"))?;
        }
    }
    Ok(())
}

/// Terminal custody for a confirmed implant removal, under the caller's
/// existing immediate transaction. It uses the same immutable trash receipt
/// and tombstone authority as personal inventory destruction.
pub(crate) fn destroy_installed_implant(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    effective_filetime: u64,
) -> crate::Result<()> {
    destroy_clone_implant(
        tx,
        profile,
        item_id,
        profile.character_id,
        effective_filetime,
    )
}
pub(crate) fn destroy_clone_implant(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    location_id: u64,
    effective_filetime: u64,
) -> crate::Result<()> {
    retire_worn(tx, profile, item_id, location_id, 89, b"crucysian-implant-destruction-nonce-v1\0", effective_filetime)
}
/// An expired booster (flag 88) leaves its pilot for the same terminal custody.
pub(crate) fn retire_character_augmentation(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    flag: u32,
    effective_filetime: u64,
) -> crate::Result<()> {
    let domain: &[u8] = match flag {
        89 => b"crucysian-implant-destruction-nonce-v1\0",
        88 => b"crucysian-booster-expiry-nonce-v1\0",
        _ => return Err(Error::Invalid("not a worn augmentation flag")),
    };
    retire_worn(tx, profile, item_id, profile.character_id, flag, domain, effective_filetime)
}
/// A rig leaves its ship only destroyed (00416:552-556, `RigUnFittingInfo`): the same
/// terminal custody, with its own receipt. The caller has already stopped it.
pub(crate) fn destroy_fitted_rig(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    flag: u32,
    effective_filetime: u64,
) -> crate::Result<()> {
    let domain: &[u8] = b"crucysian-rig-destruction-nonce-v1\0";
    retire_worn(tx, profile, item_id, profile.ship_item_id, flag, domain, effective_filetime)
}
/// Move one worn single item (an implant or booster with `flag`) into terminal
/// custody, with a trash receipt whose nonce is fixed by `domain` and the item.
fn retire_worn(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    location_id: u64,
    flag: u32,
    domain: &[u8],
    effective_filetime: u64,
) -> crate::Result<()> {
    let character = id(profile.character_id)?;
    let item = id(item_id)?;
    let location = id(location_id)?;
    let valid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.quantity=1 AND m.flag_id=?4 AND m.encoded_singleton=1 AND w.kind='item' AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id) AND NOT EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id))")?.query_row(params![item,character,location,flag], |r| r.get(0))?;
    if !valid {
        return Err(Error::Conflict("worn item custody changed"));
    }
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(profile.character_id.to_le_bytes());
    hash.update(item_id.to_le_bytes());
    let digest = hash.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest[..16]);
    let plan = PreparedTrash::new(TrashCommand {
        server_nonce: nonce,
        account_id: profile.account_id,
        character_id: profile.character_id,
        expected_context_revision: profile.context_revision,
        station_id: profile.docked_station()?,
        catalog_generation: profile.catalog_generation,
        catalog_manifest_sha256: profile.catalog_manifest_sha256,
        effective_filetime,
        item_ids: vec![item_id],
    })?;
    let c = &plan.command;
    tx.prepare_cached("INSERT INTO inventory_trash_operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,1,1,1)")?.execute(params![
            c.server_nonce.as_slice(),
            plan.fingerprint.as_slice(),
            id(c.account_id)?,
            character,
            id(c.expected_context_revision)?,
            id(c.station_id)?,
            id(c.catalog_generation)?,
            c.catalog_manifest_sha256.as_slice(),
            id(c.effective_filetime)?
        ],
    )?;
    if tx.prepare_cached("UPDATE items SET location_id=10 WHERE id=?1 AND owner_id=?2 AND location_id=?3 AND quantity=1")?.execute(params![item,character,location])? != 1 { return Err(Error::Conflict("worn item changed")); }
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,147,1)")?.execute([item])?;
    tx.prepare_cached("INSERT INTO inventory_item_tombstones VALUES(?1,?2,0)")?.execute(params![item, nonce.as_slice()],
    )?;
    tx.prepare_cached("INSERT INTO inventory_trash_chunks VALUES(?1,0,0,1)")?.execute([nonce.as_slice()],
    )?;
    Ok(())
}

/// A docked hangar stack consumed whole (PLEX converted, a militia letter handed
/// in) keeps its identity and last quantity in the hangar trash custody. Merges
/// retire through the general journal instead (`destruction::retire_merged_stack`).
pub(crate) fn retire_consumed_stack(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    effective_filetime: u64,
) -> crate::Result<InventoryItem> {
    retire_consumed_item(tx, profile, item_id, effective_filetime, false)
}

/// A delivery can require a unique, assembled mission item. Ordinary stack
/// consumption retains the packaged-only check above.
pub(crate) fn retire_consumed_item(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    effective_filetime: u64,
    singleton: bool,
) -> crate::Result<InventoryItem> {
    let character = id(profile.character_id)?;
    let item = id(item_id)?;
    let row: Option<(i64, i64)> = tx
        .prepare_cached("SELECT i.type_id,i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id
             WHERE i.id=?1 AND i.owner_id=?2 AND m.encoded_singleton=?3 AND w.kind='item'
             AND (?3=0 OR EXISTS(SELECT 1 FROM courier_parcels p WHERE p.item_id=i.id))
             AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)
             AND NOT EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id)
             AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)")?.query_row(params![item, character, singleton],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (type_id, quantity) = row.ok_or(Error::Conflict("merged stack custody changed"))?;
    let mut hash = Sha256::new();
    hash.update(b"crucysian-stack-merge-nonce-v1\0");
    hash.update(profile.character_id.to_le_bytes());
    hash.update(item_id.to_le_bytes());
    let digest = hash.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest[..16]);
    let plan = PreparedTrash::new(TrashCommand {
        server_nonce: nonce,
        account_id: profile.account_id,
        character_id: profile.character_id,
        expected_context_revision: profile.context_revision,
        station_id: profile.docked_station()?,
        catalog_generation: profile.catalog_generation,
        catalog_manifest_sha256: profile.catalog_manifest_sha256,
        effective_filetime,
        item_ids: vec![item_id],
    })?;
    let c = &plan.command;
    tx.prepare_cached("INSERT INTO inventory_trash_operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,1,1,1)")?.execute(params![
            c.server_nonce.as_slice(),
            plan.fingerprint.as_slice(),
            id(c.account_id)?,
            character,
            id(c.expected_context_revision)?,
            id(c.station_id)?,
            id(c.catalog_generation)?,
            c.catalog_manifest_sha256.as_slice(),
            id(c.effective_filetime)?
        ],
    )?;
    if tx.prepare_cached("UPDATE items SET location_id=?3 WHERE id=?1 AND owner_id=?2")?.execute(params![item, character, JUNKYARD_LOCATION as i64],
    )? != 1
    {
        return Err(Error::Conflict("merged stack changed"));
    }
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?.execute(params![item, TRASHED_FLAG, singleton],
    )?;
    tx.prepare_cached("INSERT INTO inventory_item_tombstones VALUES(?1,?2,0)")?.execute(params![item, nonce.as_slice()],
    )?;
    tx.prepare_cached("INSERT INTO inventory_trash_chunks VALUES(?1,0,0,1)")?.execute([nonce.as_slice()],
    )?;
    Ok(InventoryItem {
        item: crate::Item {
            id: item_id,
            type_id: type_id as u64,
            owner_id: profile.character_id,
            location_id: JUNKYARD_LOCATION,
            quantity: quantity as u64,
        },
        flag_id: TRASHED_FLAG,
        encoded_singleton: u64::from(singleton),
    })
}

/// Terminal custody of a confirmed, owned single license unit.
pub(crate) fn destroy_redeemed_license(
    tx: &Transaction<'_>,
    profile: &crate::CharacterStateSnapshot,
    item_id: u64,
    effective_filetime: u64,
) -> crate::Result<()> {
    let character = id(profile.character_id)?;
    let item = id(item_id)?;
    let valid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.type_id=29668 AND i.quantity=1 AND m.flag_id=4 AND m.encoded_singleton=0 AND w.kind='item' AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id) AND NOT EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id))")?.query_row(params![item,character,id(profile.docked_station()?)?], |r| r.get(0))?;
    if !valid {
        return Err(Error::Conflict("license custody changed"));
    }
    let mut hash = Sha256::new();
    hash.update(b"crucysian-license-redemption-nonce-v1\0");
    hash.update(profile.character_id.to_le_bytes());
    hash.update(item_id.to_le_bytes());
    let digest = hash.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest[..16]);
    let plan = PreparedTrash::new(TrashCommand {
        server_nonce: nonce,
        account_id: profile.account_id,
        character_id: profile.character_id,
        expected_context_revision: profile.context_revision,
        station_id: profile.docked_station()?,
        catalog_generation: profile.catalog_generation,
        catalog_manifest_sha256: profile.catalog_manifest_sha256,
        effective_filetime,
        item_ids: vec![item_id],
    })?;
    let c = &plan.command;
    tx.prepare_cached("INSERT INTO inventory_trash_operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,1,1,1)")?.execute(params![
            c.server_nonce.as_slice(),
            plan.fingerprint.as_slice(),
            id(c.account_id)?,
            character,
            id(c.expected_context_revision)?,
            id(c.station_id)?,
            id(c.catalog_generation)?,
            c.catalog_manifest_sha256.as_slice(),
            id(c.effective_filetime)?
        ],
    )?;
    if tx.prepare_cached("UPDATE items SET location_id=10 WHERE id=?1 AND owner_id=?2 AND location_id=?3 AND quantity=1")?.execute(params![item,character,id(profile.docked_station()?)?])? != 1 { return Err(Error::Conflict("license item changed")); }
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,147,0)")?.execute([item])?;
    tx.prepare_cached("INSERT INTO inventory_item_tombstones VALUES(?1,?2,0)")?.execute(params![item, nonce.as_slice()],
    )?;
    tx.prepare_cached("INSERT INTO inventory_trash_chunks VALUES(?1,0,0,1)")?.execute([nonce.as_slice()],
    )?;
    Ok(())
}

impl Storage {
    /// One full owned/source snapshot before any destruction. A one-second
    /// writer budget bounds validation; expiry aborts with no item mutations.
    pub fn validate_inventory_trash(
        &self,
        mut plan: PreparedTrash,
    ) -> TrashResult<Arc<PreparedTrash>> {
        self.read(move |conn| {
            Ok((|| -> TrashResult<_> {
                let tx = conn.transaction()?;
                let profile = validate_context(&tx, &plan.command)?;
                let items = eligible_items(
                    &tx,
                    &plan.command,
                    &plan.command.item_ids,
                    Some(std::time::Instant::now()),
                )?;
                plan.validation = Some(ValidatedSelection {
                    items,
                    data_revision: profile.data_revision,
                });
                tx.commit()?;
                Ok(Arc::new(plan))
            })())
        })?
    }
    pub fn execute_inventory_trash_chunk<P, F>(
        &self,
        plan: Arc<PreparedTrash>,
        chunk: u32,
        prepare: F,
    ) -> TrashResult<TrashExecution<P>>
    where
        P: Send + 'static,
        F: FnOnce(&TrashReceipt) -> TrashResult<P> + Send + 'static,
    {
        if chunk >= plan.chunks {
            return Err(Error::Invalid("trash chunk exceeds plan").into());
        }
        self.call(move |conn| Ok(execute_chunk(conn, &plan, chunk, prepare)))?
    }
}

fn execute_chunk<P, F>(
    conn: &mut Connection,
    plan: &PreparedTrash,
    chunk: u32,
    prepare: F,
) -> TrashResult<TrashExecution<P>>
where
    F: FnOnce(&TrashReceipt) -> TrashResult<P>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let c = &plan.command;
    let validated = plan
        .validation
        .as_ref()
        .ok_or(Error::Invalid("trash selection has not been validated"))?;
    let profile = validate_context(&tx, c)?;
    let started: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM inventory_trash_operations WHERE server_nonce=?1)")?.query_row([c.server_nonce.as_slice()],
        |r| r.get(0),
    )?;
    if chunk == 0 && !started && profile.data_revision != validated.data_revision {
        return Err(Error::Conflict("trash snapshot changed before first destruction").into());
    }
    let old: Option<Vec<u8>> = tx
        .prepare_cached("SELECT fingerprint FROM inventory_trash_operations WHERE server_nonce=?1")?.query_row([c.server_nonce.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old) = old {
        if old != plan.fingerprint {
            return Err(Error::Conflict("trash operation reused with different input").into());
        }
    } else {
        if chunk != 0 {
            return Err(Error::Conflict("trash operation must start at first chunk").into());
        }
        tx.prepare_cached("INSERT INTO inventory_trash_operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,1)")?.execute(params![
                c.server_nonce.as_slice(),
                plan.fingerprint.as_slice(),
                id(c.account_id)?,
                id(c.character_id)?,
                id(c.expected_context_revision)?,
                id(c.station_id)?,
                id(c.catalog_generation)?,
                c.catalog_manifest_sha256.as_slice(),
                id(c.effective_filetime)?,
                plan.total_items(),
                plan.chunks
            ],
        )?;
    }
    let (completed_chunks,completed_items):(i64,i64)=tx.prepare_cached("SELECT count(*),coalesce(sum(item_count),0) FROM inventory_trash_chunks WHERE server_nonce=?1")?.query_row([c.server_nonce.as_slice()],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if i64::from(chunk) > completed_chunks {
        return Err(Error::Conflict("trash chunk would skip earlier work").into());
    }
    let replay = i64::from(chunk) < completed_chunks;
    let first = chunk as usize * TRASH_CHUNK_ITEMS;
    let end = (first + TRASH_CHUNK_ITEMS).min(c.item_ids.len());
    let mut changed = Vec::with_capacity(end - first);
    if replay {
        for (offset, item_id) in c.item_ids[first..end].iter().enumerate() {
            let exact:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM inventory_item_tombstones t JOIN items i ON i.id=t.item_id JOIN item_metadata m ON m.item_id=i.id WHERE t.server_nonce=?1 AND t.ordinal=?2 AND t.item_id=?3 AND i.owner_id=?4 AND i.location_id=10 AND m.flag_id=147)")?.query_row(params![c.server_nonce.as_slice(),(first+offset) as i64,id(*item_id)?,id(c.character_id)?],|r|r.get(0))?;
            if !exact {
                return Err(Error::Integrity(
                    "trash receipt no longer has exact terminal items".into(),
                )
                .into());
            }
        }
    } else {
        // Validate this atomic unit before changing any of its items. Active
        // ships, other owners/locations and nonempty containers are not a grant
        // of destruction authority merely because an item ID was supplied.
        changed = eligible_items(&tx, c, &c.item_ids[first..end], None)?;
        if changed != validated.items[first..end] {
            return Err(Error::Conflict("validated trash item facts changed").into());
        }
        for (offset, item) in changed.iter_mut().enumerate() {
            crate::insurance::invalidate_for_item_lifecycle(
                &tx,
                item.item.id,
                c.character_id,
                c.effective_filetime,
            )?;
            let affected = tx.prepare_cached("UPDATE items SET location_id=10 WHERE id=?1 AND owner_id=?2 AND location_id=?3")?.execute(params![id(item.item.id)?, id(c.character_id)?, id(c.station_id)?],
            )?;
            if affected != 1 {
                return Err(Error::Conflict("trash item changed during operation").into());
            }
            // Existing item location triggers intentionally invalidate metadata.
            // Restore the actually known singleton with the canonical trash flag.
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,147,?2)")?.execute(params![id(item.item.id)?, item.encoded_singleton as i64],
            )?;
            tx.prepare_cached("INSERT INTO inventory_item_tombstones VALUES(?1,?2,?3)")?.execute(params![
                    id(item.item.id)?,
                    c.server_nonce.as_slice(),
                    (first + offset) as i64
                ],
            )?;
            item.item.location_id = JUNKYARD_LOCATION;
            item.flag_id = TRASHED_FLAG;
        }
        tx.prepare_cached("INSERT INTO inventory_trash_chunks VALUES(?1,?2,?3,?4)")?.execute(params![
                c.server_nonce.as_slice(),
                chunk,
                first as i64,
                (end - first) as i64
            ],
        )?;
    }
    let completed_items = u32::try_from(completed_items)
        .map_err(|_| Error::Integrity("trash progress overflow".into()))?
        + if replay { 0 } else { (end - first) as u32 };
    let next_chunk = u32::try_from(completed_chunks)
        .map_err(|_| Error::Integrity("trash progress overflow".into()))?
        + u32::from(!replay);
    if completed_items > plan.total_items()
        || next_chunk > plan.chunks
        || (next_chunk == plan.chunks) != (completed_items == plan.total_items())
    {
        return Err(Error::Integrity("trash progress is inconsistent".into()).into());
    }
    let receipt = TrashReceipt {
        replayed: replay,
        character_id: c.character_id,
        station_id: c.station_id,
        trashed_items: changed,
        completed_items,
        total_items: plan.total_items(),
        next_chunk,
        complete: next_chunk == plan.chunks,
    };
    let publication = if replay {
        None
    } else {
        Some(prepare(&receipt)?)
    };
    tx.commit()?;
    Ok(TrashExecution {
        receipt,
        publication,
    })
}

fn validate_context(
    tx: &Transaction<'_>,
    c: &TrashCommand,
) -> TrashResult<crate::CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(tx, id(c.account_id)?, id(c.character_id)?)?;
    if profile.delete_prepare_time.is_some_and(|n| n > 0)
        || profile.context_revision != c.expected_context_revision
        || profile.station_id != Some(c.station_id)
        || profile.catalog_generation != c.catalog_generation
        || profile.catalog_manifest_sha256 != c.catalog_manifest_sha256
    {
        return Err(Error::Conflict("trash context or source publication changed").into());
    }
    let actual: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let manifest = c
        .catalog_manifest_sha256
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect::<String>();
    if actual != Some((id(c.catalog_generation)?, manifest)) {
        return Err(Error::Conflict("trash source publication changed").into());
    }
    Ok(profile)
}
fn eligible_items(
    tx: &Transaction<'_>,
    c: &TrashCommand,
    ids: &[u64],
    started: Option<std::time::Instant>,
) -> TrashResult<Vec<InventoryItem>> {
    let mut items = Vec::with_capacity(ids.len());
    let mut query=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.owner_id,i.location_id,EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id),EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id),EXISTS(SELECT 1 FROM character_runtime r WHERE r.active_ship_id=i.id) FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?;
    for (ordinal, item_id) in ids.iter().enumerate() {
        if ordinal % 32 == 0
            && started.is_some_and(|time| time.elapsed() > std::time::Duration::from_secs(1))
        {
            return Err(Error::Conflict("trash validation exceeded writer budget").into());
        }
        let mut rows = query.query([id(*item_id)?])?;
        let Some(row) = rows.next()? else {
            return Err(Error::NotFound.into());
        };
        let owner: i64 = row.get(5)?;
        let location: i64 = row.get(6)?;
        if owner != id(c.character_id)? || location != id(c.station_id)? {
            return Err(Error::NotFound.into());
        }
        let item = inventory::decode_item(row, c.character_id, c.station_id)?;
        if item.flag_id != 4
            || row.get::<_, bool>(7)?
            || row.get::<_, bool>(8)?
            || row.get::<_, bool>(9)?
        {
            return Err(Error::Invalid(
                "trash requires an inactive personal-hangar item without contents",
            )
            .into());
        }
        items.push(item);
    }
    Ok(items)
}
