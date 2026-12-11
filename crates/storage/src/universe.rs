//! Explicit universe-wide authority for dynamic system-map objects.
//!
//! Schema migration never infers that an existing universe is empty. Version 1
//! is a sealed new-universe policy; it has no player-created map objects. The
//! server seals it the first time it opens a universe, after proving that the
//! universe holds no runtime state this policy cannot explain.
use super::{Error, Result, Storage, id};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

pub const EMPTY_NEW_UNIVERSE_V1: u64 = 1;
pub const MAX_DYNAMIC_CELESTIALS_PER_SYSTEM: usize = 4096;

#[derive(Debug, Clone, PartialEq)]
pub struct DynamicCelestial {
    pub group_id: u32,
    pub type_id: u32,
    pub item_id: u64,
    pub item_name: String,
    pub system_id: u64,
    pub orbit_id: Option<u64>,
    pub connector: bool,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}
#[derive(Debug, Clone)]
pub struct DynamicCelestialSnapshot {
    pub policy_version: u64,
    pub origin_receipt_sha256: [u8; 32],
    pub initialized_filetime: u64,
    pub system_id: u64,
    pub objects: Vec<DynamicCelestial>,
}

/// Add the canonical authority without backfilling any universe fact.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE universe_initialization(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        origin_receipt_sha256 BLOB NOT NULL CHECK(length(origin_receipt_sha256)=32),
        origin_backup_sha256 BLOB NOT NULL CHECK(length(origin_backup_sha256)=32),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0)
      );
      CREATE TABLE dynamic_celestials(
        item_id INTEGER PRIMARY KEY CHECK(item_id>0), system_id INTEGER NOT NULL CHECK(system_id>0),
        group_id INTEGER NOT NULL CHECK(group_id>0), type_id INTEGER NOT NULL CHECK(type_id>0),
        item_name TEXT NOT NULL CHECK(length(item_name) BETWEEN 1 AND 1024),
        orbit_id INTEGER CHECK(orbit_id IS NULL OR orbit_id>0),
        connector INTEGER NOT NULL CHECK(connector IN (0,1)),
        x REAL NOT NULL, y REAL NOT NULL, z REAL NOT NULL
      );
      CREATE INDEX dynamic_celestials_system ON dynamic_celestials(system_id,item_id);
      CREATE TRIGGER universe_initialization_no_replace BEFORE INSERT ON universe_initialization
      WHEN EXISTS(SELECT 1 FROM universe_initialization) BEGIN SELECT RAISE(ABORT,'universe initialization is sealed'); END;
      CREATE TRIGGER universe_initialization_no_update BEFORE UPDATE ON universe_initialization
      BEGIN SELECT RAISE(ABORT,'universe initialization is sealed'); END;
      CREATE TRIGGER universe_initialization_no_delete BEFORE DELETE ON universe_initialization
      BEGIN SELECT RAISE(ABORT,'universe initialization is sealed'); END;
      CREATE TRIGGER dynamic_celestials_no_insert BEFORE INSERT ON dynamic_celestials
      BEGIN SELECT RAISE(ABORT,'dynamic celestial mutation unsupported by universe policy'); END;
      CREATE TRIGGER dynamic_celestials_no_update BEFORE UPDATE ON dynamic_celestials
      BEGIN SELECT RAISE(ABORT,'dynamic celestial mutation unsupported by universe policy'); END;
      CREATE TRIGGER dynamic_celestials_no_delete BEFORE DELETE ON dynamic_celestials
      BEGIN SELECT RAISE(ABORT,'dynamic celestial mutation unsupported by universe policy'); END;
    "#)?;
    Ok(())
}

/// Same-transaction guard for domains covered by the sealed new-world policy.
/// Absence is unknown, and malformed or future policy versions fail closed.
pub(super) fn require_empty_new_universe(tx: &Transaction<'_>) -> Result<()> {
    new_universe_epoch(tx).map(|_| ())
}

/// Return the canonical local-world epoch after the same provenance validation
/// used by every new-world domain. A caller needing time bounds uses this
/// helper directly, without a second initialization query.
pub(super) fn new_universe_epoch(tx: &Transaction<'_>) -> Result<u64> {
    let row: Option<(i64, Vec<u8>, Vec<u8>, i64)> = tx.prepare_cached("SELECT policy_version,origin_receipt_sha256,origin_backup_sha256,initialized_filetime FROM universe_initialization WHERE singleton=1")?.query_row([],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
    ).optional()?;
    let (policy, receipt, backup, time) = row.ok_or(Error::NotFound)?;
    if policy != EMPTY_NEW_UNIVERSE_V1 as i64
        || time <= 0
        || receipt.len() != 32
        || backup.len() != 32
        || receipt.iter().all(|v| *v == 0)
        || backup.iter().all(|v| *v == 0)
    {
        return Err(Error::Integrity("invalid universe initialization".into()));
    }
    Ok(time as u64)
}

