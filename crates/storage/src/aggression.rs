//! Directed aggression timestamps. A NULL victim denotes global aggression.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, combat_history, id,
    map_history::{self, HistorySource},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Crucible's `const.aggressionTime` (01750:3006), in simulation ticks.
pub const AGGRESSION_WINDOW: i64 = 15 * 60 * 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aggression {
    pub victim: Option<u64>,
    pub at: i64,
}

/// What the law holds about a pilot who enters a ballpark.
#[derive(Clone, Debug, PartialEq)]
pub struct PilotLaw {
    pub security: f64,
    pub aggression: Vec<Aggression>,
    /// The pilots they may kill.
    pub kill_rights: Vec<super::killrights::KillRight>,
    pub standings: super::standings::EmpireStandings,
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE aggression_initialization(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        policy INTEGER NOT NULL CHECK(policy=1), epoch INTEGER NOT NULL CHECK(epoch>0),
        origin BLOB NOT NULL CHECK(length(origin)=32), generation INTEGER NOT NULL CHECK(generation>0),
        manifest BLOB NOT NULL CHECK(length(manifest)=32));
      CREATE TABLE aggression_timestamps(aggressor_id INTEGER NOT NULL CHECK(aggressor_id>0),
        victim_id INTEGER CHECK(victim_id>0 AND victim_id<>aggressor_id), last_sim_time INTEGER NOT NULL CHECK(last_sim_time>0));
      CREATE UNIQUE INDEX aggression_directed ON aggression_timestamps(aggressor_id,victim_id) WHERE victim_id IS NOT NULL;
      CREATE UNIQUE INDEX aggression_global ON aggression_timestamps(aggressor_id) WHERE victim_id IS NULL;
      CREATE INDEX aggression_live ON aggression_timestamps(aggressor_id,last_sim_time);
      CREATE TRIGGER aggression_initialization_no_update BEFORE UPDATE ON aggression_initialization BEGIN SELECT RAISE(ABORT,'aggression origin immutable'); END;
      CREATE TRIGGER aggression_initialization_no_delete BEFORE DELETE ON aggression_initialization BEGIN SELECT RAISE(ABORT,'aggression origin immutable'); END;
      CREATE TRIGGER aggression_initialization_no_replace BEFORE INSERT ON aggression_initialization WHEN EXISTS(SELECT 1 FROM aggression_initialization) BEGIN SELECT RAISE(ABORT,'aggression origin already exists'); END;
      CREATE TRIGGER aggression_requires_origin BEFORE INSERT ON aggression_timestamps WHEN NOT EXISTS(SELECT 1 FROM aggression_initialization WHERE singleton=1) BEGIN SELECT RAISE(ABORT,'aggression origin missing'); END;
      CREATE TRIGGER aggression_no_rewind BEFORE UPDATE ON aggression_timestamps WHEN NEW.aggressor_id<>OLD.aggressor_id OR NEW.victim_id IS NOT OLD.victim_id OR NEW.last_sim_time<OLD.last_sim_time BEGIN SELECT RAISE(ABORT,'aggression cannot rewind or change identity'); END;
    "#)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        characters::tests::{command, fixture},
    };
    #[test]
    fn docked_absence_requires_sealed_combat_origin_and_selected_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("aggression.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| {conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,100),(3300,200),(3301,200); INSERT INTO static_cache_600002 VALUES(100,6),(200,16);")?;Ok(())})?;
        let made = db.create_character_transaction(command(1, "Aggression Pilot", 91))?;
        let source = HistorySource {
            generation: 1,
            manifest: [0xab; 32],
        };
        assert!(db.initialize_reviewed_docked_aggression(source).is_err());
        db.initialize_new_universe(123)?;
        db.initialize_reviewed_docked_map_history(source)?;
        assert!(db.initialize_reviewed_docked_aggression(source).is_err());
        db.initialize_reviewed_docked_combat_history(source)?;
        assert!(db.initialize_reviewed_docked_aggression(source)?);
        assert!(!db.initialize_reviewed_docked_aggression(source)?);
        assert!(
            db.docked_aggression_snapshot(1, made.character_id, 1, 7, source, 100)
                .is_ok()
        );
        assert!(
            db.docked_aggression_snapshot(2, made.character_id, 1, 7, source, 100)
                .is_err()
        );
        assert!(
            db.docked_aggression_snapshot(1, made.character_id, 1, 8, source, 100)
                .is_err()
        );
        let raw = rusqlite::Connection::open(&path)?;
        raw.execute("INSERT INTO aggression_timestamps VALUES(?1,NULL,100)", [id(made.character_id)?])?;
        assert!(raw.execute("INSERT INTO aggression_timestamps VALUES(?1,NULL,101)", [id(made.character_id)?]).is_err());
        assert!(raw.execute("UPDATE aggression_timestamps SET last_sim_time=99", []).is_err());
        assert_eq!(db.read_law(made.character_id, 100)?.aggression, vec![Aggression { victim: None, at: 100 }]);
        assert!(db.read_law(made.character_id, 100 + AGGRESSION_WINDOW)?.aggression.is_empty());
        assert!(raw.prepare_cached("INSERT OR REPLACE INTO aggression_initialization SELECT * FROM aggression_initialization")?.execute([]).is_err());
        db.shutdown()?;
        Ok(())
    }
}

