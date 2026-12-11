//! Current docked context. Runtime validity is not Dogma completeness.
use super::{Error, Result, Storage, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TRIGGER prohibit_character_id_update BEFORE UPDATE ON characters
       WHEN NEW.id<>OLD.id BEGIN SELECT RAISE(ABORT,'world IDs are immutable'); END;
      CREATE TRIGGER prohibit_item_id_update BEFORE UPDATE ON items
       WHEN NEW.id<>OLD.id BEGIN SELECT RAISE(ABORT,'world IDs are immutable'); END;
      -- Conflict replacement may otherwise delete another identity without
      -- firing its DELETE trigger when recursive_triggers is disabled.
      CREATE TRIGGER character_name_conflict_insert BEFORE INSERT ON characters
       WHEN EXISTS(SELECT 1 FROM characters WHERE name=NEW.name COLLATE NOCASE AND id<>NEW.id)
       BEGIN SELECT RAISE(ABORT,'character name belongs to another identity'); END;
      CREATE TRIGGER character_name_conflict_update BEFORE UPDATE ON characters
       WHEN EXISTS(SELECT 1 FROM characters WHERE name=NEW.name COLLATE NOCASE AND id<>OLD.id)
       BEGIN SELECT RAISE(ABORT,'character name belongs to another identity'); END;
      CREATE TRIGGER account_no_replace BEFORE INSERT ON accounts
       WHEN EXISTS(SELECT 1 FROM accounts WHERE id=NEW.id OR username=NEW.username COLLATE BINARY)
       BEGIN SELECT RAISE(ABORT,'account identity cannot be replaced'); END;
      CREATE TRIGGER account_identity_update BEFORE UPDATE ON accounts
       WHEN NEW.id<>OLD.id OR EXISTS(SELECT 1 FROM accounts WHERE username=NEW.username COLLATE BINARY AND id<>OLD.id)
       BEGIN SELECT RAISE(ABORT,'account identity conflict'); END;
      CREATE TRIGGER account_referenced_no_delete BEFORE DELETE ON accounts
       WHEN EXISTS(SELECT 1 FROM characters WHERE account_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'account owns characters'); END;
      CREATE TABLE character_runtime(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        station_id INTEGER CHECK(station_id IS NULL OR (typeof(station_id)='integer' AND station_id>0)),
        solar_system_id INTEGER NOT NULL CHECK(typeof(solar_system_id)='integer' AND solar_system_id>0),
        constellation_id INTEGER NOT NULL CHECK(typeof(constellation_id)='integer' AND constellation_id>0),
        region_id INTEGER NOT NULL CHECK(typeof(region_id)='integer' AND region_id>0),
        active_ship_id INTEGER NOT NULL UNIQUE REFERENCES items(id) CHECK(typeof(active_ship_id)='integer' AND active_ship_id>0),
        context_revision INTEGER NOT NULL CHECK(typeof(context_revision)='integer' AND context_revision BETWEEN 1 AND 9223372036854775807),
        data_revision INTEGER NOT NULL CHECK(typeof(data_revision)='integer' AND data_revision BETWEEN 1 AND 9223372036854775807),
        context_valid INTEGER NOT NULL CHECK(typeof(context_valid)='integer' AND context_valid IN (0,1))
      );
      CREATE TABLE character_runtime_initializations(
        operation TEXT PRIMARY KEY,
        account_id INTEGER NOT NULL REFERENCES accounts(id),
        character_id INTEGER NOT NULL UNIQUE REFERENCES characters(id),
        request_sha256 BLOB NOT NULL CHECK(length(request_sha256)=32),
        station_id INTEGER NOT NULL, solar_system_id INTEGER NOT NULL,
        constellation_id INTEGER NOT NULL, region_id INTEGER NOT NULL,
        active_ship_id INTEGER NOT NULL,
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32)
      );
      -- Publication fences are held in memory by the writer (character_publication.rs);
      -- publication_fenced() is its connection's view of them.
      CREATE TRIGGER runtime_publication_fence BEFORE UPDATE ON character_runtime
       WHEN publication_fenced(OLD.character_id)
       BEGIN SELECT RAISE(ABORT,'character publication is active'); END;
      CREATE TRIGGER runtime_no_replace BEFORE INSERT ON character_runtime
       WHEN EXISTS(SELECT 1 FROM character_runtime WHERE character_id=NEW.character_id OR active_ship_id=NEW.active_ship_id)
       BEGIN SELECT RAISE(ABORT,'runtime cannot be replaced'); END;
      CREATE TRIGGER runtime_no_pending_deletion BEFORE INSERT ON character_runtime
       WHEN EXISTS(SELECT 1 FROM characters WHERE id=NEW.character_id AND coalesce(delete_prepare_time,0)>0)
       BEGIN SELECT RAISE(ABORT,'pending deletion cannot initialize runtime'); END;
      CREATE TRIGGER runtime_no_delete BEFORE DELETE ON character_runtime
       BEGIN SELECT RAISE(ABORT,'runtime cannot be deleted'); END;
      CREATE TRIGGER runtime_initialization_no_replace BEFORE INSERT ON character_runtime_initializations
       WHEN EXISTS(SELECT 1 FROM character_runtime_initializations WHERE operation=NEW.operation OR character_id=NEW.character_id)
       BEGIN SELECT RAISE(ABORT,'runtime initialization cannot be replaced'); END;
      CREATE TRIGGER runtime_initialization_no_update BEFORE UPDATE ON character_runtime_initializations
       BEGIN SELECT RAISE(ABORT,'runtime initialization immutable'); END;
      CREATE TRIGGER runtime_initialization_no_delete BEFORE DELETE ON character_runtime_initializations
       BEGIN SELECT RAISE(ABORT,'runtime initialization immutable'); END;
      CREATE TRIGGER origin_profile_no_update BEFORE UPDATE ON character_profiles
       BEGIN SELECT RAISE(ABORT,'character origin is immutable'); END;
      CREATE TRIGGER origin_profile_no_replace BEFORE INSERT ON character_profiles
       WHEN EXISTS(SELECT 1 FROM character_profiles WHERE character_id=NEW.character_id OR ship_item_id=NEW.ship_item_id)
       BEGIN SELECT RAISE(ABORT,'character origin cannot be replaced'); END;
      CREATE TRIGGER origin_profile_no_delete BEFORE DELETE ON character_profiles
       BEGIN SELECT RAISE(ABORT,'character origin is immutable'); END;
      CREATE TRIGGER runtime_character_no_delete BEFORE DELETE ON characters
       WHEN EXISTS(SELECT 1 FROM character_runtime WHERE character_id=OLD.id)
         OR EXISTS(SELECT 1 FROM character_profiles WHERE character_id=OLD.id)
         OR EXISTS(SELECT 1 FROM character_creation_receipts WHERE character_id=OLD.id)
       BEGIN SELECT RAISE(ABORT,'runtime character cannot be deleted'); END;
      CREATE TRIGGER runtime_character_update AFTER UPDATE ON characters
       WHEN NEW.account_id<>OLD.account_id OR NEW.name<>OLD.name OR NEW.delete_prepare_time IS NOT OLD.delete_prepare_time
       BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.id;
        UPDATE character_runtime SET context_valid=0, context_revision=context_revision+1, data_revision=data_revision+1
         WHERE character_id=OLD.id AND (NEW.account_id<>OLD.account_id OR (coalesce(OLD.delete_prepare_time,0)<=0 AND coalesce(NEW.delete_prepare_time,0)>0));
       END;
      CREATE TRIGGER metadata_no_replace BEFORE INSERT ON item_metadata
       WHEN EXISTS(SELECT 1 FROM item_metadata WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'item metadata cannot be replaced'); END;
      CREATE TRIGGER runtime_wallet_update AFTER UPDATE ON wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT character_id FROM character_wallets WHERE wallet_id IN (OLD.id,NEW.id)); END;
      CREATE TRIGGER runtime_wallet_delete AFTER DELETE ON wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT character_id FROM character_wallets WHERE wallet_id=OLD.id); END;
      CREATE TRIGGER runtime_wallet_insert AFTER INSERT ON wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT character_id FROM character_wallets WHERE wallet_id=NEW.id); END;
      CREATE TRIGGER runtime_wallet_link_insert AFTER INSERT ON character_wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER runtime_wallet_link_update AFTER UPDATE ON character_wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (OLD.character_id,NEW.character_id); END;
      CREATE TRIGGER runtime_wallet_link_delete AFTER DELETE ON character_wallets
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
      CREATE TRIGGER runtime_wallet_link_no_replace BEFORE INSERT ON character_wallets
       WHEN EXISTS(SELECT 1 FROM character_wallets WHERE character_id=NEW.character_id OR wallet_id=NEW.wallet_id)
       BEGIN SELECT RAISE(ABORT,'character wallet cannot be replaced'); END;
      CREATE TRIGGER runtime_customization_insert AFTER INSERT ON character_customization
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER runtime_customization_update AFTER UPDATE ON character_customization
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (OLD.character_id,NEW.character_id); END;
      CREATE TRIGGER runtime_customization_delete AFTER DELETE ON character_customization
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
    "#)?;
    Ok(())
}