impl Storage {
    /// Seal the v1 no-player-structures policy the first time the server opens
    /// this universe, after proving its whole current state is explained by that
    /// policy. Invoke on a bounded blocking startup worker, never from an RPC.
    /// Returns true only when this call created the initialization.
    pub fn initialize_new_universe(&self, initialized_filetime: u64) -> Result<bool> {
        let initialized = id(initialized_filetime)?;
        let mut nonce = [0_u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| Error::Invalid("system random source unavailable"))?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            super::contracts::require_empty_registry(&tx)?;
            let existing: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM universe_initialization WHERE singleton=1)")?.query_row([], |r| r.get(0))?;
            if existing {
                new_universe_epoch(&tx)?;
                tx.commit()?;
                return Ok(false);
            }
            let publication: Option<(i64, String, String)> = tx.prepare_cached("SELECT generation,sqlite_sha256,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            let (generation, sqlite_sha256, manifest_sha256) = publication.ok_or(Error::Conflict("universe has no static publication"))?;
            let registered = {
                let mut statement = tx.prepare_cached("SELECT table_name FROM static_table_registry ORDER BY table_name")?;
                statement.query_map([], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?
            };
            // The static universe this world was sealed over, and this world's own
            // identity: the same static data sealed twice is still two universes.
            let mut origin = Sha256::new();
            origin.update(b"crucysian static origin v1\0");
            origin.update(generation.to_le_bytes());
            origin.update(sqlite_sha256.as_bytes());
            origin.update([0]);
            origin.update(manifest_sha256.as_bytes());
            for name in &registered {
                origin.update([0]);
                origin.update(name.as_bytes());
            }
            let origin: [u8; 32] = origin.finalize().into();
            let mut identity = Sha256::new();
            identity.update(b"crucysian universe v1\0");
            identity.update(origin);
            identity.update(initialized.to_le_bytes());
            identity.update(nonce);
            let identity: [u8; 32] = identity.finalize().into();
            let unexplained_characters: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters c LEFT JOIN character_creation_receipts r ON r.character_id=c.id AND r.account_id=c.account_id LEFT JOIN character_runtime rt ON rt.character_id=c.id WHERE r.character_id IS NULL OR rt.character_id IS NULL)")?.query_row([], |r| r.get(0))?;
            let unexplained_ids: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM world_ids w LEFT JOIN characters c ON w.kind='character' AND c.id=w.id LEFT JOIN items i ON w.kind='item' AND i.id=w.id WHERE (w.kind='character' AND c.id IS NULL) OR (w.kind='item' AND i.id IS NULL) OR w.kind NOT IN ('character','item')) OR EXISTS(SELECT 1 FROM characters c LEFT JOIN world_ids w ON w.id=c.id AND w.kind='character' WHERE w.id IS NULL) OR EXISTS(SELECT 1 FROM items i LEFT JOIN world_ids w ON w.id=i.id AND w.kind='item' WHERE w.id IS NULL)")?.query_row([], |r| r.get(0))?;
            // The only supported descendant items are character-owned ships
            // and trained skill items in their actual station, character or
            // active ship. Other kinds/locations require a real world import.
            let unexplained_items: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i LEFT JOIN characters c ON c.id=i.owner_id LEFT JOIN character_runtime rt ON rt.character_id=c.id LEFT JOIN item_metadata m ON m.item_id=i.id LEFT JOIN static_cache_600004 t ON t.typeID=i.type_id LEFT JOIN static_cache_600002 g ON g.groupID=t.groupID LEFT JOIN skill_progress s ON s.item_id=i.id AND s.character_id=i.owner_id AND s.type_id=i.type_id WHERE c.id IS NULL OR rt.character_id IS NULL OR m.item_id IS NULL OR t.typeID IS NULL OR g.groupID IS NULL OR g.categoryID IS NULL OR g.categoryID NOT IN (6,16) OR (g.categoryID=16 AND s.item_id IS NULL) OR i.location_id NOT IN (c.id,rt.station_id,rt.active_ship_id))")?.query_row([], |r| r.get(0))?;
            let any_dynamic: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dynamic_celestials)")?.query_row([], |r| r.get(0))?;
            let any_kill_rights: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_kill_rights)")?.query_row([], |r| r.get(0))?;
            let any_formal_wars: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM formal_wars)")?.query_row([], |r| r.get(0))?;
            if unexplained_characters || unexplained_ids || unexplained_items || any_dynamic || any_kill_rights || any_formal_wars {
                return Err(Error::Conflict("universe descendant has unexplained runtime state"));
            }
            tx.prepare_cached("INSERT INTO universe_initialization(singleton,policy_version,origin_receipt_sha256,origin_backup_sha256,initialized_filetime) VALUES(1,1,?1,?2,?3)")?.execute(params![identity.as_slice(), origin.as_slice(), initialized])?;
            tx.commit()?;
            Ok(true)
        })
    }
    /// Snapshot only a universe explicitly established by a reviewed origin.
    /// The sealed v1 policy must not contain any dynamic entries; if it does,
    /// report integrity failure rather than passing invented or partial facts.
    pub fn dynamic_celestials(&self, system_id: u64) -> Result<DynamicCelestialSnapshot> {
        let system = id(system_id)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            require_empty_new_universe(&tx)?;
            let init: Option<(i64, Vec<u8>, i64)> = tx.prepare_cached("SELECT policy_version,origin_receipt_sha256,initialized_filetime FROM universe_initialization WHERE singleton=1")?.query_row([],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            ).optional()?;
            let (policy, digest, initialized) = init.ok_or(Error::NotFound)?;
            let digest: [u8; 32] = digest.try_into().map_err(|_| Error::Integrity("invalid universe origin digest".into()))?;
            if policy != EMPTY_NEW_UNIVERSE_V1 as i64 || initialized <= 0 || digest == [0; 32] {
                return Err(Error::Integrity("invalid universe initialization".into()));
            }
            // The whole table, not merely this system, is covered by the v1
            // invariant. Its explicit seal makes this indexed check constant.
            let has_any: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dynamic_celestials LIMIT 1)")?.query_row([], |r| r.get(0))?;
            if has_any { return Err(Error::Integrity("sealed empty universe contains dynamic celestials".into())); }
            let mut stmt = tx.prepare_cached("SELECT group_id,type_id,item_id,item_name,system_id,orbit_id,connector,x,y,z FROM dynamic_celestials WHERE system_id=?1 ORDER BY item_id LIMIT ?2")?;
            let mut rows = stmt.query(params![system, (MAX_DYNAMIC_CELESTIALS_PER_SYSTEM + 1) as i64])?;
            let mut objects = Vec::new();
            while let Some(row) = rows.next()? {
                if objects.len() == MAX_DYNAMIC_CELESTIALS_PER_SYSTEM { return Err(Error::Integrity("too many dynamic celestials".into())); }
                let (group, kind, item, name, system, orbit, connector, x, y, z): (i64,i64,i64,String,i64,Option<i64>,i64,f64,f64,f64) = (row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?,row.get(8)?,row.get(9)?);
                if group <= 0 || kind <= 0 || item <= 0 || system <= 0 || orbit.is_some_and(|n| n <= 0) || !(0..=1).contains(&connector) || name.is_empty() || name.len() > 4096 || ![x,y,z].iter().all(|v| v.is_finite() && v.abs() <= f64::from(f32::MAX)) { return Err(Error::Integrity("invalid dynamic celestial".into())); }
                objects.push(DynamicCelestial { group_id: u32::try_from(group).map_err(|_| Error::Invalid("invalid dynamic group"))?, type_id: u32::try_from(kind).map_err(|_| Error::Invalid("invalid dynamic type"))?, item_id: item as u64, item_name: name, system_id: system as u64, orbit_id: orbit.map(|v| v as u64), connector: connector == 1, x: x as f32, y: y as f32, z: z as f32 });
            }
            drop(rows); drop(stmt); tx.commit()?;
            Ok(DynamicCelestialSnapshot { policy_version: policy as u64, origin_receipt_sha256: digest, initialized_filetime: initialized as u64, system_id, objects })
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use rusqlite::Connection;

    #[test]
    fn new_universe_seals_once_and_its_record_is_immutable() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runtime.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| { conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(3300,2),(3301,2); INSERT INTO static_cache_600002 VALUES(1,6),(2,16);")?; Ok(()) })?;
        db.create_character_transaction(command(1, "Origin Pilot", 1))?;
        assert!(matches!(
            db.dynamic_celestials(30_000_142),
            Err(Error::NotFound)
        ));
        assert!(db.initialize_new_universe(123)?);
        assert!(!db.initialize_new_universe(124)?);
        let snapshot = db.dynamic_celestials(30_000_142)?;
        assert_eq!(snapshot.policy_version, EMPTY_NEW_UNIVERSE_V1);
        assert_eq!(snapshot.initialized_filetime, 123);
        assert!(snapshot.objects.is_empty());
        let raw = Connection::open(&path)?;
        assert!(
            raw.prepare_cached("INSERT INTO dynamic_celestials VALUES(1,2,3,4,'x',NULL,0,0,0,0)")?.execute([]
            )
            .is_err()
        );
        assert!(
            raw.prepare_cached("UPDATE universe_initialization SET initialized_filetime=2")?.execute([]
            )
            .is_err()
        );
        drop(raw);
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn unclassified_descendant_never_seals_world() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runtime.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| {
            conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(3300,2),(3301,2); INSERT INTO static_cache_600002 VALUES(1,6),(2,16);")?;
            Ok(())
        })?;
        db.create_character_transaction(command(1, "Origin Other", 1))?;
        db.call(|conn| {
            conn.prepare_cached("DELETE FROM static_cache_600004 WHERE typeID=10")?.execute([])?;
            Ok(())
        })?;
        assert!(db.initialize_new_universe(123).is_err());
        assert!(matches!(
            db.dynamic_celestials(30_000_142),
            Err(Error::NotFound)
        ));
        db.call(|conn| {
            conn.prepare_cached("INSERT INTO static_cache_600004 VALUES(10,1)")?.execute([])?;
            Ok(())
        })?;
        assert!(db.initialize_new_universe(123)?);
        db.shutdown()?;
        Ok(())
    }
}
