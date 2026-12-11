//! Selected-character ship kill reports, written by the losses themselves (`kills`).
use crate::{Error, Result, Storage, characters, id, map_history, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const MAX_PAGE: u32 = 100;
const MAX_BLOB_BYTES: usize = 64 * 1024;
const MAX_PAGE_BLOB_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug)]
pub struct ShipKillReport {
    pub kill_id: u64,
    pub kill_time: u64,
    pub solar_system_id: u64,
    pub moon_id: Option<u64>,
    pub victim_character_id: Option<u64>,
    pub victim_corporation_id: Option<u64>,
    pub victim_alliance_id: Option<u64>,
    pub victim_faction_id: Option<u64>,
    pub victim_ship_type_id: Option<u64>,
    pub victim_damage_taken: u64,
    pub final_character_id: Option<u64>,
    pub final_corporation_id: Option<u64>,
    pub final_alliance_id: Option<u64>,
    pub final_faction_id: Option<u64>,
    pub final_ship_type_id: Option<u64>,
    pub final_weapon_type_id: Option<u64>,
    pub final_damage_done: u64,
    pub final_security_status: Option<f64>,
    pub kill_blob: String,
}

pub mod queries {
    /// A corporation's kills and losses, the newest first: `(corporation, before kill
    /// ID or NULL, limit)`.
    pub const CORPORATION_REPORTS: &str = "SELECT * FROM (
        SELECT * FROM (SELECT kill_id,kill_time,solar_system_id,moon_id,victim_character_id,victim_corporation_id,victim_alliance_id,victim_faction_id,victim_ship_type_id,victim_damage_taken,final_character_id,final_corporation_id,final_alliance_id,final_faction_id,final_ship_type_id,final_weapon_type_id,final_damage_done,final_security_status,kill_blob
            FROM ship_kill_reports WHERE victim_corporation_id=?1 AND (?2 IS NULL OR kill_id<?2) ORDER BY kill_id DESC LIMIT ?3)
        UNION
        SELECT * FROM (SELECT kill_id,kill_time,solar_system_id,moon_id,victim_character_id,victim_corporation_id,victim_alliance_id,victim_faction_id,victim_ship_type_id,victim_damage_taken,final_character_id,final_corporation_id,final_alliance_id,final_faction_id,final_ship_type_id,final_weapon_type_id,final_damage_done,final_security_status,kill_blob
            FROM ship_kill_reports WHERE final_corporation_id=?1 AND (?2 IS NULL OR kill_id<?2) ORDER BY kill_id DESC LIMIT ?3))
        ORDER BY kill_id DESC LIMIT ?3";
    /// The client's names for a report's columns, in the statement's order.
    pub const REPORT_FIELDS: [&str; 19] = [
        "killID", "killTime", "solarSystemID", "moonID", "victimCharacterID", "victimCorporationID",
        "victimAllianceID", "victimFactionID", "victimShipTypeID", "victimDamageTaken", "finalCharacterID",
        "finalCorporationID", "finalAllianceID", "finalFactionID", "finalShipTypeID", "finalWeaponTypeID",
        "finalDamageDone", "finalSecurityStatus", "killBlob",
    ];
}

/// Schema 43: a corporation's reports are found by its ID.
pub(super) const CORPORATION_INDEXES: &str = "
    CREATE INDEX ship_kills_victim_corporation ON ship_kill_reports(victim_corporation_id,kill_id DESC);
    CREATE INDEX ship_kills_final_corporation ON ship_kill_reports(final_corporation_id,kill_id DESC);
";

pub struct CombatHistorySnapshot {
    pub profile: crate::CharacterStateSnapshot,
    pub reports: Vec<ShipKillReport>,
}