/// Explicit account-owned facts for re-establishing a legacy docked context.
/// Item children affect their selected container even when ownership differs.
/// Install on existing v8 databases as part of the v9 transaction too.
pub(super) fn migrate_item_container_revisions(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TRIGGER runtime_item_insert AFTER INSERT ON items BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id IN (NEW.owner_id,NEW.location_id) OR active_ship_id=NEW.location_id;
      END;
      CREATE TRIGGER runtime_item_delete AFTER DELETE ON items BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id IN (OLD.owner_id,OLD.location_id) OR active_ship_id IN (OLD.id,OLD.location_id);
        UPDATE character_runtime SET context_valid=0,context_revision=context_revision+1,data_revision=data_revision+1
         WHERE active_ship_id=OLD.id;
      END;
      CREATE TRIGGER runtime_metadata_insert AFTER INSERT ON item_metadata BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id IN (SELECT owner_id FROM items WHERE id=NEW.item_id)
            OR character_id IN (SELECT location_id FROM items WHERE id=NEW.item_id)
            OR active_ship_id=NEW.item_id
            OR active_ship_id IN (SELECT location_id FROM items WHERE id=NEW.item_id);
        UPDATE character_runtime SET context_valid=0,context_revision=context_revision+1,data_revision=data_revision+1
         WHERE active_ship_id=NEW.item_id;
      END;
      CREATE TRIGGER runtime_metadata_update AFTER UPDATE ON item_metadata
       WHEN NEW.item_id<>OLD.item_id OR NEW.flag_id<>OLD.flag_id OR NEW.encoded_singleton<>OLD.encoded_singleton
       BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id IN (SELECT owner_id FROM items WHERE id IN (OLD.item_id,NEW.item_id))
            OR character_id IN (SELECT location_id FROM items WHERE id IN (OLD.item_id,NEW.item_id))
            OR active_ship_id IN (OLD.item_id,NEW.item_id)
            OR active_ship_id IN (SELECT location_id FROM items WHERE id IN (OLD.item_id,NEW.item_id));
        UPDATE character_runtime SET context_valid=0,context_revision=context_revision+1,data_revision=data_revision+1
         WHERE active_ship_id IN (OLD.item_id,NEW.item_id)
           AND NOT EXISTS(SELECT 1 FROM space_transition_permits p WHERE p.ship_id=OLD.item_id AND OLD.item_id=NEW.item_id);
      END;
      CREATE TRIGGER runtime_metadata_delete AFTER DELETE ON item_metadata BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id IN (SELECT owner_id FROM items WHERE id=OLD.item_id)
            OR character_id IN (SELECT location_id FROM items WHERE id=OLD.item_id)
            OR active_ship_id=OLD.item_id
            OR active_ship_id IN (SELECT location_id FROM items WHERE id=OLD.item_id);
        UPDATE character_runtime SET context_valid=0,context_revision=context_revision+1,data_revision=data_revision+1
         WHERE active_ship_id=OLD.item_id;
      END;
    "#)?;
    Ok(())
}

