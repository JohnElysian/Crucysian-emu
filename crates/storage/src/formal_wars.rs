//! Formal declarations in the explicitly initialized local universe. This is
//! separate from empire diplomacy and factional warfare. Policy 1 is sealed;
//! missing universe provenance never becomes an empty declaration list.
use super::{CharacterStateSnapshot, Error, Result, Storage, corporation_lookup, id, universe};
use rusqlite::Transaction;

pub const MAX_FORMAL_WARS: usize = 4096;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormalWar {
    pub war_id: u64,
    pub declared_by_id: u32,
    pub against_id: u32,
    pub time_declared: u64,
    pub time_finished: Option<u64>,
    pub retracted: Option<u64>,
    pub mutual: bool,
}
pub struct FormalWarSnapshot {
    pub profile: CharacterStateSnapshot,
    pub owner_id: u64,
    pub wars: Vec<FormalWar>,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE formal_wars(
        war_id INTEGER PRIMARY KEY CHECK(typeof(war_id)='integer' AND war_id>0),
        declared_by_id INTEGER NOT NULL CHECK(typeof(declared_by_id)='integer' AND declared_by_id BETWEEN 1 AND 2147483647),
        against_id INTEGER NOT NULL CHECK(typeof(against_id)='integer' AND against_id BETWEEN 1 AND 2147483647 AND against_id<>declared_by_id),
        time_declared INTEGER NOT NULL CHECK(typeof(time_declared)='integer' AND time_declared>0),
        time_finished INTEGER CHECK(time_finished IS NULL OR (typeof(time_finished)='integer' AND time_finished>=time_declared)),
        retracted INTEGER CHECK(retracted IS NULL OR (typeof(retracted)='integer' AND retracted>=time_declared)),
        mutual INTEGER NOT NULL CHECK(typeof(mutual)='integer' AND mutual IN (0,1)));
        CREATE INDEX formal_wars_declared_by ON formal_wars(declared_by_id,war_id);
        CREATE INDEX formal_wars_against ON formal_wars(against_id,war_id);
        CREATE TRIGGER formal_wars_no_insert BEFORE INSERT ON formal_wars BEGIN SELECT RAISE(ABORT,'formal war mutation unsupported by sealed universe policy'); END;
        CREATE TRIGGER formal_wars_no_update BEFORE UPDATE ON formal_wars BEGIN SELECT RAISE(ABORT,'formal war mutation unsupported by sealed universe policy'); END;
        CREATE TRIGGER formal_wars_no_delete BEFORE DELETE ON formal_wars BEGIN SELECT RAISE(ABORT,'formal war mutation unsupported by sealed universe policy'); END;")?;
    Ok(())
}
impl Storage {
    /// Blocking selected-NPC-corporation read. The root's explicit pristine
    /// origin initializer must have established the immutable world policy.
    pub fn formal_wars_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        owner_id: u64,
        max_rows: usize,
    ) -> Result<FormalWarSnapshot> {
        let (account, character, revision, owner) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
            id(owner_id)?,
        );
        if !(1..=MAX_FORMAL_WARS).contains(&max_rows) {
            return Err(Error::Invalid("formal war read bounds"));
        }
        self.read(move|conn|{
            let tx=conn.transaction()?;
            let context=corporation_lookup::context_in_transaction(&tx,account,character,revision)?;
            if context.membership.corporation_id!=owner as u64 || context.membership.affiliation.alliance_id.is_some() {return Err(Error::NotFound);}
            universe::require_empty_new_universe(&tx)?;
            // A sealed v1 universe cannot acquire declarations. Query the real
            // domain and fail if data contradicts that initialized policy.
            let total:i64=tx.prepare_cached("SELECT count(*) FROM formal_wars")?.query_row([],|row|row.get(0))?;
            if total!=0 {return Err(Error::Integrity("sealed new universe contains formal declarations".into()));}
            let mut wars=Vec::new();
            {
                let mut stmt=tx.prepare_cached("SELECT war_id,declared_by_id,against_id,time_declared,time_finished,retracted,mutual FROM formal_wars WHERE declared_by_id=?1 OR against_id=?1 ORDER BY war_id LIMIT ?2")?;
                let mut rows=stmt.query(rusqlite::params![owner,(max_rows+1) as i64])?;
                while let Some(row)=rows.next()? {
                    if wars.len()==max_rows {return Err(Error::Conflict("formal war response exceeds limit"));}
                    let (war,declared,against,time,finished,retracted,mutual):(i64,u32,u32,i64,Option<i64>,Option<i64>,bool)=(row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?);
                    if war<=0||time<=0||declared==0||against==0||declared==against||finished.is_some_and(|n|n<time)||retracted.is_some_and(|n|n<time){return Err(Error::Integrity("invalid formal war authority".into()));}
                    wars.push(FormalWar{war_id:war as u64,declared_by_id:declared,against_id:against,time_declared:time as u64,time_finished:finished.map(|n|n as u64),retracted:retracted.map(|n|n as u64),mutual});
                }
            }
            tx.commit()?;Ok(FormalWarSnapshot{profile:context.profile,owner_id:owner as u64,wars})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn formal_war_absence_requires_real_initialized_universe_and_sealed_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("wars.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| {conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(3300,2),(3301,2); INSERT INTO static_cache_600002 VALUES(1,6),(2,16);")?;Ok(())})?;
        let created = db.create_character_transaction(command(1, "War Pilot", 1))?;
        let profile = db.character_state_snapshot(1, created.character_id)?;
        assert!(matches!(
            db.formal_wars_snapshot(1, created.character_id, profile.context_revision, 5, 4096),
            Err(Error::NotFound)
        ));
                db.initialize_new_universe(123)?;
        let snapshot =
            db.formal_wars_snapshot(1, created.character_id, profile.context_revision, 5, 4096)?;
        assert_eq!(snapshot.owner_id, 5);
        assert!(snapshot.wars.is_empty());
        assert!(
            db.formal_wars_snapshot(1, created.character_id, profile.context_revision, 6, 4096)
                .is_err()
        );
        assert!(
            db.formal_wars_snapshot(
                1,
                created.character_id,
                profile.context_revision + 1,
                5,
                4096
            )
            .is_err()
        );
        let conn = rusqlite::Connection::open(&path)?;
        assert!(
            conn.prepare_cached("INSERT INTO formal_wars VALUES(1,5,6,123,NULL,NULL,0)")?.execute([])
                .is_err()
        );
        // Contradicting a v1 seal must fail closed, even after external trigger tampering.
        conn.execute_batch("DROP TRIGGER formal_wars_no_insert; INSERT INTO formal_wars VALUES(1,5,6,123,NULL,NULL,0);")?;
        assert!(matches!(
            db.formal_wars_snapshot(1, created.character_id, profile.context_revision, 5, 4096),
            Err(Error::Integrity(_))
        ));
        drop(conn);
        db.shutdown()?;
        Ok(())
    }
}
