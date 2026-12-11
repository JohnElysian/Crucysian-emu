//! Decoration ownership and recipient visibility. Issuance remains sealed until
//! corporation wallet, role and fee authority are available.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub struct MedalSnapshot {
    pub profile: CharacterStateSnapshot,
    pub target_profile: CharacterStateSnapshot,
    pub awards: Vec<MedalAward>,
    pub graphics: Vec<MedalGraphic>,
}
pub struct MedalAward {
    pub award_id: i64,
    pub medal_id: i64,
    pub status: i64,
    pub issued_filetime: i64,
    pub issuer_id: i64,
    pub reason: String,
    pub title: String,
    pub description: String,
    pub created_filetime: i64,
}
pub struct MedalGraphic {
    pub medal_id: i64,
    pub part: i64,
    pub layer: i64,
    pub graphic: String,
    pub color: i64,
}

fn checked_origin(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    revision: i64,
) -> Result<CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(tx, account, character)?;
    if profile.context_revision != revision as u64
        || profile.delete_prepare_time.is_some_and(|n| n > 0)
    {
        return Err(Error::Conflict("medal selection changed"));
    }
    validate_origin(tx, &profile)?;
    Ok(profile)
}

fn validate_origin(tx: &Transaction<'_>, profile: &CharacterStateSnapshot) -> Result<()> {
    let character = id(profile.character_id)?;
    let origin: Option<(i64, i64, i64, i64)> = tx.prepare_cached("SELECT created_filetime,initialized_filetime,origin_kind,policy_version FROM character_medal_origins WHERE character_id=?1")?.query_row([character], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?;
    let (created, initialized, kind, policy) = origin.ok_or(Error::IncompleteCharacterProfile)?;
    if created != id(profile.created_filetime)?
        || initialized < created
        || !matches!(kind, 1 | 2)
        || policy != 1
        || (kind == 1 && initialized != created)
    {
        return Err(Error::Integrity("invalid medal origin".into()));
    }
    Ok(())
}

/// Called only by the shared schema-21 transaction.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_medal_origins(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        created_filetime INTEGER NOT NULL CHECK(created_filetime>0),
        initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>=created_filetime),
        origin_kind INTEGER NOT NULL CHECK(origin_kind IN(1,2)),
        policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE medal_definitions(
        medal_id INTEGER PRIMARY KEY CHECK(medal_id>0),
        corporation_id INTEGER NOT NULL CHECK(corporation_id>0),
        title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 1000),
        description TEXT NOT NULL CHECK(length(description) BETWEEN 1 AND 4000),
        created_filetime INTEGER NOT NULL CHECK(created_filetime>0), creator_id INTEGER);
      CREATE TABLE medal_graphics(
        medal_id INTEGER NOT NULL REFERENCES medal_definitions(medal_id),
        part INTEGER NOT NULL CHECK(part IN(1,2)),
        layer INTEGER NOT NULL CHECK(layer BETWEEN 0 AND 31),
        graphic TEXT NOT NULL CHECK(length(graphic) BETWEEN 3 AND 200),
        color INTEGER NOT NULL,
        PRIMARY KEY(medal_id,part,layer));
      CREATE TABLE character_medal_awards(
        award_id INTEGER PRIMARY KEY CHECK(award_id>0),
        character_id INTEGER NOT NULL REFERENCES character_medal_origins(character_id),
        medal_id INTEGER NOT NULL REFERENCES medal_definitions(medal_id),
        issued_filetime INTEGER NOT NULL CHECK(issued_filetime>0),
        issuer_id INTEGER NOT NULL CHECK(issuer_id>0),
        reason TEXT NOT NULL CHECK(length(reason)<=1000),
        status INTEGER NOT NULL CHECK(status IN(1,2,3)));
      CREATE TRIGGER medal_origin_no_replace BEFORE INSERT ON character_medal_origins
        WHEN EXISTS(SELECT 1 FROM character_medal_origins WHERE character_id=NEW.character_id)
        BEGIN SELECT RAISE(ABORT,'medal origin cannot be replaced'); END;
      CREATE TRIGGER medal_origin_no_update BEFORE UPDATE ON character_medal_origins
        BEGIN SELECT RAISE(ABORT,'medal origin is immutable'); END;
      CREATE TRIGGER medal_origin_no_delete BEFORE DELETE ON character_medal_origins
        BEGIN SELECT RAISE(ABORT,'medal origin is immutable'); END;
      CREATE TRIGGER medal_definitions_no_update BEFORE UPDATE ON medal_definitions
        BEGIN SELECT RAISE(ABORT,'medal definitions are immutable'); END;
      CREATE TRIGGER medal_definitions_no_delete BEFORE DELETE ON medal_definitions
        BEGIN SELECT RAISE(ABORT,'medal definitions are immutable'); END;
      CREATE TRIGGER medal_graphics_no_update BEFORE UPDATE ON medal_graphics
        BEGIN SELECT RAISE(ABORT,'medal graphics are immutable'); END;
      CREATE TRIGGER medal_graphics_no_delete BEFORE DELETE ON medal_graphics
        BEGIN SELECT RAISE(ABORT,'medal graphics are immutable'); END;
      CREATE TRIGGER medal_awards_only_status BEFORE UPDATE ON character_medal_awards
        WHEN NEW.award_id<>OLD.award_id OR NEW.character_id<>OLD.character_id OR NEW.medal_id<>OLD.medal_id
          OR NEW.issued_filetime<>OLD.issued_filetime OR NEW.issuer_id<>OLD.issuer_id OR NEW.reason<>OLD.reason
        BEGIN SELECT RAISE(ABORT,'medal award identity is immutable'); END;
      CREATE TRIGGER medal_awards_no_delete BEFORE DELETE ON character_medal_awards
        BEGIN SELECT RAISE(ABORT,'use medal visibility status'); END;
      CREATE TRIGGER medal_awards_revision AFTER UPDATE OF status ON character_medal_awards
        WHEN OLD.status<>NEW.status
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;",
    )?;
    Ok(())
}