/// Explicit account-owned facts for re-establishing a legacy docked context.
/// The origin, current publication, ship and its known hangar metadata must all
/// match; this establishes no skill, queue, attribute or effect completeness.
pub struct InitializeCharacterRuntime {
    pub operation: String,
    pub request_sha256: [u8; 32],
    pub account_id: u64,
    pub character_id: u64,
    pub station_id: u64,
    pub solar_system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
    pub active_ship_id: u64,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
}
type InitializationReceipt = (i64, i64, Vec<u8>, i64, i64, i64, i64, i64, i64, Vec<u8>);
impl Storage {
    /// Apply an idempotent initialization operation. An exact retry confirms
    /// the original committed operation; it does not revalidate or restore a
    /// context that was invalidated by a subsequent mutation.
    pub fn initialize_character_runtime(&self, command: InitializeCharacterRuntime) -> Result<()> {
        if command.operation.is_empty()
            || command.operation.len() > 128
            || command.operation.as_bytes().contains(&0)
        {
            return Err(Error::Invalid("invalid runtime operation"));
        }
        let account = id(command.account_id)?;
        let character = id(command.character_id)?;
        let station = id(command.station_id)?;
        let system = id(command.solar_system_id)?;
        let constellation = id(command.constellation_id)?;
        let region = id(command.region_id)?;
        let ship = id(command.active_ship_id)?;
        let generation = id(command.catalog_generation)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let prior: Option<InitializationReceipt> = tx.prepare_cached("SELECT account_id,character_id,request_sha256,station_id,solar_system_id,constellation_id,region_id,active_ship_id,catalog_generation,catalog_manifest_sha256 FROM character_runtime_initializations WHERE operation=?1")?.query_row([&command.operation], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?,r.get(9)?))).optional()?;
            if let Some(existing) = prior {
                if existing != (account,character,command.request_sha256.to_vec(),station,system,constellation,region,ship,generation,command.catalog_manifest_sha256.to_vec()) {
                    return Err(Error::Conflict("runtime initialization retry differs"));
                }
                return Ok(());
            }
            let matches: bool = tx.prepare_cached(r#"SELECT EXISTS(
                SELECT 1 FROM characters c JOIN character_profiles p ON p.character_id=c.id
                JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id AND cr.ship_item_id=p.ship_item_id AND cr.name=c.name COLLATE NOCASE
                JOIN items i ON i.id=p.ship_item_id JOIN item_metadata m ON m.item_id=i.id
                JOIN world_ids wc ON wc.id=c.id AND wc.kind='character'
                JOIN world_ids wi ON wi.id=i.id AND wi.kind='item'
                JOIN static_publication s ON s.singleton=1 AND s.generation=p.catalog_generation
                  AND lower(s.manifest_sha256)=lower(hex(p.catalog_manifest_sha256))
                WHERE c.id=?1 AND c.account_id=?2 AND coalesce(c.delete_prepare_time,0)=0 AND p.station_id=?3 AND p.solar_system_id=?4
                  AND p.constellation_id=?5 AND p.region_id=?6 AND p.ship_item_id=?7
                  AND p.catalog_generation=?8 AND p.catalog_manifest_sha256=?9
                  AND i.type_id=p.ship_type_id AND i.owner_id=c.id AND i.location_id=?3
                  AND i.quantity=1 AND m.flag_id=4 AND m.encoded_singleton=1
            )"#)?.query_row(params![character,account,station,system,constellation,region,ship,generation,command.catalog_manifest_sha256.as_slice()], |r| r.get(0))?;
            if !matches { return Err(Error::Conflict("runtime initialization facts do not match authority")); }
            tx.prepare_cached("INSERT INTO character_runtime VALUES(?1,?2,?3,?4,?5,?6,1,1,1)")?.execute(params![character,station,system,constellation,region,ship])?;
            tx.prepare_cached("INSERT INTO character_runtime_initializations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")?.execute(params![command.operation,account,character,command.request_sha256.as_slice(),station,system,constellation,region,ship,generation,command.catalog_manifest_sha256.as_slice()])?;
            tx.commit()?;
            Ok(())
        })
    }
}
