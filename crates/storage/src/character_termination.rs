//! The biomass queue. A terminated pilot leaves the account's selection list and
//! frees its slot, but nothing is erased: its items, journal and name all stay, and
//! the pending timestamp it keeps means selection can never pick it again.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, skills};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

// Only the invalidation caused by this particular preparation is reversible.
// A ship or ownership change also invalidates the context and advances its revision.
pub(super) const SUSPENDED_CONTEXTS: &str = "
    CREATE TABLE character_termination_contexts(
        character_id INTEGER PRIMARY KEY REFERENCES character_runtime(character_id),
        account_id INTEGER NOT NULL REFERENCES accounts(id),
        context_revision INTEGER NOT NULL CHECK(context_revision>0)
    );";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SUSPENDED_CONTEXTS)?;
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

/// Offline progress can still change while the pilot is dimmed in selection.
/// Verify the same ship and ownership facts as selection, and require a live
/// suspension before evaluating any change against an invalidated context.
pub(super) fn training_profile(
    tx: &Transaction<'_>, account: i64, character: i64,
) -> Result<CharacterStateSnapshot> {
    let profile = characters::detail_snapshot_in_transaction(tx, account, character)?;
    if profile.delete_prepare_time.is_some_and(|time| time > 0) {
        let suspended: bool = tx.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM character_termination_contexts
             WHERE character_id=?1 AND account_id=?2 AND context_revision=?3)",
        )?.query_row(params![character, account, id(profile.context_revision)?], |r| r.get(0))?;
        if !suspended {
            return Err(Error::IncompleteCharacterProfile);
        }
    }
    Ok(profile)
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
                    let before = characters::snapshot_in_transaction(&tx, account, character)?;
                    tx.prepare_cached("UPDATE characters SET delete_prepare_time=?2 WHERE id=?1")?.execute(params![character, ready],
                    )?;
                    let suspended = tx.prepare_cached(
                        "INSERT INTO character_termination_contexts
                         SELECT character_id,?2,context_revision FROM character_runtime
                         WHERE character_id=?1 AND context_valid=0 AND context_revision=?3+1",
                    )?.execute(params![character, account, id(before.context_revision)?])?;
                    if suspended != 1 {
                        return Err(Error::Conflict("character context was not suspended"));
                    }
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
            if !pending(&tx, account, character)?.is_some_and(|time| time > 0) {
                return Ok(());
            }
            let suspended = training_profile(&tx, account, character)?;
            tx.prepare_cached("UPDATE characters SET delete_prepare_time=NULL WHERE id=?1")?.execute([character],
            )?;
            let restored = tx.prepare_cached(
                "UPDATE character_runtime SET context_valid=1,context_revision=context_revision+1,data_revision=data_revision+1
                 WHERE character_id=?1 AND context_valid=0 AND context_revision=?2",
            )?.execute(params![character, id(suspended.context_revision)?])?;
            if restored != 1 {
                return Err(Error::Conflict("suspended character context changed"));
            }
            tx.prepare_cached("DELETE FROM character_termination_contexts WHERE character_id=?1")?
                .execute([character])?;
            characters::snapshot_in_transaction(&tx, account, character)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn terminate_character(
        &self,
        account_id: u64,
        character_id: u64,
        now_filetime: u64,
        training: Option<(Arc<SkillRules>, i64)>,
    ) -> Result<()> {
        let (account, character, now) = (id(account_id)?, id(character_id)?, id(now_filetime)?);
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match pending(&tx, account, character)? {
                Some(ready) if ready > 0 && ready <= now => {}
                _ => return Err(Error::Conflict("character is not ready for termination")),
            }
            // The same settle-and-pause used for an entitlement change preserves
            // the final points, item flag and history while freeing the account.
            if skills::active(&tx, character)?.is_some() {
                let (rules, sim_time) = training.ok_or(Error::Conflict("character training catalog unavailable"))?;
                let transition = skills::prepare_subscription_transition(
                    &tx, account_id, character_id, now_filetime, sim_time, &rules, evaluator,
                )?;
                skills::finish_subscription_transition(&tx, transition)?;
            }
            tx.prepare_cached("DELETE FROM character_termination_contexts WHERE character_id=?1")?
                .execute([character])?;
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
    fn cancellation_never_repairs_an_unrelated_invalidation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("invalid.sqlite"))?;
        let pilot = db.create_character_transaction(crate::characters::tests::command(1, "Suspended", 1))?;
        let character = pilot.character_id;
        db.prepare_character_termination(1, character, 500)?;
        db.call(move |conn| {
            conn.execute("UPDATE character_runtime SET context_revision=context_revision+1
                         WHERE character_id=?1", [id(character)?])?;
            Ok(())
        })?;
        assert!(matches!(db.cancel_character_termination(1, character), Err(Error::IncompleteCharacterProfile)));
        assert!(db.character_state_snapshot(1, character).is_err());
        assert_eq!(db.characters_for_selection(1)?[0].delete_prepare_time, Some(500));
        db.shutdown()
    }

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
        // Character selection also runs without a training catalog in a
        // minimal host. A pilot with no active training needs no settlement.
        let terminate = |now| db.terminate_character(1, character, now, None);
        let before = db.character_state_snapshot(1, character)?;

        assert_eq!(db.prepare_character_termination(1, character, 500)?, 500);
        assert!(matches!(db.character_state_snapshot(1, character), Err(Error::IncompleteCharacterProfile)));
        // Asking again keeps the first time, so waiting cannot be restarted.
        assert_eq!(db.prepare_character_termination(1, character, 900)?, 500);
        assert_eq!(
            db.characters_for_selection(1)?[0].delete_prepare_time,
            Some(500)
        );
        assert!(matches!(
            terminate(499),
            Err(Error::Conflict(_))
        ));
        db.cancel_character_termination(1, character)?;
        assert_eq!(db.characters_for_selection(1)?[0].delete_prepare_time, None);
        let restored = db.character_state_snapshot(1, character)?;
        assert_eq!(restored.ship_item_id, before.ship_item_id);
        assert!(restored.context_revision > before.context_revision);
        assert!(matches!(
            terminate(9_000),
            Err(Error::Conflict(_))
        ));
        // Another account has no claim on this pilot.
        assert!(matches!(
            db.prepare_character_termination(2, character, 500),
            Err(Error::NotFound)
        ));

        db.prepare_character_termination(1, character, 500)?;
        terminate(500)?;
        assert!(db.characters_for_selection(1)?.is_empty());
        assert!(db.character_name_exists("Biomass".into())?);
        assert!(matches!(
            terminate(600),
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
