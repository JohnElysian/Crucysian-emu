//! Medical-clone and biography authority for newly created characters.
//! Legacy absence stays unknown. New-clone policy 1 uses the selected start
//! station and target typeCloneGradeAlpha=164; this does not implement death.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
pub const CLONE_GRADE_ALPHA: u32 = 164;
pub const NEW_CHARACTER_SHEET_POLICY: u64 = 1;
const MAX_NOTE_UNITS: usize = 5000;
const MAX_NOTES: i64 = 2000;
const MAX_BIO_UNITS: usize = 1000;
pub struct CharacterSheetSnapshot {
    pub profile: CharacterStateSnapshot,
    pub home_station_id: u64,
    pub clone_type_id: u32,
    pub biography: String,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE character_medical_state(
      character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
      home_station_id INTEGER NOT NULL CHECK(typeof(home_station_id)='integer' AND home_station_id>0),
      clone_type_id INTEGER NOT NULL CHECK(typeof(clone_type_id)='integer' AND clone_type_id>0),
      policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE character_biographies(character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
      description TEXT NOT NULL CHECK(typeof(description)='text' AND length(description)<=4000));")?;
    for table in ["character_medical_state", "character_biographies"] {
        tx.execute_batch(&format!("CREATE TRIGGER sheet_{table}_no_replace BEFORE INSERT ON {table} WHEN EXISTS(SELECT 1 FROM {table} WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'character sheet authority cannot be replaced'); END;
          CREATE TRIGGER sheet_{table}_key_immutable BEFORE UPDATE ON {table} WHEN NEW.character_id<>OLD.character_id BEGIN SELECT RAISE(ABORT,'character sheet identity immutable'); END;"))?;
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let row = if action == "INSERT" { "NEW" } else { "OLD" };
            tx.execute_batch(&format!("CREATE TRIGGER sheet_{table}_{action} AFTER {action} ON {table} BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id={row}.character_id; END;"))?;
        }
    }
    Ok(())
}
pub(super) fn initialize(tx: &Transaction<'_>, character: i64, home: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO character_medical_state VALUES(?1,?2,?3,1)")?.execute(params![character, home, CLONE_GRADE_ALPHA],
    )?;
    tx.prepare_cached("INSERT INTO character_biographies VALUES(?1,'')")?.execute([character],
    )?;
    Ok(())
}
pub(super) fn migrate_notes(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE character_note_origins(character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),policy INTEGER NOT NULL CHECK(policy=1));
      CREATE TABLE character_private_notes(character_id INTEGER NOT NULL REFERENCES character_note_origins(character_id),target_id INTEGER NOT NULL CHECK(target_id>0 AND target_id<=2147483647),body TEXT NOT NULL CHECK(length(CAST(body AS BLOB))<=20000),PRIMARY KEY(character_id,target_id));")?;
    Ok(())
}
pub(super) fn initialize_notes(tx: &Transaction<'_>, character: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO character_note_origins VALUES(?1,1)")?.execute([character],
    )?;
    Ok(())
}
impl Storage {
    /// Explicit local-origin recovery only: this server previously had no note
    /// writer. Imported characters are not silently given an empty notebook.
    pub fn initialize_character_notes(&self) -> Result<usize> {
        self.call(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "character_notes")?;
            super::universe::require_empty_new_universe(&tx)?;
            let unknown: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN character_creation_receipts r ON r.character_id=c.id AND r.account_id=c.account_id WHERE NOT EXISTS(SELECT 1 FROM character_note_origins n WHERE n.character_id=c.id) AND r.character_id IS NULL)")?.query_row([covered_through], |r| r.get(0))?;
            if unknown { return Err(Error::IncompleteCharacterProfile); }
            let count = tx.prepare_cached("INSERT INTO character_note_origins SELECT character_id,1 FROM (SELECT * FROM character_service_initializations WHERE character_id>?1) s WHERE NOT EXISTS(SELECT 1 FROM character_note_origins n WHERE n.character_id=s.character_id)")?.execute([covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "character_notes")?; tx.commit()?;
            Ok(count)
        })
    }
    /// Show Info notes belong to the selected author, never to their subject.
    /// Both read and write recheck selection and the actual target identity.
    pub fn character_note(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        target_id: u64,
        edit: Option<String>,
    ) -> Result<String> {
        let (account, character, revision, target) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(target_id)?,
        );
        if target > i32::MAX as i64
            || edit.as_ref().is_some_and(|text| {
                text.len() > 20_000
                    || text.contains('\0')
                    || text.encode_utf16().count() > MAX_NOTE_UNITS
            })
        {
            return Err(Error::Invalid("character note exceeds target bounds"));
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(if edit.is_some() {TransactionBehavior::Immediate} else {TransactionBehavior::Deferred})?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision != revision as u64 || profile.delete_prepare_time.is_some_and(|time|time>0) {return Err(Error::Conflict("private note selected context changed"));}
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_note_origins WHERE character_id=?1 AND policy=1)")?.query_row([character],|r|r.get(0))?;
            if !initialized {return Err(Error::IncompleteCharacterProfile);}
            let mut known:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1)")?.query_row([target],|r|r.get(0))?;
            if !known {
                let catalog:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_table_registry WHERE source_name='cache_3200016' AND table_name='static_cache_3200016' AND row_count>0)")?.query_row([],|r|r.get(0))?;
                if catalog {known=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_3200016 WHERE characterID=?1)")?.query_row([target],|r|r.get(0))?;}
            }
            if !known {return Err(Error::NotFound);}
            let old:Option<String>=tx.prepare_cached("SELECT body FROM character_private_notes WHERE character_id=?1 AND target_id=?2")?.query_row(params![character,target],|r|r.get(0)).optional()?;
            let value=if let Some(body)=edit {
                if body.is_empty() {tx.prepare_cached("DELETE FROM character_private_notes WHERE character_id=?1 AND target_id=?2")?.execute(params![character,target])?;}
                else {
                    if old.is_none() && tx.prepare_cached("SELECT count(*) FROM character_private_notes WHERE character_id=?1")?.query_row([character],|r|r.get::<_,i64>(0))? >= MAX_NOTES {return Err(Error::Invalid("private note capacity exceeded"));}
                    tx.prepare_cached("INSERT INTO character_private_notes VALUES(?1,?2,?3) ON CONFLICT(character_id,target_id) DO UPDATE SET body=excluded.body WHERE body<>excluded.body")?.execute(params![character,target,body])?;
                }
                body
            } else {old.unwrap_or_default()};
            if value.len()>20_000 || value.contains('\0') || value.encode_utf16().count()>MAX_NOTE_UNITS {return Err(Error::Integrity("invalid stored private note".into()));}
            tx.commit()?; Ok(value)
        })
    }
    pub fn character_sheet_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
    ) -> Result<CharacterSheetSnapshot> {
        let (account, character, revision) =
            (id(account_id)?, id(character_id)?, id(context_revision)?);
        self.read(move|conn|{
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|n|n>0){return Err(Error::Conflict("character sheet context changed"));}
            let row:Option<(i64,u32,i64,String)>=tx.prepare_cached("SELECT m.home_station_id,m.clone_type_id,m.policy_version,b.description FROM character_medical_state m JOIN character_biographies b ON b.character_id=m.character_id WHERE m.character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
            let Some((home,clone,policy,biography))=row else{return Err(Error::IncompleteCharacterProfile);};
            if home<=0 || clone==0 || policy!=1 || validate_biography(&biography).is_err(){return Err(Error::Integrity("invalid character sheet authority".into()));}
            tx.commit()?;Ok(CharacterSheetSnapshot{profile,home_station_id:home as u64,clone_type_id:clone,biography})
        })
    }
    pub fn set_character_biography(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        description: String,
    ) -> Result<()> {
        validate_biography(&description)?;
        let (account, character, revision) =
            (id(account_id)?, id(character_id)?, id(context_revision)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64
                || profile.delete_prepare_time.is_some_and(|n| n > 0)
            {
                return Err(Error::Conflict("character biography context changed"));
            }
            if tx.prepare_cached("UPDATE character_biographies SET description=?2 WHERE character_id=?1")?.execute(params![character, description],
            )? != 1
            {
                return Err(Error::IncompleteCharacterProfile);
            }
            tx.commit()?;
            Ok(())
        })
    }
}
fn validate_biography(value: &str) -> Result<()> {
    if value.len() > 4000 || value.contains('\0') || value.encode_utf16().count() > MAX_BIO_UNITS {
        return Err(Error::Invalid("biography exceeds target bounds"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_home_clone_biography_context_and_publication_are_one_authority() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sheet.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        let created = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Sheet Pilot",
            1,
        ))?;
        let before = db.character_sheet_snapshot(1, created.character_id, 1)?;
        assert_eq!(Some(before.home_station_id), before.profile.station_id);
        assert_eq!(before.clone_type_id, 164);
        assert_eq!(before.biography, "");
        db.set_character_biography(
            1,
            created.character_id,
            1,
            "A pilot among the stars.".into(),
        )?;
        let after = db.character_sheet_snapshot(1, created.character_id, 1)?;
        assert_eq!(after.biography, "A pilot among the stars.");
        assert!(after.profile.data_revision > before.profile.data_revision);
        assert!(
            db.character_sheet_snapshot(2, created.character_id, 1)
                .is_err()
        );
        assert!(
            db.set_character_biography(1, created.character_id, 2, "stale".into())
                .is_err()
        );
        assert!(validate_biography(&"🚀".repeat(500)).is_ok());
        assert!(validate_biography(&"🚀".repeat(501)).is_err());
        let (_, guard) = db.reserve_character_publication(1, created.character_id)?;
        assert!(
            db.set_character_biography(1, created.character_id, 1, "while publishing".into())
                .is_err()
        );
        drop(guard);
        db.character_note(
            1,
            created.character_id,
            1,
            created.character_id,
            Some("Private observation.".into()),
        )?;
        let other = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Other Observer",
            2,
        ))?;
        assert_eq!(
            db.character_note(2, other.character_id, 1, created.character_id, None)?,
            ""
        );
        db.character_note(
            2,
            other.character_id,
            1,
            created.character_id,
            Some("Different observer.".into()),
        )?;
        assert_eq!(
            db.character_note(1, created.character_id, 1, created.character_id, None)?,
            "Private observation."
        );
        assert!(
            db.character_note(2, created.character_id, 1, created.character_id, None)
                .is_err()
        );
        assert!(
            db.character_note(
                1,
                created.character_id,
                2,
                created.character_id,
                Some("stale".into())
            )
            .is_err()
        );
        assert!(
            db.character_note(
                1,
                created.character_id,
                1,
                created.character_id,
                Some("🚀".repeat(2501))
            )
            .is_err()
        );
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        assert_eq!(
            reopened.character_note(1, created.character_id, 1, created.character_id, None)?,
            "Private observation."
        );
        reopened.character_note(
            1,
            created.character_id,
            1,
            created.character_id,
            Some(String::new()),
        )?;
        assert_eq!(
            reopened.character_note(1, created.character_id, 1, created.character_id, None)?,
            ""
        );
        assert_eq!(
            reopened
                .character_sheet_snapshot(1, created.character_id, 1)?
                .biography,
            after.biography
        );
        reopened.shutdown()?;
        Ok(())
    }
}
