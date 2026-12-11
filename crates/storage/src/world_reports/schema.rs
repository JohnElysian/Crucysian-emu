use super::*;
pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE INDEX character_bounties_ranking ON character_bounties(minor_units DESC,character_id) WHERE minor_units>0;
      CREATE TABLE world_report_operations(operation_id BLOB PRIMARY KEY CHECK(length(operation_id)=16),kind TEXT NOT NULL CHECK(kind IN('sov','incursion','epic_arc')),payload_sha256 BLOB NOT NULL CHECK(length(payload_sha256)=32),applied_revision INTEGER NOT NULL CHECK(applied_revision>0));
      CREATE TABLE world_sovereignty_state(system_id INTEGER PRIMARY KEY CHECK(system_id BETWEEN 1 AND 2147483647),owner_id INTEGER CHECK(owner_id IS NULL OR owner_id BETWEEN 1 AND 2147483647),revision INTEGER NOT NULL CHECK(revision>0),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0));
      CREATE TABLE world_sovereignty_events(operation_id BLOB PRIMARY KEY REFERENCES world_report_operations(operation_id),system_id INTEGER NOT NULL REFERENCES world_sovereignty_state(system_id),old_owner_id INTEGER CHECK(old_owner_id IS NULL OR old_owner_id BETWEEN 1 AND 2147483647),new_owner_id INTEGER CHECK(new_owner_id IS NULL OR new_owner_id BETWEEN 1 AND 2147483647),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),revision INTEGER NOT NULL CHECK(revision>0));
      CREATE INDEX world_sovereignty_report ON world_sovereignty_events(effective_filetime DESC,operation_id);
      CREATE TABLE world_incursions(incursion_id INTEGER PRIMARY KEY CHECK(incursion_id>0),staging_system_id INTEGER NOT NULL CHECK(staging_system_id BETWEEN 1 AND 2147483647),influence REAL NOT NULL CHECK(influence BETWEEN 0.0 AND 1.0),started_filetime INTEGER NOT NULL CHECK(started_filetime>0),ended_filetime INTEGER CHECK(ended_filetime IS NULL OR ended_filetime>=started_filetime),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>=started_filetime),revision INTEGER NOT NULL CHECK(revision>0));
      CREATE TABLE world_incursion_events(operation_id BLOB PRIMARY KEY REFERENCES world_report_operations(operation_id),incursion_id INTEGER NOT NULL REFERENCES world_incursions(incursion_id),event_kind INTEGER NOT NULL CHECK(event_kind IN(1,2,3)),influence REAL NOT NULL CHECK(influence BETWEEN 0.0 AND 1.0),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),revision INTEGER NOT NULL CHECK(revision>0));
      CREATE INDEX world_incursion_report ON world_incursions(ended_filetime,started_filetime DESC,incursion_id);
      CREATE TABLE character_epic_arc_runs(run_id BLOB PRIMARY KEY CHECK(length(run_id)=16),character_id INTEGER NOT NULL REFERENCES character_agent_journal_initializations(character_id),epic_arc_id INTEGER NOT NULL CHECK(epic_arc_id>0),starting_agent_id INTEGER NOT NULL CHECK(starting_agent_id>0),started_filetime INTEGER NOT NULL CHECK(started_filetime>0),completed_filetime INTEGER CHECK(completed_filetime IS NULL OR completed_filetime>=started_filetime),revision INTEGER NOT NULL CHECK(revision>0),rules_sha256 BLOB NOT NULL CHECK(length(rules_sha256)=32));
      CREATE UNIQUE INDEX epic_arc_one_active_run ON character_epic_arc_runs(character_id,epic_arc_id) WHERE completed_filetime IS NULL;
      CREATE INDEX epic_arc_completion_report ON character_epic_arc_runs(completed_filetime DESC,run_id) WHERE completed_filetime IS NOT NULL;
      CREATE TABLE character_epic_arc_events(operation_id BLOB PRIMARY KEY REFERENCES world_report_operations(operation_id),run_id BLOB NOT NULL REFERENCES character_epic_arc_runs(run_id),event_kind INTEGER NOT NULL CHECK(event_kind IN(1,2)),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),revision INTEGER NOT NULL CHECK(revision>0));
      CREATE TRIGGER epic_arc_run_identity_immutable BEFORE UPDATE ON character_epic_arc_runs WHEN NEW.run_id<>OLD.run_id OR NEW.character_id<>OLD.character_id OR NEW.epic_arc_id<>OLD.epic_arc_id OR NEW.starting_agent_id<>OLD.starting_agent_id OR NEW.started_filetime<>OLD.started_filetime OR NEW.rules_sha256<>OLD.rules_sha256 BEGIN SELECT RAISE(ABORT,'epic arc run identity immutable'); END;
      CREATE TRIGGER epic_arc_run_insert_revision AFTER INSERT ON character_epic_arc_runs BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER epic_arc_run_update_revision AFTER UPDATE ON character_epic_arc_runs BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
    "#)?;
    // Persisted event facts and replay receipts are append-only. Authority-state
    // rows have no public SQL path; typed commands enforce CAS and time order.
    for table in [
        "world_report_operations",
        "world_sovereignty_events",
        "world_incursion_events",
        "character_epic_arc_events",
    ] {
        tx.execute_batch(&format!("CREATE TRIGGER {table}_no_update BEFORE UPDATE ON {table} BEGIN SELECT RAISE(ABORT,'world report event is immutable'); END; CREATE TRIGGER {table}_no_delete BEFORE DELETE ON {table} BEGIN SELECT RAISE(ABORT,'world report event is immutable'); END;"))?;
    }
    Ok(())
}
