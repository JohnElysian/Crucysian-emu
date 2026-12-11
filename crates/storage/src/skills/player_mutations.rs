//! Free skill points are spent against real skill progress and the shared Dogma outbox.
use super::*;

pub(crate) fn migrate_player_mutations(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE skill_free_point_events(event_id INTEGER PRIMARY KEY REFERENCES skill_events(event_id) ON DELETE CASCADE,remaining INTEGER NOT NULL CHECK(typeof(remaining)='integer' AND remaining>=0)); CREATE TRIGGER free_point_event_no_update BEFORE UPDATE ON skill_free_point_events BEGIN SELECT RAISE(ABORT,'free point event immutable'); END;
      CREATE TABLE dogma_inventory_transfers(event_id INTEGER NOT NULL REFERENCES dogma_transition_outbox(event_id),item_id INTEGER NOT NULL REFERENCES items(id),kind INTEGER NOT NULL CHECK(kind IN(1,2,3,4,5,6)),old_location INTEGER NOT NULL CHECK(old_location>0),old_flag INTEGER NOT NULL CHECK((kind IN(1,2,5) AND old_flag IN(4,5)) OR (kind=3 AND old_flag=89) OR (kind=4 AND old_flag=4) OR (kind=6 AND old_flag=88)),old_quantity INTEGER NOT NULL CHECK(old_quantity BETWEEN 1 AND 2147483647),remainder_id INTEGER REFERENCES items(id),PRIMARY KEY(event_id,item_id),CHECK((old_quantity=1 AND remainder_id IS NULL) OR (kind IN(1,2,4,5) AND old_quantity>1 AND remainder_id IS NOT NULL)));
      CREATE TRIGGER dogma_inventory_transfer_no_update BEFORE UPDATE ON dogma_inventory_transfers BEGIN SELECT RAISE(ABORT,'dogma inventory history immutable'); END;
      CREATE TRIGGER dogma_inventory_transfer_no_delete BEFORE DELETE ON dogma_inventory_transfers BEGIN SELECT RAISE(ABORT,'dogma inventory history immutable'); END;
      CREATE TRIGGER dogma_inventory_transfer_no_replace BEFORE INSERT ON dogma_inventory_transfers WHEN EXISTS(SELECT 1 FROM dogma_inventory_transfers WHERE event_id=NEW.event_id AND item_id=NEW.item_id) BEGIN SELECT RAISE(ABORT,'dogma inventory transfer already recorded'); END;")?;
    Ok(())
}
impl Storage {
    pub fn apply_free_skill_points(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        type_id: u32,
        points: u64,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        if points == 0 || points > crucysian_domain::skills::MAX_EXACT_SP {
            return Err(Error::Invalid("invalid free skill-point amount"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed = start_transition(&tx, request, &rules, evaluator.clone())?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let at = settle(
                &tx,
                id(request.account_id)?,
                character,
                &rules,
                now,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            if active(&tx, character)?.is_some() {
                return Err(Error::Conflict("free points while training"));
            }
            if queue(&tx, character)?
                .iter()
                .any(|entry| entry.type_id == type_id)
            {
                return Err(Error::Conflict("free points on queued skill"));
            }
            let before = progress(&tx, character, &rules)?;
            let skill = before
                .iter()
                .find(|s| s.type_id == type_id)
                .ok_or(Error::Conflict("free points skill not injected"))?;
            let maximum = rules.threshold(type_id, 5).map_err(invalid)? as f64;
            let free: u64 = tx.prepare_cached("SELECT free_sp FROM character_skill_state WHERE character_id=?1")?.query_row([character],
                |r| sql_u64(r, 0),
            )?;
            if points > free {
                return Err(Error::Conflict("insufficient free points"));
            }
            let updated = skill.skill_points + points as f64;
            if updated > maximum
                || !updated.is_finite()
                || updated - skill.skill_points != points as f64
            {
                return Err(Error::Invalid(
                    "free skill points exceed maximum or precision",
                ));
            }
            let level = rules.level(type_id, updated).map_err(invalid)?;
            tx.prepare_cached("UPDATE skill_progress SET sp=?2 WHERE item_id=?1")?.execute(params![id(skill.item_id)?, updated],
            )?;
            tx.prepare_cached("UPDATE character_skill_state SET free_sp=?2 WHERE character_id=?1")?.execute(params![character, id_or_zero(free - points)?],
            )?;
            record(
                &tx,
                character,
                EventRecord {
                    item: skill.item_id,
                    type_id,
                    level,
                    at,
                    kind: SkillEventKind::Granted,
                    history_code: 307,
                    delivered: false,
                    silent: false,
                },
            )?;
            let event: i64 = tx.prepare_cached("SELECT max(event_id) FROM skill_events WHERE character_id=?1")?.query_row([character],
                |r| r.get(0),
            )?;
            tx.prepare_cached("INSERT INTO skill_free_point_events VALUES(?1,?2)")?.execute(params![event, id_or_zero(free - points)?],
            )?;
            touch(&tx, character, at)?;
            let snapshot = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx, request, seed, snapshot.clone())?;
            tx.commit()?;
            Ok(snapshot)
        })
    }
}
fn id_or_zero(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid("free skill point balance overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn free_points_update_skill_and_durable_actual_balance() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("free-points.sqlite"))?;
        let creation = command(1, "Free Point Pilot", 96);
        let rules = Arc::clone(creation.starter_skills.rules());
        let character = db.create_character_transaction(creation)?.character_id;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_skill_state SET free_sp=1000 WHERE character_id=?1")?.execute([id(character)?],
            )?;
            Ok(())
        })?;
        let request = SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: 100,
            at_sim_time: 100,
            expected_context_revision: Some(1),
        };
        let before = db.current_skills_snapshot(request, Arc::clone(&rules))?;
        let original = before
            .skills
            .iter()
            .find(|s| s.type_id == 3300)
            .unwrap()
            .skill_points;
        let after =
            db.apply_free_skill_points(request, before.revision, 3300, 200, Arc::clone(&rules))?;
        assert_eq!(after.free_skill_points, 800);
        assert_eq!(
            after
                .skills
                .iter()
                .find(|s| s.type_id == 3300)
                .unwrap()
                .skill_points,
            original + 200.0
        );
        let events = db.pending_skill_events(1, character, 10)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].history_code, 307);
        assert_eq!(events[0].free_points_remaining, Some(800));
        assert!(
            db.apply_free_skill_points(request, after.revision, 3300, 801, Arc::clone(&rules))
                .is_err()
        );
        let history = db.skill_history(request, Arc::clone(&rules))?;
        assert!(
            history
                .iter()
                .any(|e| e.event_type_id == 307 && e.absolute_points == original + 200.0)
        );
        db.shutdown()?;
        Ok(())
    }
}
