//! Explicit new-character personal NPC standings. Global faction diplomacy is
//! immutable source data in the server, not a second personal-state authority.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id};
use crucysian_domain::ids;
use rusqlite::{OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

pub const NEW_STANDINGS_POLICY_VERSION: u64 = 1;
pub const CONCORD_OWNER_ID: u32 = 1_000_125;
pub const MAX_PERSONAL_STANDINGS: usize = 4096;

#[derive(Debug, Clone, Copy)]
pub struct StandingRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PersonalStanding {
    pub from_id: u32,
    pub standing: f64,
}
pub struct PersonalStandingsSnapshot {
    pub profile: CharacterStateSnapshot,
    pub initialized_filetime: u64,
    pub entries: Vec<PersonalStanding>,
}

/// What the factions hold against a pilot: every standing of theirs below zero, and the
/// pilot's Diplomacy, which softens them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EmpireStandings {
    pub diplomacy: u8,
    pub grudges: BTreeMap<u64, f64>,
}
/// Skill 3357 (`const.typeDiplomacy`, 01750): 4% of the way to 10 for each level.
const DIPLOMACY: i64 = 3357;
const DIPLOMACY_BONUS: f64 = 0.04;
impl EmpireStandings {
    /// The faction's standing toward the pilot where it counts; 0 without a grudge.
    pub fn toward(&self, faction: u64) -> f64 {
        self.grudges.get(&faction).map_or(0.0, |raw| raw + (10.0 - raw) * DIPLOMACY_BONUS * f64::from(self.diplomacy))
    }
}
pub(crate) fn empire_standings(tx: &Transaction<'_>, character: i64) -> Result<EmpireStandings> {
    let grudges = tx
        .prepare_cached("SELECT from_id,standing FROM character_npc_standings WHERE character_id=?1 AND from_id>=?2 AND from_id<?3 AND standing<0")?
        .query_map(params![character, ids::FACTIONS.start, ids::FACTIONS.end], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    // Most pilots have no grudge against them, and need no skill to soften it.
    let diplomacy = if grudges.is_empty() { 0 } else { super::player_corporations::skill_level(tx, character, DIPLOMACY)? };
    Ok(EmpireStandings { diplomacy: u8::try_from(diplomacy).unwrap_or(0), grudges })
}

/// Version10 migration. Existing characters deliberately receive no inferred
/// neutral initialization; the hook below belongs only to genuine creation.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE character_standings_initializations(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        initial_neutral INTEGER NOT NULL CHECK(initial_neutral=1),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0)
      );
      CREATE TABLE character_npc_standings(
        character_id INTEGER NOT NULL REFERENCES character_standings_initializations(character_id),
        from_id INTEGER NOT NULL CHECK(typeof(from_id)='integer' AND from_id>10000 AND from_id<90000000 AND from_id<>1000125),
        standing REAL NOT NULL CHECK(typeof(standing) IN ('real','integer') AND standing BETWEEN -10.0 AND 10.0),
        PRIMARY KEY(character_id,from_id)
      );
      CREATE TRIGGER standings_initialization_new_only BEFORE INSERT ON character_standings_initializations
       WHEN EXISTS(SELECT 1 FROM character_runtime WHERE character_id=NEW.character_id)
         OR NOT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s ON s.character_id=p.character_id
           WHERE p.character_id=NEW.character_id AND p.created_filetime=NEW.initialized_filetime
             AND s.initialized_filetime=NEW.initialized_filetime AND s.policy_version=1)
       BEGIN SELECT RAISE(ABORT,'standings require genuine new-character origin'); END;
      CREATE TRIGGER standings_initialization_no_replace BEFORE INSERT ON character_standings_initializations
       WHEN EXISTS(SELECT 1 FROM character_standings_initializations WHERE character_id=NEW.character_id)
       BEGIN SELECT RAISE(ABORT,'standings initialization cannot be replaced'); END;
      CREATE TRIGGER standings_initialization_no_update BEFORE UPDATE ON character_standings_initializations
       BEGIN SELECT RAISE(ABORT,'standings initialization is immutable'); END;
      CREATE TRIGGER standings_initialization_no_delete BEFORE DELETE ON character_standings_initializations
       BEGIN SELECT RAISE(ABORT,'standings initialization cannot be deleted'); END;
      CREATE TRIGGER personal_standing_no_replace BEFORE INSERT ON character_npc_standings
       WHEN EXISTS(SELECT 1 FROM character_npc_standings WHERE character_id=NEW.character_id AND from_id=NEW.from_id)
       BEGIN SELECT RAISE(ABORT,'personal standing cannot be replaced'); END;
      CREATE TRIGGER personal_standing_identity BEFORE UPDATE ON character_npc_standings
       WHEN NEW.character_id<>OLD.character_id OR NEW.from_id<>OLD.from_id
       BEGIN SELECT RAISE(ABORT,'personal standing identity is immutable'); END;
      CREATE TRIGGER personal_standing_capacity BEFORE INSERT ON character_npc_standings
       WHEN (SELECT count(*) FROM character_npc_standings WHERE character_id=NEW.character_id)>=4095
       BEGIN SELECT RAISE(ABORT,'personal standings capacity reached'); END;
    "#)?;
    for action in ["INSERT", "UPDATE", "DELETE"] {
        let row = if action == "INSERT" { "NEW" } else { "OLD" };
        tx.execute_batch(&format!(
            "CREATE TRIGGER personal_standing_{action} AFTER {action} ON character_npc_standings
             BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id={row}.character_id; END;"
        ))?;
    }
    Ok(())
}

pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid("invalid standings creation origin"));
    }
    tx.prepare_cached("INSERT INTO character_standings_initializations VALUES(?1,?2,1,?3)")?.execute(params![character, id(NEW_STANDINGS_POLICY_VERSION)?, created],
    )?;
    Ok(())
}

impl Storage {
    /// A bounded read on the existing writer. No settlement, alternate security
    /// counter or implicit legacy backfill occurs in this operation.
    pub fn character_standings_snapshot(
        &self,
        request: StandingRequest,
    ) -> Result<PersonalStandingsSnapshot> {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        id(request.expected_context_revision)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != request.expected_context_revision {
                return Err(Error::Conflict("standings selected context changed"));
            }
            let origin: Option<(i64,i64,i64,f64)> = tx.prepare_cached("SELECT i.policy_version,i.initialized_filetime,i.initial_neutral,s.rating
                 FROM character_standings_initializations i JOIN character_security s ON s.character_id=i.character_id
                 WHERE i.character_id=?1")?.query_row([character], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
            ).optional()?;
            let (policy, initialized, neutral, security) = origin.ok_or(Error::IncompleteCharacterProfile)?;
            let policy=u64::try_from(policy).map_err(|_|Error::Integrity("invalid standings policy value".into()))?;
            let initialized=u64::try_from(initialized).ok().filter(|v|*v>0)
                .ok_or(Error::Integrity("invalid standings initialization time".into()))?;
            if policy != NEW_STANDINGS_POLICY_VERSION || initialized != profile.created_filetime || neutral != 1 || !security.is_finite() {
                return Err(Error::Integrity("invalid initialized standings origin".into()));
            }
            let mut entries = {
                let mut query=tx.prepare_cached("SELECT from_id,standing FROM character_npc_standings WHERE character_id=?1 ORDER BY from_id LIMIT 4096")?;
                let rows=query.query_map([character],|r|Ok(PersonalStanding {from_id:r.get(0)?,standing:r.get(1)?}))?;
                rows.collect::<std::result::Result<Vec<_>,_>>()?
            };
            if entries.len() >= MAX_PERSONAL_STANDINGS || entries.iter().any(|e|
                !crucysian_domain::ids::is_npc(e.from_id) || e.from_id == CONCORD_OWNER_ID
                || !e.standing.is_finite() || !(-10.0..=10.0).contains(&e.standing)) {
                return Err(Error::Integrity("invalid personal NPC standings".into()));
            }
            // Even zero is an actual canonical security value, rather than an
            // invented absence or a separately stored CONCORD relationship.
            entries.push(PersonalStanding {from_id:CONCORD_OWNER_ID,standing:security});
            entries.sort_unstable_by_key(|e|e.from_id);
            tx.commit()?;
            Ok(PersonalStandingsSnapshot {profile,initialized_filetime:initialized,entries})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_origin_canonical_security_and_relations_are_owned_fenced_and_durable() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("standings.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        let made = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Standing Pilot",
            1,
        ))?;
        let request = StandingRequest {
            account_id: 1,
            character_id: made.character_id,
            expected_context_revision: 1,
        };
        let initial = db.character_standings_snapshot(request)?;
        assert_eq!(
            initial.entries,
            vec![PersonalStanding {
                from_id: CONCORD_OWNER_ID,
                standing: 0.0
            }]
        );
        assert_eq!(
            initial.initialized_filetime,
            initial.profile.created_filetime
        );
        let conn = rusqlite::Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.prepare_cached("UPDATE character_security SET rating=3.25 WHERE character_id=?1")?.execute([id(made.character_id)?],
        )?;
        conn.prepare_cached("INSERT INTO character_npc_standings VALUES(?1,500001,-2.5)")?.execute([id(made.character_id)?],
        )?;
        let after = db.character_standings_snapshot(request)?;
        assert_eq!(
            after.entries,
            vec![
                PersonalStanding {
                    from_id: 500001,
                    standing: -2.5
                },
                PersonalStanding {
                    from_id: CONCORD_OWNER_ID,
                    standing: 3.25
                }
            ]
        );
        assert!(after.profile.data_revision > initial.profile.data_revision);
        assert!(
            db.character_standings_snapshot(StandingRequest {
                account_id: 2,
                ..request
            })
            .is_err()
        );
        assert!(
            db.character_standings_snapshot(StandingRequest {
                expected_context_revision: 2,
                ..request
            })
            .is_err()
        );
        assert!(
            conn.prepare_cached("INSERT INTO character_npc_standings VALUES(?1,1000125,1.0)")?.execute([id(made.character_id)?]
            )
            .is_err()
        );
        let (_, guard) = db.reserve_character_publication(1, made.character_id)?;
        // Fences live in the writer: every mutation runs there.
        let character = id(made.character_id)?;
        for sql in [
            "UPDATE character_npc_standings SET standing=-3 WHERE character_id=?1",
            "UPDATE character_security SET rating=4 WHERE character_id=?1",
        ] {
            assert!(db.call(move |conn| Ok(conn.execute(sql, [character]).is_err()))?);
        }
        drop(guard);
        drop(conn);
        assert_eq!(
            db.character_standings_snapshot(request)?.entries,
            after.entries
        );
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        assert_eq!(
            reopened.character_standings_snapshot(request)?.entries,
            after.entries
        );
        // Deliberate corruption fixture proves absence is an error, never an
        // empty historical read. Production cannot delete this origin receipt.
        let conn = rusqlite::Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.execute_batch("DROP TRIGGER standings_initialization_no_delete;")?;
        conn.prepare_cached("DELETE FROM character_npc_standings WHERE character_id=?1")?.execute([id(made.character_id)?],
        )?;
        conn.prepare_cached("DELETE FROM character_standings_initializations WHERE character_id=?1")?.execute([id(made.character_id)?],
        )?;
        assert!(matches!(
            reopened.character_standings_snapshot(request),
            Err(Error::IncompleteCharacterProfile)
        ));
        drop(conn);
        reopened.shutdown()?;
        Ok(())
    }
}