/// Schema only. A migration cannot establish that legacy history was empty.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE character_combat_history_initialization(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), policy INTEGER NOT NULL CHECK(policy=1),
        epoch INTEGER NOT NULL CHECK(epoch>0), origin BLOB NOT NULL CHECK(length(origin)=32),
        generation INTEGER NOT NULL CHECK(generation>0), manifest BLOB NOT NULL CHECK(length(manifest)=32));
      CREATE TABLE ship_kill_reports(
        kill_id INTEGER PRIMARY KEY CHECK(kill_id>0), kill_time INTEGER NOT NULL CHECK(kill_time>0),
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id>0), moon_id INTEGER CHECK(moon_id>0),
        victim_character_id INTEGER CHECK(victim_character_id>0), victim_corporation_id INTEGER CHECK(victim_corporation_id>0),
        victim_alliance_id INTEGER CHECK(victim_alliance_id>0), victim_faction_id INTEGER CHECK(victim_faction_id>0),
        victim_ship_type_id INTEGER CHECK(victim_ship_type_id>0), victim_damage_taken INTEGER NOT NULL CHECK(victim_damage_taken>=0),
        final_character_id INTEGER CHECK(final_character_id>0), final_corporation_id INTEGER CHECK(final_corporation_id>0),
        final_alliance_id INTEGER CHECK(final_alliance_id>0), final_faction_id INTEGER CHECK(final_faction_id>0),
        final_ship_type_id INTEGER CHECK(final_ship_type_id>0), final_weapon_type_id INTEGER CHECK(final_weapon_type_id>0),
        final_damage_done INTEGER NOT NULL CHECK(final_damage_done>=0), final_security_status REAL,
        kill_blob TEXT NOT NULL CHECK(length(CAST(kill_blob AS BLOB))<=65536),
        CHECK(victim_character_id IS NOT NULL OR victim_corporation_id IS NOT NULL));
      CREATE INDEX ship_kills_victim ON ship_kill_reports(victim_character_id,kill_id DESC);
      CREATE INDEX ship_kills_final ON ship_kill_reports(final_character_id,kill_id DESC);
      CREATE TRIGGER combat_history_init_no_update BEFORE UPDATE ON character_combat_history_initialization BEGIN SELECT RAISE(ABORT,'combat history origin is immutable'); END;
      CREATE TRIGGER combat_history_init_no_delete BEFORE DELETE ON character_combat_history_initialization BEGIN SELECT RAISE(ABORT,'combat history origin is immutable'); END;
      CREATE TRIGGER combat_history_init_no_replace BEFORE INSERT ON character_combat_history_initialization WHEN EXISTS(SELECT 1 FROM character_combat_history_initialization) BEGIN SELECT RAISE(ABORT,'combat history origin already exists'); END;
      CREATE TRIGGER ship_kill_reports_no_update BEFORE UPDATE ON ship_kill_reports BEGIN SELECT RAISE(ABORT,'combat reports are immutable'); END;
      CREATE TRIGGER ship_kill_reports_no_delete BEFORE DELETE ON ship_kill_reports BEGIN SELECT RAISE(ABORT,'combat reports are immutable'); END;
      CREATE TRIGGER combat_map_history_sealed BEFORE INSERT ON map_history_events WHEN NEW.kind IN(2,3,4,5,6) AND EXISTS(SELECT 1 FROM character_combat_history_initialization WHERE singleton=1 AND policy=1) BEGIN SELECT RAISE(ABORT,'combat events require a complete combat-history authority'); END;
    "#)?;
    tx.execute_batch(CORPORATION_INDEXES)?;
    Ok(())
}

pub(super) fn authority(tx: &Transaction<'_>, source: map_history::HistorySource) -> Result<()> {
    let (epoch, _) = map_history::authority(tx, source)?;
    let origin: Vec<u8> = tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],
        |r| r.get(0),
    )?;
    let row: Option<(i64,i64,Vec<u8>,i64,Vec<u8>)> = tx.prepare_cached("SELECT policy,epoch,origin,generation,manifest FROM character_combat_history_initialization WHERE singleton=1")?.query_row([],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
    ).optional()?;
    if row
        != Some((
            1,
            id(epoch)?,
            origin,
            id(source.generation)?,
            source.manifest.to_vec(),
        ))
    {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(())
}