fn authority(tx: &Transaction<'_>, source: HistorySource) -> Result<()> {
    combat_history::authority(tx, source)?;
    let (epoch, _) = map_history::authority(tx, source)?;
    let origin: Vec<u8> = tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],
        |r| r.get(0),
    )?;
    let marker: Option<(i64, i64, Vec<u8>, i64, Vec<u8>)> = tx.prepare_cached("SELECT policy,epoch,origin,generation,manifest FROM aggression_initialization WHERE singleton=1")?.query_row([],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    if marker
        != Some((
            1,
            id(epoch)?,
            origin,
            id(source.generation)?,
            source.manifest.to_vec(),
        ))
    {
        return Err(Error::Conflict(
            "aggression authority not initialized for this world",
        ));
    }
    Ok(())
}

fn live(conn: &rusqlite::Connection, character: i64, now: i64) -> Result<Vec<Aggression>> {
    let mut query = conn.prepare_cached("SELECT victim_id,last_sim_time FROM aggression_timestamps
        WHERE aggressor_id=?1 AND last_sim_time>?2 ORDER BY victim_id")?;
    let rows = query.query_map(params![character, now.saturating_sub(AGGRESSION_WINDOW)], |row| {
        Ok(Aggression { victim: row.get::<_, Option<i64>>(0)?.map(|id| id as u64), at: row.get(1)? })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Called only after the checkpoint's hull, revision and sequence fence.
pub(crate) fn persist(tx: &Transaction<'_>, aggressor: i64, now: i64, entries: &[Aggression]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let cutoff = now.saturating_sub(AGGRESSION_WINDOW);
    tx.prepare_cached("DELETE FROM aggression_timestamps WHERE aggressor_id=?1 AND last_sim_time<=?2")?
        .execute(params![aggressor, cutoff])?;
    let mut update = tx.prepare_cached("INSERT INTO aggression_timestamps VALUES(?1,?2,?3)
        ON CONFLICT DO UPDATE SET last_sim_time=excluded.last_sim_time WHERE last_sim_time<excluded.last_sim_time")?;
    for entry in entries {
        if entry.at > now || entry.at <= 0 {
            return Err(Error::Invalid("aggression timestamp outside its sample"));
        }
        if entry.at > cutoff {
            update.execute(params![aggressor, entry.victim.map(id).transpose()?, entry.at])?;
        }
    }
    Ok(())
}

impl Storage {
    /// Read law and standings together when a pilot enters a ballpark.
    pub fn read_law(&self, character: u64, now: i64) -> Result<PilotLaw> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let character = id(character)?;
            let security = tx.prepare_cached("SELECT rating FROM character_security WHERE character_id=?1")?
                .query_row([character], |row| row.get(0))?;
            let aggression = live(&tx, character, now)?;
            let kill_rights = super::killrights::held(&tx, character)?;
            let standings = super::standings::empire_standings(&tx, character)?;
            tx.commit()?;
            Ok(PilotLaw { security, aggression, kill_rights, standings })
        })
    }
    /// Exclusive startup only. Caller attests this local world has never had
    /// combat/aggression enabled since its verified origin. Never a fallback.
    pub fn initialize_reviewed_docked_aggression(&self, source: HistorySource) -> Result<bool> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            combat_history::authority(&tx, source)?;
            let (epoch, _) = map_history::authority(&tx, source)?;
            let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM aggression_initialization)")?.query_row([],
                |r| r.get(0),
            )?;
            if exists {
                authority(&tx, source)?;
                tx.commit()?;
                return Ok(false);
            }
            let any: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM aggression_timestamps)")?.query_row([],
                |r| r.get(0),
            )?;
            if any {
                return Err(Error::Integrity(
                    "uninitialized aggression contains records".into(),
                ));
            }
            let origin: Vec<u8> = tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],
                |r| r.get(0),
            )?;
            tx.prepare_cached("INSERT INTO aggression_initialization VALUES(1,1,?1,?2,?3,?4)")?.execute(params![
                    id(epoch)?,
                    origin,
                    id(source.generation)?,
                    source.manifest.as_slice()
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Check the selected context and immutable origin before returning live rows.
    pub fn docked_aggression_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        system_id: u64,
        source: HistorySource,
        now: i64,
    ) -> Result<(CharacterStateSnapshot, Vec<Aggression>)> {
        let (account, character, revision, system) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(system_id)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64
                || profile.solar_system_id != system as u64
                || profile.delete_prepare_time.is_some_and(|v| v > 0)
            {
                return Err(Error::Conflict("aggression selected context changed"));
            }
            authority(&tx, source)?;
            let rows = live(&tx, character, now)?;
            tx.commit()?;
            Ok((profile, rows))
        })
    }
}
