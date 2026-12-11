//! Period warzone eligibility and explicit local-world occupation authority.
//! Initial occupation is a reviewed new-world policy, never a TQ capture.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const WARZONE_POLICY_V1: u32 = 1;
pub const WARZONE_SYSTEMS: usize = 171;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarzoneSeed {
    pub solar_system_id: u32,
    pub combat_zone_id: u32,
    pub original_faction_id: u32,
}
#[derive(Clone)]
pub struct WarzoneCatalog {
    pub catalog_sha256: [u8; 32],
    pub source_generation: u64,
    pub source_manifest_sha256: [u8; 32],
    pub systems: Vec<WarzoneSeed>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarzoneState {
    pub seed: WarzoneSeed,
    pub occupier_faction_id: u32,
    pub revision: u64,
    pub effective_filetime: u64,
}
pub struct WarzoneSnapshot {
    pub systems: Vec<WarzoneState>,
}
pub struct OccupationCommand {
    pub operation: String,
    pub catalog_sha256: [u8; 32],
    pub solar_system_id: u32,
    pub expected_revision: u64,
    pub occupier_faction_id: u32,
    pub effective_filetime: u64,
}
pub struct OccupationResult {
    pub state: WarzoneState,
    pub replayed: bool,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
        CREATE TABLE faction_warfare_initialization(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES universe_initialization(singleton),
            policy_version INTEGER NOT NULL CHECK(policy_version=1),
            catalog_sha256 BLOB NOT NULL CHECK(length(catalog_sha256)=32),
            source_generation INTEGER NOT NULL CHECK(source_generation>0),
            source_manifest_sha256 BLOB NOT NULL CHECK(length(source_manifest_sha256)=32),
            initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>0)
        );
        CREATE TABLE faction_warfare_catalog(
            solar_system_id INTEGER PRIMARY KEY CHECK(solar_system_id BETWEEN 30000000 AND 30999999),
            combat_zone_id INTEGER NOT NULL CHECK(combat_zone_id IN(3,4,5,6)),
            original_faction_id INTEGER NOT NULL CHECK(original_faction_id IN(500001,500002,500003,500004))
        );
        CREATE TABLE faction_warfare_occupations(
            solar_system_id INTEGER PRIMARY KEY REFERENCES faction_warfare_catalog(solar_system_id),
            occupier_faction_id INTEGER NOT NULL CHECK(occupier_faction_id IN(500001,500002,500003,500004)),
            revision INTEGER NOT NULL CHECK(revision>0),
            effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0)
        );
        CREATE TABLE faction_warfare_receipts(
            operation TEXT PRIMARY KEY CHECK(length(operation) BETWEEN 1 AND 128),
            fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32),
            solar_system_id INTEGER NOT NULL REFERENCES faction_warfare_catalog(solar_system_id),
            expected_revision INTEGER NOT NULL CHECK(expected_revision>0),
            occupier_faction_id INTEGER NOT NULL CHECK(occupier_faction_id IN(500001,500002,500003,500004)),
            result_revision INTEGER NOT NULL CHECK(result_revision=expected_revision+1),
            effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0)
        );
        CREATE TRIGGER faction_warfare_marker_no_replace BEFORE INSERT ON faction_warfare_initialization
        WHEN EXISTS(SELECT 1 FROM faction_warfare_initialization)
        BEGIN SELECT RAISE(ABORT,'warzone initialization cannot be replaced'); END;
        CREATE TRIGGER faction_warfare_marker_no_update BEFORE UPDATE ON faction_warfare_initialization
        BEGIN SELECT RAISE(ABORT,'warzone initialization is immutable'); END;
        CREATE TRIGGER faction_warfare_marker_no_delete BEFORE DELETE ON faction_warfare_initialization
        BEGIN SELECT RAISE(ABORT,'warzone initialization is immutable'); END;
        CREATE TRIGGER faction_warfare_catalog_no_insert BEFORE INSERT ON faction_warfare_catalog
        WHEN EXISTS(SELECT 1 FROM faction_warfare_initialization)
        BEGIN SELECT RAISE(ABORT,'warzone eligibility is immutable'); END;
        CREATE TRIGGER faction_warfare_catalog_no_update BEFORE UPDATE ON faction_warfare_catalog
        BEGIN SELECT RAISE(ABORT,'warzone eligibility is immutable'); END;
        CREATE TRIGGER faction_warfare_catalog_no_delete BEFORE DELETE ON faction_warfare_catalog
        BEGIN SELECT RAISE(ABORT,'warzone eligibility is immutable'); END;
        CREATE TRIGGER faction_warfare_occupation_no_insert BEFORE INSERT ON faction_warfare_occupations
        WHEN EXISTS(SELECT 1 FROM faction_warfare_initialization)
        BEGIN SELECT RAISE(ABORT,'warzone occupation identities are immutable'); END;
        CREATE TRIGGER faction_warfare_occupation_no_delete BEFORE DELETE ON faction_warfare_occupations
        BEGIN SELECT RAISE(ABORT,'warzone occupation identities are immutable'); END;
        CREATE TRIGGER faction_warfare_occupation_validate_update BEFORE UPDATE ON faction_warfare_occupations
        WHEN NEW.solar_system_id<>OLD.solar_system_id OR NEW.revision<>OLD.revision+1
          OR NEW.effective_filetime<OLD.effective_filetime
          OR NOT EXISTS(SELECT 1 FROM faction_warfare_receipts r WHERE r.solar_system_id=OLD.solar_system_id
            AND r.expected_revision=OLD.revision AND r.result_revision=NEW.revision
            AND r.occupier_faction_id=NEW.occupier_faction_id AND r.effective_filetime=NEW.effective_filetime)
        BEGIN SELECT RAISE(ABORT,'occupation change requires matching durable receipt and revision'); END;
        CREATE TRIGGER faction_warfare_receipt_no_replace BEFORE INSERT ON faction_warfare_receipts
        WHEN EXISTS(SELECT 1 FROM faction_warfare_receipts WHERE operation=NEW.operation)
        BEGIN SELECT RAISE(ABORT,'warzone receipt cannot be replaced'); END;
        CREATE TRIGGER faction_warfare_receipt_no_update BEFORE UPDATE ON faction_warfare_receipts
        BEGIN SELECT RAISE(ABORT,'warzone receipt is immutable'); END;
        CREATE TRIGGER faction_warfare_receipt_no_delete BEFORE DELETE ON faction_warfare_receipts
        BEGIN SELECT RAISE(ABORT,'warzone receipt is immutable'); END;
    "#)?;
    Ok(())
}