impl Storage {
    /// Explicit reviewed startup only, after initializing the source-bound map
    /// history. This asserts that no combat producer was enabled since origin.
    pub fn initialize_reviewed_docked_combat_history(
        &self,
        source: map_history::HistorySource,
    ) -> Result<bool> {
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (epoch,_) = map_history::authority(&tx, source)?;
            universe::require_empty_new_universe(&tx)?;
            let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_combat_history_initialization)")?.query_row([],|r|r.get(0))?;
            if exists { authority(&tx, source)?; tx.commit()?; return Ok(false); }
            let unknown:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM map_history_events WHERE kind IN(2,3,4,5,6)) OR EXISTS(SELECT 1 FROM map_history_hourly WHERE kind IN(2,3,4,5,6)) OR EXISTS(SELECT 1 FROM ship_kill_reports)")?.query_row([],|r|r.get(0))?;
            if unknown { return Err(Error::Conflict("cannot establish complete combat history after combat activity")); }
            let origin:Vec<u8>=tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],|r|r.get(0))?;
            tx.prepare_cached("INSERT INTO character_combat_history_initialization VALUES(1,1,?1,?2,?3,?4)")?.execute(params![id(epoch)?,origin,id(source.generation)?,source.manifest.as_slice()])?;
            tx.commit()?; Ok(true)
        })
    }

    /// Descending kill ID and exclusive cursor are an explicit local policy;
    /// the stock client's exact historical server ordering is not known.
    pub fn character_combat_history_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context: u64,
        source: map_history::HistorySource,
        limit: u32,
        before: Option<u64>,
    ) -> Result<CombatHistorySnapshot> {
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Invalid("combat history page size"));
        }
        let cursor = before.map(id).transpose()?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx,id(account_id)?,id(character_id)?)?;
            if profile.context_revision != expected_context { return Err(Error::Conflict("combat history selected context changed")); }
            authority(&tx,source)?;
            let mut query = tx.prepare_cached("SELECT kill_id,kill_time,solar_system_id,moon_id,victim_character_id,victim_corporation_id,victim_alliance_id,victim_faction_id,victim_ship_type_id,victim_damage_taken,final_character_id,final_corporation_id,final_alliance_id,final_faction_id,final_ship_type_id,final_weapon_type_id,final_damage_done,final_security_status,kill_blob FROM ship_kill_reports WHERE (victim_character_id=?1 OR final_character_id=?1) AND (?2 IS NULL OR kill_id<?2) ORDER BY kill_id DESC LIMIT ?3")?;
            let mut rows=query.query(params![id(character_id)?,cursor,limit])?;
            let mut reports=Vec::new();let mut bytes=0usize;
            while let Some(row)=rows.next()? {
                let positive = |n:usize| -> Result<u64> { let value:i64=row.get(n)?; if value<=0 {return Err(Error::Integrity("invalid combat identity or time".into()));} Ok(value as u64) };
                let optional = |n:usize| -> Result<Option<u64>> { let value:Option<i64>=row.get(n)?; value.map(|v| if v>0 {Ok(v as u64)} else {Err(Error::Integrity("invalid optional combat identity".into()))}).transpose() };
                let count = |n:usize| -> Result<u64> { let value:i64=row.get(n)?; if value<0 {return Err(Error::Integrity("invalid combat damage".into()));} Ok(value as u64) };
                let blob:String=row.get(18)?; bytes=bytes.checked_add(blob.len()).ok_or(Error::Invalid("combat history bytes overflow"))?;
                if blob.len()>MAX_BLOB_BYTES || bytes>MAX_PAGE_BLOB_BYTES || blob.contains('\0') { return Err(Error::Invalid("combat history payload exceeds bounds")); }
                let security:Option<f64>=row.get(17)?;
                if security.is_some_and(|v|!v.is_finite()) {return Err(Error::Integrity("invalid final security status".into()));}
                let report=ShipKillReport {kill_id:positive(0)?,kill_time:positive(1)?,solar_system_id:positive(2)?,moon_id:optional(3)?,victim_character_id:optional(4)?,victim_corporation_id:optional(5)?,victim_alliance_id:optional(6)?,victim_faction_id:optional(7)?,victim_ship_type_id:optional(8)?,victim_damage_taken:count(9)?,final_character_id:optional(10)?,final_corporation_id:optional(11)?,final_alliance_id:optional(12)?,final_faction_id:optional(13)?,final_ship_type_id:optional(14)?,final_weapon_type_id:optional(15)?,final_damage_done:count(16)?,final_security_status:security,kill_blob:blob};
                if report.victim_character_id.is_none() && report.victim_corporation_id.is_none() {return Err(Error::Integrity("combat report victim missing".into()));}
                reports.push(report);
            }
            drop(rows);drop(query);tx.commit()?;Ok(CombatHistorySnapshot {profile,reports})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        characters::tests::{command, fixture},
    };

    #[test]
    fn history_requires_proven_origin_and_rejects_untracked_combat() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("combat.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| { conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,100),(3300,200),(3301,200); INSERT INTO static_cache_600002 VALUES(100,6),(200,16);")?; Ok(()) })?;
        let made = db.create_character_transaction(command(1, "Combat Pilot", 92))?;
        let source = map_history::HistorySource {
            generation: 1,
            manifest: [0xab; 32],
        };
        assert!(
            db.character_combat_history_snapshot(1, made.character_id, 1, source, 25, None)
                .is_err()
        );
        db.initialize_new_universe(123)?;
        db.initialize_reviewed_docked_map_history(source)?;
        assert!(db.initialize_reviewed_docked_combat_history(source)?);
        assert!(!db.initialize_reviewed_docked_combat_history(source)?);
        assert!(
            db.character_combat_history_snapshot(1, made.character_id, 1, source, 25, None)?
                .reports
                .is_empty()
        );
        assert!(
            db.character_combat_history_snapshot(2, made.character_id, 1, source, 25, None)
                .is_err()
        );
        assert!(
            db.character_combat_history_snapshot(1, made.character_id, 2, source, 25, None)
                .is_err()
        );
        let raw = rusqlite::Connection::open(&path)?;
        assert!(
            raw.prepare_cached("INSERT INTO map_history_events VALUES(?1,30000142,124,2)")?.execute([vec![1u8; 16]]
            )
            .is_err()
        );
        // A report, once written by a loss, never changes.
        raw.prepare_cached("INSERT INTO ship_kill_reports(kill_id,kill_time,solar_system_id,victim_character_id,victim_damage_taken,final_damage_done,kill_blob) VALUES(1,124,30000142,?1,0,0,'')")?.execute([id(made.character_id)?])?;
        assert!(raw.execute("UPDATE ship_kill_reports SET kill_time=125", []).is_err());
        assert!(raw.execute("DELETE FROM ship_kill_reports", []).is_err());
        assert_eq!(db.character_combat_history_snapshot(1, made.character_id, 1, source, 25, None)?.reports.len(), 1);
        db.shutdown()?;
        Ok(())
    }
}
