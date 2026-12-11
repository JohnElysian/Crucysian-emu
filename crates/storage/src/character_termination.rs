//! The biomass queue. A terminated pilot leaves the account's selection list and
//! frees its slot, but nothing is erased: its items, journal and name all stay, and
//! the pending timestamp it keeps means selection can never pick it again.
use super::{Error, Result, Storage, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_terminations(
           character_id INTEGER PRIMARY KEY REFERENCES characters(id),
           account_id INTEGER NOT NULL REFERENCES accounts(id),
           terminated_filetime INTEGER NOT NULL CHECK(terminated_filetime>0));
         CREATE TRIGGER character_terminations_no_update BEFORE UPDATE ON character_terminations
           BEGIN SELECT RAISE(ABORT,'character termination is final'); END;
         CREATE TRIGGER character_terminations_no_delete BEFORE DELETE ON character_terminations
           BEGIN SELECT RAISE(ABORT,'character termination is final'); END;",
    )?;
    Ok(())
}
/// The pending time of a live pilot on this account. Terminated pilots are gone.
fn pending(tx: &Transaction<'_>, account: i64, character: i64) -> Result<Option<i64>> {
    tx.prepare_cached("SELECT c.delete_prepare_time FROM characters c WHERE c.id=?1 AND c.account_id=?2
         AND NOT EXISTS(SELECT 1 FROM character_terminations t WHERE t.character_id=c.id)")?.query_row(params![character, account],
        |row| row.get::<_, Option<i64>>(0),
    )
    .optional()?
    .ok_or(Error::NotFound)
}
impl Storage {
    /// Queues the pilot, or returns the time of the queue entry it already has.
    pub fn prepare_character_termination(
        &self,
        account_id: u64,
        character_id: u64,
        ready_filetime: u64,
    ) -> Result<u64> {
        let (account, character, ready) =
            (id(account_id)?, id(character_id)?, id(ready_filetime)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let chosen = match pending(&tx, account, character)? {
                Some(existing) if existing > 0 => existing,
                _ => {
                    tx.prepare_cached("UPDATE characters SET delete_prepare_time=?2 WHERE id=?1")?.execute(params![character, ready],
                    )?;
                    ready
                }
            };
            tx.commit()?;
            Ok(chosen as u64)
        })
    }

    pub fn cancel_character_termination(&self, account_id: u64, character_id: u64) -> Result<()> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            pending(&tx, account, character)?;
            tx.prepare_cached("UPDATE characters SET delete_prepare_time=NULL WHERE id=?1")?.execute([character],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn terminate_character(
        &self,
        account_id: u64,
        character_id: u64,
        now_filetime: u64,
    ) -> Result<()> {
        let (account, character, now) = (id(account_id)?, id(character_id)?, id(now_filetime)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match pending(&tx, account, character)? {
                Some(ready) if ready > 0 && ready <= now => {}
                _ => return Err(Error::Conflict("character is not ready for termination")),
            }
            tx.prepare_cached("INSERT INTO character_terminations VALUES(?1,?2,?3)")?.execute(params![character, account, now],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_can_be_undone_until_termination_frees_the_slot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&directory.path().join("biomass.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            tx.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(3300,3),(3301,3); INSERT INTO static_cache_600002 VALUES(3,16);")?;
            tx.commit()?;
            Ok(())
        })?;
        let character = db
            .create_character_transaction(crate::characters::tests::command(1, "Biomass", 1))?
            .character_id;

        assert_eq!(db.prepare_character_termination(1, character, 500)?, 500);
        // Asking again keeps the first time, so waiting cannot be restarted.
        assert_eq!(db.prepare_character_termination(1, character, 900)?, 500);
        assert_eq!(
            db.characters_for_selection(1)?[0].delete_prepare_time,
            Some(500)
        );
        assert!(matches!(
            db.terminate_character(1, character, 499),
            Err(Error::Conflict(_))
        ));
        db.cancel_character_termination(1, character)?;
        assert_eq!(db.characters_for_selection(1)?[0].delete_prepare_time, None);
        assert!(matches!(
            db.terminate_character(1, character, 9_000),
            Err(Error::Conflict(_))
        ));
        // Another account has no claim on this pilot.
        assert!(matches!(
            db.prepare_character_termination(2, character, 500),
            Err(Error::NotFound)
        ));

        db.prepare_character_termination(1, character, 500)?;
        db.terminate_character(1, character, 500)?;
        assert!(db.characters_for_selection(1)?.is_empty());
        assert!(db.character_name_exists("Biomass".into())?);
        assert!(matches!(
            db.terminate_character(1, character, 600),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            db.cancel_character_termination(1, character),
            Err(Error::NotFound)
        ));
        // The slot is free again.
        db.create_character_transaction(crate::characters::tests::command(1, "Second", 2))?;
        assert_eq!(db.characters_for_selection(1)?.len(), 1);
        db.shutdown()?;
        Ok(())
    }
}