fn faction(id: u32) -> bool {
    (500_001..=500_004).contains(&id)
}
fn validate_catalog(catalog: &WarzoneCatalog) -> Result<()> {
    id(catalog.source_generation)?;
    if catalog.catalog_sha256 == [0; 32]
        || catalog.source_manifest_sha256 == [0; 32]
        || catalog.systems.len() != WARZONE_SYSTEMS
        || !catalog
            .systems
            .windows(2)
            .all(|pair| pair[0].solar_system_id < pair[1].solar_system_id)
    {
        return Err(Error::Invalid(
            "invalid warzone catalog identity or row count",
        ));
    }
    let mut seen = BTreeSet::new();
    for row in &catalog.systems {
        let owner = match row.combat_zone_id {
            3 => 500_003,
            4 => 500_001,
            5 => 500_004,
            6 => 500_002,
            _ => return Err(Error::Invalid("invalid warzone identity")),
        };
        if !(30_000_000..31_000_000).contains(&row.solar_system_id)
            || row.original_faction_id != owner
            || !seen.insert(row.solar_system_id)
        {
            return Err(Error::Invalid("invalid or duplicate warzone catalog row"));
        }
    }
    Ok(())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub(super) fn require_initialized(tx: &Transaction<'_>, expected: &[u8; 32]) -> Result<u64> {
    let epoch = universe::new_universe_epoch(tx)?;
    type InitializationRow = (u32, Vec<u8>, i64, Vec<u8>, i64);
    let row:Option<InitializationRow>=tx.prepare_cached("SELECT policy_version,catalog_sha256,source_generation,source_manifest_sha256,initialized_filetime FROM faction_warfare_initialization WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let (policy, digest, generation, manifest, at) = row.ok_or(Error::NotFound)?;
    if policy != WARZONE_POLICY_V1
        || digest.as_slice() != expected
        || generation <= 0
        || manifest.len() != 32
        || at <= 0
        || (at as u64) < epoch
    {
        return Err(Error::Integrity(
            "invalid or mismatched warzone initialization".into(),
        ));
    }
    let source: (i64, String) = tx.prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if source.0 != generation || source.1 != hex(&manifest) {
        return Err(Error::Conflict("warzone static publication changed"));
    }
    Ok(at as u64)
}
fn decoded_state(row: (u32, u32, u32, u32, i64, i64)) -> Result<WarzoneState> {
    let (system, zone, original, occupier, revision, at) = row;
    if revision <= 0 || at <= 0 || !faction(occupier) {
        return Err(Error::Integrity("invalid occupation authority".into()));
    }
    Ok(WarzoneState {
        seed: WarzoneSeed {
            solar_system_id: system,
            combat_zone_id: zone,
            original_faction_id: original,
        },
        occupier_faction_id: occupier,
        revision: revision as u64,
        effective_filetime: at as u64,
    })
}
fn state(tx: &Transaction<'_>, system: u32) -> Result<WarzoneState> {
    let row:(u32,u32,u32,u32,i64,i64)=tx.prepare_cached("SELECT c.solar_system_id,c.combat_zone_id,c.original_faction_id,o.occupier_faction_id,o.revision,o.effective_filetime FROM faction_warfare_catalog c JOIN faction_warfare_occupations o USING(solar_system_id) WHERE c.solar_system_id=?1")?.query_row([system],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?.ok_or(Error::NotFound)?;
    decoded_state(row)
}
fn snapshot(tx: &Transaction<'_>, expected: &[u8; 32]) -> Result<WarzoneSnapshot> {
    let initialized = require_initialized(tx, expected)?;
    let counts:(i64,i64)=tx.prepare_cached("SELECT (SELECT count(*) FROM faction_warfare_catalog),(SELECT count(*) FROM faction_warfare_occupations)")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if counts != (WARZONE_SYSTEMS as i64, WARZONE_SYSTEMS as i64) {
        return Err(Error::Integrity("warzone authority is incomplete".into()));
    }
    let mut statement=tx.prepare_cached("SELECT c.solar_system_id,c.combat_zone_id,c.original_faction_id,o.occupier_faction_id,o.revision,o.effective_filetime FROM faction_warfare_catalog c JOIN faction_warfare_occupations o USING(solar_system_id) ORDER BY c.solar_system_id")?;
    let mut rows = statement.query([])?;
    let mut systems = Vec::with_capacity(WARZONE_SYSTEMS);
    while let Some(row) = rows.next()? {
        if systems.len() == WARZONE_SYSTEMS {
            return Err(Error::Integrity("warzone response exceeds catalog".into()));
        }
        let state = decoded_state((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ))?;
        if state.effective_filetime < initialized {
            return Err(Error::Integrity(
                "occupation predates warzone initialization".into(),
            ));
        }
        systems.push(state);
    }
    if systems.len() != WARZONE_SYSTEMS {
        return Err(Error::Integrity(
            "warzone occupation join is incomplete".into(),
        ));
    }
    Ok(WarzoneSnapshot { systems })
}
impl Storage {
    /// Narrow local-new-world proof for a never-enlisted character. This does
    /// not infer historical ranks from present-day non-enlistment. Before
    /// enabling any enlistment or rank mutation/import, replace this policy with
    /// a complete, independently initialized rank-history authority.
    pub fn pristine_faction_war_rank_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        catalog_sha256: [u8; 32],
        militia_corporations: [u64; 4],
    ) -> Result<CharacterStateSnapshot> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        if militia_corporations.iter().any(|v| *v == 0)
            || militia_corporations
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .len()
                != 4
        {
            return Err(Error::Invalid("invalid militia corporation authority"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            require_initialized(&tx, &catalog_sha256)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64 || profile.delete_prepare_time.is_some_and(|v| v > 0) {
                return Err(Error::Conflict("faction-war rank selection changed"));
            }
            let (generation, manifest): (i64,Vec<u8>) = tx.prepare_cached("SELECT source_generation,source_manifest_sha256 FROM faction_warfare_initialization WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if generation != id(profile.catalog_generation)? || manifest != profile.catalog_manifest_sha256 {
                return Err(Error::Conflict("faction-war rank source changed"));
            }
            let membership = crate::character_services::membership_in_transaction(&tx, character)?;
            let original: Option<(i64, i64)> = tx.prepare_cached("SELECT p.corporation_id,p.created_filetime FROM character_profiles p JOIN character_creation_receipts r ON r.character_id=p.character_id AND r.account_id=?2 WHERE p.character_id=?1")?.query_row(params![character, account], |r| Ok((r.get(0)?, r.get(1)?))
            ).optional()?;
            if original != Some((id(profile.corporation_id)?, id(profile.created_filetime)?))
                || membership.start_filetime != profile.created_filetime
                || membership.affiliation.war_faction_id.is_some()
                || militia_corporations.contains(&profile.corporation_id)
            {
                return Err(Error::Conflict("faction-war rank history is not established"));
            }
            tx.commit()?;
            Ok(profile)
        })
    }
    /// Explicit local-world opt-in only. It neither imports a historical TQ
    /// occupier nor assumes that a missing domain represents an empty warzone.
    pub fn initialize_local_faction_warfare(
        &self,
        catalog: WarzoneCatalog,
        now_filetime: u64,
    ) -> Result<bool> {
        validate_catalog(&catalog)?;
        let at = id(now_filetime)?;
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let epoch=universe::new_universe_epoch(&tx)?;
            if now_filetime<epoch {return Err(Error::Conflict("warzone initialization predates local universe"));}
            // Validate the incoming publication even when initialization is an
            // exact replay; the catalog digest alone is not its full identity.
            let source:(i64,String)=tx.prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if source.0!=id(catalog.source_generation)? || source.1!=hex(&catalog.source_manifest_sha256) {return Err(Error::Conflict("warzone catalog publication mismatch"));}
            let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM faction_warfare_initialization)")?.query_row([],|r|r.get(0))?;
            if exists {
                let current=snapshot(&tx,&catalog.catalog_sha256)?;
                if current.systems.iter().map(|s|s.seed).collect::<Vec<_>>()!=catalog.systems {return Err(Error::Conflict("warzone catalog changed"));}
                tx.commit()?;return Ok(false);
            }
            let occupied:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM faction_warfare_catalog) OR EXISTS(SELECT 1 FROM faction_warfare_occupations) OR EXISTS(SELECT 1 FROM faction_warfare_receipts)")?.query_row([],|r|r.get(0))?;
            if occupied {return Err(Error::Conflict("uninitialized warzone domain contains data"));}
            for row in &catalog.systems {
                tx.prepare_cached("INSERT INTO faction_warfare_catalog VALUES(?1,?2,?3)")?.execute(params![row.solar_system_id,row.combat_zone_id,row.original_faction_id])?;
                tx.prepare_cached("INSERT INTO faction_warfare_occupations VALUES(?1,?2,1,?3)")?.execute(params![row.solar_system_id,row.original_faction_id,at])?;
            }
            tx.prepare_cached("INSERT INTO faction_warfare_initialization VALUES(1,1,?1,?2,?3,?4)")?.execute(params![catalog.catalog_sha256.as_slice(),id(catalog.source_generation)?,catalog.source_manifest_sha256.as_slice(),at])?;
            snapshot(&tx,&catalog.catalog_sha256)?;
            tx.commit()?;Ok(true)
        })
    }
    pub fn faction_warfare_snapshot(
        &self,
        expected_catalog_sha256: [u8; 32],
    ) -> Result<WarzoneSnapshot> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let result = snapshot(&tx, &expected_catalog_sha256)?;
            tx.commit()?;
            Ok(result)
        })
    }
    /// Future authoritative combat callers must validate capture rules and
    /// publish the resulting occupation event. No player RPC exposes this API.
    pub fn change_warzone_occupation(
        &self,
        command: OccupationCommand,
    ) -> Result<OccupationResult> {
        let revision = id(command.expected_revision)?;
        let at = id(command.effective_filetime)?;
        if revision == i64::MAX
            || !faction(command.occupier_faction_id)
            || command.operation.is_empty()
            || command.operation.len() > 128
            || !command
                .operation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
        {
            return Err(Error::Invalid("invalid occupation command"));
        }
        let mut hash = Sha256::new();
        hash.update(b"Crucysian occupation CAS v1\0");
        hash.update(command.catalog_sha256);
        hash.update(command.solar_system_id.to_le_bytes());
        hash.update(command.expected_revision.to_le_bytes());
        hash.update(command.occupier_faction_id.to_le_bytes());
        hash.update(command.effective_filetime.to_le_bytes());
        let fingerprint: [u8; 32] = hash.finalize().into();
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let initialized=require_initialized(&tx,&command.catalog_sha256)?;
            if command.effective_filetime<initialized {return Err(Error::Conflict("occupation predates warzone initialization"));}
            let previous:Option<(Vec<u8>,i64)>=tx.prepare_cached("SELECT fingerprint,result_revision FROM faction_warfare_receipts WHERE operation=?1")?.query_row([&command.operation],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let mut current=state(&tx,command.solar_system_id)?;
            if let Some((previous,result_revision))=previous {
                if previous.as_slice()!=fingerprint {return Err(Error::Conflict("occupation operation key reused"));}
                if result_revision!=revision+1 {return Err(Error::Integrity("invalid occupation receipt revision".into()));}
                if current.revision<result_revision as u64 || (current.revision==result_revision as u64 && (current.occupier_faction_id!=command.occupier_faction_id || current.effective_filetime!=command.effective_filetime)) {return Err(Error::Integrity("occupation receipt is not reflected in authority".into()));}
                current.occupier_faction_id=command.occupier_faction_id;current.revision=result_revision as u64;current.effective_filetime=command.effective_filetime;
                tx.commit()?;return Ok(OccupationResult{state:current,replayed:true});
            }
            if current.revision!=command.expected_revision || current.effective_filetime>command.effective_filetime {return Err(Error::Conflict("occupation revision or effective time changed"));}
            if current.occupier_faction_id==command.occupier_faction_id {return Err(Error::Conflict("occupation is already held by that faction"));}
            tx.prepare_cached("INSERT INTO faction_warfare_receipts VALUES(?1,?2,?3,?4,?5,?6,?7)")?.execute(params![command.operation,fingerprint.as_slice(),command.solar_system_id,revision,command.occupier_faction_id,revision+1,at])?;
            if tx.prepare_cached("UPDATE faction_warfare_occupations SET occupier_faction_id=?1,revision=revision+1,effective_filetime=?2 WHERE solar_system_id=?3 AND revision=?4")?.execute(params![command.occupier_faction_id,at,command.solar_system_id,revision])?!=1 {return Err(Error::Conflict("occupation compare-and-swap failed"));}
            let result=state(&tx,command.solar_system_id)?;tx.commit()?;Ok(OccupationResult{state:result,replayed:false})
        })
    }
}

