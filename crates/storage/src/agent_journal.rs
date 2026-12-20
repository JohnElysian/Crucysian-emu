//! Sealed new-character mission and research journal authority.
//!
//! The sealed creation record proves the starting state. Assignments are
//! journal children with independent state transitions and expiry.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, params};

pub const NEW_AGENT_JOURNAL_POLICY_VERSION: u64 = 1;
#[derive(Debug, Clone, Copy)]
pub struct AgentJournalRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentJournalContents {
    InitializedEmpty,
    Missions(Vec<super::missions::Mission>),
}
pub struct AgentJournalSnapshot {
    pub profile: CharacterStateSnapshot,
    pub initialized_filetime: u64,
    pub contents: AgentJournalContents,
}

/// Schema-11 migration: do not manufacture journal facts for existing rows.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE character_agent_journal_initializations(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        missions_initialized_empty INTEGER NOT NULL CHECK(missions_initialized_empty=1),
        research_initialized_empty INTEGER NOT NULL CHECK(research_initialized_empty=1),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0)
      );
      CREATE TRIGGER agent_journal_initialization_new_only BEFORE INSERT ON character_agent_journal_initializations
      WHEN EXISTS(SELECT 1 FROM character_runtime WHERE character_id=NEW.character_id)
        OR NOT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s ON s.character_id=p.character_id
            WHERE p.character_id=NEW.character_id AND p.created_filetime=NEW.initialized_filetime
              AND s.initialized_filetime=NEW.initialized_filetime AND s.policy_version=1)
      BEGIN SELECT RAISE(ABORT,'agent journal requires genuine new-character origin'); END;
      CREATE TRIGGER agent_journal_initialization_no_replace BEFORE INSERT ON character_agent_journal_initializations
      WHEN EXISTS(SELECT 1 FROM character_agent_journal_initializations WHERE character_id=NEW.character_id)
      BEGIN SELECT RAISE(ABORT,'agent journal initialization cannot be replaced'); END;
      CREATE TRIGGER agent_journal_initialization_no_update BEFORE UPDATE ON character_agent_journal_initializations
      BEGIN SELECT RAISE(ABORT,'agent journal state transitions unsupported'); END;
      CREATE TRIGGER agent_journal_initialization_no_delete BEFORE DELETE ON character_agent_journal_initializations
      BEGIN SELECT RAISE(ABORT,'agent journal initialization cannot be deleted'); END;
    "#)?;
    Ok(())
}
/// Creation-only: invoked after service initialization and before runtime insertion.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid("invalid agent journal creation origin"));
    }
    tx.prepare_cached("INSERT INTO character_agent_journal_initializations VALUES(?1,?2,1,1,?3)")?.execute(params![character, id(NEW_AGENT_JOURNAL_POLICY_VERSION)?, created],
    )?;
    Ok(())
}
pub(crate) fn origin(tx:&Transaction<'_>, character:i64, profile:&CharacterStateSnapshot)->Result<u64>{
    let row:Option<(i64,i64,i64,i64)>=tx.prepare_cached("SELECT policy_version,missions_initialized_empty,research_initialized_empty,initialized_filetime FROM character_agent_journal_initializations WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (policy,missions,research,created)=row.ok_or(Error::IncompleteCharacterProfile)?;
    if policy!=NEW_AGENT_JOURNAL_POLICY_VERSION as i64||missions!=1||research!=1||created<=0||created as u64!=profile.created_filetime{return Err(Error::Integrity("invalid agent journal initialization".into()));}
    Ok(created as u64)
}

impl Storage {
    pub fn agent_journal_snapshot(
        &self,
        request: AgentJournalRequest,
    ) -> Result<AgentJournalSnapshot> {
        let (account, character, context) = (
            id(request.account_id)?,
            id(request.character_id)?,
            id(request.expected_context_revision)?,
        );
        self.read(move |conn|{
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64||profile.delete_prepare_time.is_some_and(|v|v>0){return Err(Error::Conflict("agent journal selected context changed"));}
            let initialized_filetime=origin(&tx,character,&profile)?;
            let now=crucysian_domain::clock::filetime_now().map_err(|_|Error::Invalid("invalid journal clock"))?;
            let open=super::missions::active(&tx,character,id(now)?)?;
            let contents=if open.is_empty(){AgentJournalContents::InitializedEmpty}else{AgentJournalContents::Missions(open)};
            tx.commit()?;
            Ok(AgentJournalSnapshot{profile,initialized_filetime,contents})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn initialized_empty_is_owned_immutable_and_never_inferred_for_legacy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agent-journal.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Journal Pilot", 1))?;
        let request = AgentJournalRequest {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: 1,
        };
        let view = db.agent_journal_snapshot(request)?;
        assert_eq!(view.contents, AgentJournalContents::InitializedEmpty);
        assert_eq!(view.initialized_filetime, view.profile.created_filetime);
        assert!(
            db.agent_journal_snapshot(AgentJournalRequest {
                account_id: 2,
                ..request
            })
            .is_err()
        );
        assert!(
            db.agent_journal_snapshot(AgentJournalRequest {
                expected_context_revision: 2,
                ..request
            })
            .is_err()
        );
        let conn = rusqlite::Connection::open(&path)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let character = created.character_id as i64;
        assert!(conn.prepare_cached("UPDATE character_agent_journal_initializations SET missions_initialized_empty=0 WHERE character_id=?1")?.execute([character]).is_err());
        assert!(
            conn.prepare_cached("DELETE FROM character_agent_journal_initializations WHERE character_id=?1")?.execute([character]
            )
            .is_err()
        );
        assert!(
            conn.prepare_cached("INSERT OR REPLACE INTO character_agent_journal_initializations VALUES(?1,1,1,1,1)")?.execute([character]
            )
            .is_err()
        );
        conn.execute_batch("DROP TRIGGER agent_journal_initialization_no_delete")?;
        conn.prepare_cached("DELETE FROM character_agent_journal_initializations WHERE character_id=?1")?.execute([character],
        )?;
        assert!(matches!(
            db.agent_journal_snapshot(request),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.shutdown()?;
        Ok(())
    }
}