/// Called only within the genuine character-creation transaction.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid("medal creation identity/time"));
    }
    let origin: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s USING(character_id)
        WHERE p.character_id=?1 AND p.created_filetime=?2 AND s.initialized_filetime=?2 AND s.policy_version=1
        AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.character_id=?1))")?.query_row(params![character,created], |r|r.get(0))?;
    if !origin {
        return Err(Error::Invalid("medal origin is not genuine creation"));
    }
    tx.prepare_cached("INSERT INTO character_medal_origins VALUES(?1,?2,?2,1,1)")?.execute(params![character, created],
    )?;
    Ok(())
}

impl Storage {
    /// Explicit opt-in recovery for the audited local universe where the prior
    /// implementation had no medal issuance/import path. Never import legacy facts.
    pub fn initialize_medal_origins(&self) -> Result<usize> {
        let now = id(crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("medal origin clock"))?)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "medal_origins")?;
            universe::require_empty_new_universe(&tx)?;
            let missing: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN character_medal_origins i ON i.character_id=c.id WHERE i.character_id IS NULL)")?.query_row([covered_through], |r| r.get(0),
            )?;
            if !missing { crate::startup_coverage::cover_characters(&tx, "medal_origins")?; tx.commit()?; return Ok(0); }
            let awards: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_medal_awards)")?.query_row([], |r|r.get(0))?;
            if awards { return Err(Error::Conflict("medal origin recovery found awards")); }
            let invalid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?2) c
                LEFT JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id
                LEFT JOIN character_profiles p ON p.character_id=c.id
                LEFT JOIN character_service_initializations s ON s.character_id=c.id
                WHERE cr.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL
                  OR cr.ship_item_id<>p.ship_item_id OR cr.name<>c.name COLLATE NOCASE
                  OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1 OR p.created_filetime>?1)")?.query_row(rusqlite::params![now, covered_through], |r|r.get(0))?;
            if invalid { return Err(Error::Conflict("unexplained medal origin")); }
            let count = tx.prepare_cached("INSERT INTO character_medal_origins
                SELECT p.character_id,p.created_filetime,?1,2,1 FROM (SELECT * FROM character_profiles WHERE character_id>?2) p
                WHERE NOT EXISTS(SELECT 1 FROM character_medal_origins i WHERE i.character_id=p.character_id)")?.execute(rusqlite::params![now, covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "medal_origins")?; tx.commit()?; Ok(count)
        })
    }

    /// Snapshot actual awards and graphics under the selected context.
    pub fn medal_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        requested_character: u64,
    ) -> Result<MedalSnapshot> {
        let (account, character, revision, target) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(requested_character)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = checked_origin(&tx, account, character, revision)?;
            let public = target != character;
            let target_profile = if public {
                let target_account: i64 = tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([target],
                    |r| r.get(0),
                ).optional()?.ok_or(Error::NotFound)?;
                let target_profile =
                    characters::detail_snapshot_in_transaction(&tx, target_account, target)?;
                validate_origin(&tx, &target_profile)?;
                target_profile
            } else {
                profile.clone()
            };
            if target_profile.delete_prepare_time.is_some_and(|time| time > 0) {
                return Err(Error::NotFound);
            }
            let mut awards = Vec::new();
            {
                let mut stmt = tx.prepare_cached("SELECT a.award_id,a.medal_id,a.status,a.issued_filetime,a.issuer_id,a.reason,d.title,d.description,d.created_filetime
                     FROM character_medal_awards a JOIN medal_definitions d USING(medal_id)
                     WHERE a.character_id=?1 AND (?2=0 OR a.status=3)
                     ORDER BY a.award_id LIMIT 4097")?;
                let mut rows = stmt.query(params![target, public])?;
                while let Some(r) = rows.next()? {
                    if awards.len() == 4096 {
                        return Err(Error::Invalid("too many medals"));
                    }
                    let award = MedalAward {
                        award_id: r.get(0)?, medal_id: r.get(1)?, status: r.get(2)?,
                        issued_filetime: r.get(3)?, issuer_id: r.get(4)?, reason: r.get(5)?,
                        title: r.get(6)?, description: r.get(7)?, created_filetime: r.get(8)?,
                    };
                    if award.award_id <= 0 || award.medal_id <= 0
                        || !matches!(award.status, 1..=3) || award.issued_filetime <= 0
                        || award.issuer_id <= 0 || award.created_filetime <= 0
                    {
                        return Err(Error::Integrity("invalid medal award".into()));
                    }
                    awards.push(award);
                }
            }
            let mut graphics = Vec::new();
            {
                let mut stmt = tx.prepare_cached("SELECT DISTINCT g.medal_id,g.part,g.layer,g.graphic,g.color
                     FROM medal_graphics g JOIN character_medal_awards a USING(medal_id)
                     WHERE a.character_id=?1 AND (?2=0 OR a.status=3)
                     ORDER BY g.medal_id,g.part,g.layer LIMIT 8193")?;
                let mut rows = stmt.query(params![target, public])?;
                while let Some(r) = rows.next()? {
                    if graphics.len() == 8192 {
                        return Err(Error::Invalid("too many medal graphics"));
                    }
                    let graphic = MedalGraphic {
                        medal_id: r.get(0)?, part: r.get(1)?, layer: r.get(2)?,
                        graphic: r.get(3)?, color: r.get(4)?,
                    };
                    if graphic.medal_id <= 0 || !matches!(graphic.part, 1 | 2)
                        || !(0..=31).contains(&graphic.layer)
                        || graphic.graphic.split('.').count() != 2
                    {
                        return Err(Error::Integrity("invalid medal graphic".into()));
                    }
                    graphics.push(graphic);
                }
            }
            let present_parts = graphics
                .iter()
                .map(|g| (g.medal_id, g.part))
                .collect::<std::collections::BTreeSet<_>>();
            for award in &awards {
                for part in [1, 2] {
                    if !present_parts.contains(&(award.medal_id, part)) {
                        return Err(Error::Integrity("incomplete medal graphics".into()));
                    }
                }
            }
            tx.commit()?;
            Ok(MedalSnapshot { profile, target_profile, awards, graphics })
        })
    }

    /// Atomically apply the recipient's requested status changes to owned awards.
    pub fn set_medal_status<P, F>(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        changes: Vec<(u64, u8)>,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce() -> Result<P> + Send + 'static,
    {
        if changes.is_empty()
            || changes.len() > 4096
            || changes
                .iter()
                .any(|(medal, status)| *medal == 0 || !matches!(*status, 1..=3))
        {
            return Err(Error::Invalid("invalid medal status changes"));
        }
        let mut seen = std::collections::BTreeSet::new();
        if changes.iter().any(|(medal, _)| !seen.insert(*medal)) {
            return Err(Error::Invalid("duplicate medal status"));
        }
        let (account, character, revision) =
            (id(account_id)?, id(character_id)?, id(context_revision)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            checked_origin(&tx, account, character, revision)?;
            for (medal, status) in changes {
                let medal = id(medal)?;
                let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_medal_awards WHERE character_id=?1 AND medal_id=?2 AND status<>1)")?.query_row(params![character, medal], |r| r.get(0),
                )?;
                if !exists { return Err(Error::NotFound); }
                tx.prepare_cached("UPDATE character_medal_awards SET status=?3 WHERE character_id=?1 AND medal_id=?2 AND status<>1")?.execute(params![character, medal, status],
                )?;
            }
            let publication = prepare()?;
            tx.commit()?;
            Ok(publication)
        })
    }
}