#[cfg(test)]
mod rank_tests {
    use super::*;
    use crate::{
        characters::tests::{command, fixture},
    };

    #[test]
    fn ranks_are_empty_only_for_proven_original_non_militia_membership() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rank.sqlite");
        let db = fixture(&path)?;
        db.call(|conn| {conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(3300,2),(3301,2); INSERT INTO static_cache_600002 VALUES(1,6),(2,16);")?;Ok(())})?;
        let created = db.create_character_transaction(command(1, "Faction Rank", 1))?;
        let character = created.character_id;
        let militia = [1000001, 1000002, 1000003, 1000004];
        assert!(
            db.pristine_faction_war_rank_snapshot(1, character, 1, [0x66; 32], militia)
                .is_err()
        );
        db.initialize_new_universe(123)?;
        let catalog = WarzoneCatalog {
            catalog_sha256: [0x66; 32],
            source_generation: 1,
            source_manifest_sha256: [0xab; 32],
            systems: (0..171)
                .map(|n| WarzoneSeed {
                    solar_system_id: 30000000 + n,
                    combat_zone_id: 3,
                    original_faction_id: 500003,
                })
                .collect(),
        };
        db.initialize_local_faction_warfare(catalog, 124)?;
        let profile = db.character_state_snapshot(1, character)?;
        assert!(
            db.pristine_faction_war_rank_snapshot(
                1,
                character,
                profile.context_revision,
                [0x66; 32],
                militia
            )
            .is_ok()
        );
        let mut including_current = militia;
        including_current[0] = profile.corporation_id;
        assert!(
            db.pristine_faction_war_rank_snapshot(
                1,
                character,
                profile.context_revision,
                [0x66; 32],
                including_current
            )
            .is_err()
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE corporation_affiliations SET war_faction_id=500001 WHERE corporation_id=?1")?.execute([id(profile.corporation_id)?],
            )?;
            Ok(())
        })?;
        let profile = db.character_state_snapshot(1, character)?;
        assert!(
            db.pristine_faction_war_rank_snapshot(
                1,
                character,
                profile.context_revision,
                [0x66; 32],
                militia
            )
            .is_err()
        );
        db.shutdown()?;
        Ok(())
    }
}
