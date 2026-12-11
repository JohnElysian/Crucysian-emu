//! Transactional forced recustomization. Call only from bounded workers.
use super::{Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE recustomization_forces(
        operation BLOB PRIMARY KEY CHECK(length(operation)=16),
        account_id INTEGER NOT NULL REFERENCES accounts(id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        prior_revision INTEGER NOT NULL CHECK(prior_revision>0),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest BLOB NOT NULL CHECK(length(catalog_manifest)=32)
      );
      CREATE TABLE recustomization_pending(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        account_id INTEGER NOT NULL REFERENCES accounts(id),
        operation BLOB NOT NULL REFERENCES recustomization_forces(operation),
        session BLOB NOT NULL CHECK(length(session)=8),
        fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32),
        appearance BLOB NOT NULL CHECK(length(appearance) BETWEEN 4 AND 1048576),
        portrait BLOB NOT NULL CHECK(length(portrait) BETWEEN 4 AND 1048576),
        expected_revision INTEGER NOT NULL CHECK(expected_revision>0)
      );
      CREATE INDEX recustomization_pending_session ON recustomization_pending(account_id,session);
      CREATE TABLE recustomization_apparel(
        character_id INTEGER NOT NULL REFERENCES recustomization_pending(character_id) ON DELETE CASCADE,
        type_id INTEGER NOT NULL CHECK(type_id>0), PRIMARY KEY(character_id,type_id)
      );
      CREATE TABLE recustomization_stage_audit(
        operation BLOB NOT NULL REFERENCES recustomization_forces(operation),
        session BLOB NOT NULL CHECK(length(session)=8),
        fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32),
        expected_revision INTEGER NOT NULL CHECK(expected_revision>0),
        PRIMARY KEY(operation,session,fingerprint)
      );
      CREATE TABLE recustomization_completions(
        operation BLOB PRIMARY KEY REFERENCES recustomization_forces(operation),
        fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32),
        session BLOB NOT NULL CHECK(length(session)=8),
        jpeg_sha256 BLOB NOT NULL CHECK(length(jpeg_sha256)=32)
      );
    "#)?;
    Ok(())
}

#[derive(Clone)]
pub struct RecustomizationStage {
    pub account_id: u64,
    pub character_id: u64,
    pub session_id: u64,
    pub expected_revision: u64,
    pub catalog_generation: u64,
    pub catalog_manifest: [u8; 32],
    pub fingerprint: [u8; 32],
    pub appearance: Vec<u8>,
    pub portrait: Vec<u8>,
    pub required_apparel: Vec<u64>,
}

/// The capture is obtained before expensive JPEG decoding and checked again
/// in the final write transaction. Its fields cannot be supplied by clients.
#[derive(Clone)]
pub enum PortraitCapture {
    Fresh,
    Pending {
        operation: Vec<u8>,
        fingerprint: Vec<u8>,
        session: Vec<u8>,
    },
}

fn verify_owner(tx: &Transaction<'_>, account: i64, character: i64) -> Result<()> {
    if characters::owned_character(tx, account, character)?
        .delete_prepare_time
        .is_some_and(|v| v > 0)
    {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// Use inside the same selection/reservation transaction as the character
/// publication fence, so a concurrent Force4 transition cannot slip in.
pub(super) fn require_ready_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<()> {
    verify_owner(tx, account, character)?;
    characters::customization_in_transaction(tx, account, character)?;
    let state: Option<i64> = tx.prepare_cached("SELECT paperdoll_state FROM character_customization WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    if !matches!(state, Some(0 | 1 | 3)) {
        return Err(Error::Conflict("character customization is incomplete"));
    }
    Ok(())
}

fn check_apparel(tx: &Transaction<'_>, character: i64, station: i64, types: &[u64]) -> Result<()> {
    for type_id in types {
        let found: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.type_id=?2 AND i.quantity>0 AND ((i.location_id=?3 AND m.flag_id=4) OR (i.location_id=?1 AND m.flag_id=3)))")?.query_row(params![character,id(*type_id)?,station], |r| r.get(0))?;
        if !found {
            return Err(Error::Conflict("required apparel is not available"));
        }
    }
    Ok(())
}

impl Storage {
    /// Operator-only: invoke with exclusive startup authority before listeners,
    /// after the character's old session has normally ended. Receipt replays
    /// require the identical account, character, revision and catalog.
    pub fn force_character_recustomization(
        &self,
        account_id: u64,
        character_id: u64,
        operation: [u8; 16],
        expected_revision: u64,
        generation: u64,
        manifest: [u8; 32],
    ) -> Result<()> {
        let (account, character, revision, generation) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_revision)?,
            id(generation)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            verify_owner(&tx,account,character)?;
            let prior: Option<(i64,i64,i64,i64,Vec<u8>)> = tx.prepare_cached("SELECT account_id,character_id,prior_revision,catalog_generation,catalog_manifest FROM recustomization_forces WHERE operation=?1")?.query_row([operation.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
            if let Some(existing)=prior {
                if existing != (account,character,revision,generation,manifest.to_vec()) {return Err(Error::Conflict("force operation differs from receipt"));}
                tx.commit()?; return Ok(());
            }
            let state=characters::snapshot_in_transaction(&tx,account,character)?;
            if state.data_revision != revision as u64 || state.catalog_generation != generation as u64 || state.catalog_manifest_sha256 != manifest { return Err(Error::Conflict("force provenance changed")); }
            let provenance:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_creation_receipts r JOIN characters c ON c.id=r.character_id AND c.account_id=r.account_id AND c.name=r.name COLLATE NOCASE JOIN character_profiles p ON p.character_id=c.id AND p.ship_item_id=r.ship_item_id WHERE c.id=?1 AND c.account_id=?2)")?.query_row(params![character,account],|r|r.get(0))?;
            if !provenance { return Err(Error::Conflict("unknown character origin")); }
            characters::customization_in_transaction(&tx,account,character)?;
            let changed=tx.prepare_cached("UPDATE character_customization SET paperdoll_state=4 WHERE character_id=?1 AND paperdoll_state=0 AND NOT EXISTS(SELECT 1 FROM recustomization_pending WHERE character_id=?1)")?.execute([character])?;
            if changed!=1 {return Err(Error::Conflict("character cannot be forced"));}
            tx.prepare_cached("INSERT INTO recustomization_forces VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![operation.as_slice(),account,character,revision,generation,manifest.as_slice()])?;
            tx.commit()?; Ok(())
        })
    }

    /// Reject selection for forced, incomplete, or unknown lifecycle states.
    pub fn require_character_ready_for_selection(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<()> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            require_ready_in_transaction(&tx, account, character)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn stage_character_recustomization(&self, command: RecustomizationStage) -> Result<()> {
        self.stage_recustomization(command, false)
    }
    pub fn stage_limited_character_recustomization(
        &self,
        command: RecustomizationStage,
    ) -> Result<()> {
        self.stage_recustomization(command, true)
    }
    fn stage_recustomization(&self, command: RecustomizationStage, limited: bool) -> Result<()> {
        if command.session_id == 0
            || !command.appearance.starts_with(b"CCA1")
            || !command.portrait.starts_with(b"CCP1")
            || command.appearance.len() > 1048576
            || command.portrait.len() > 1048576
            || command.required_apparel.len() > 4096
            || command.required_apparel.windows(2).any(|v| v[0] >= v[1])
        {
            return Err(Error::Invalid("invalid recustomization stage"));
        }
        let (account, character, revision) = (
            id(command.account_id)?,
            id(command.character_id)?,
            id(command.expected_revision)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            verify_owner(&tx,account,character)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.data_revision!=revision as u64 || profile.catalog_generation!=command.catalog_generation || profile.catalog_manifest_sha256!=command.catalog_manifest {return Err(Error::Conflict("recustomization provenance changed"));}
            characters::customization_in_transaction(&tx,account,character)?;
            let state: Option<i64>=tx.prepare_cached("SELECT paperdoll_state FROM character_customization WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
            if (!limited && state!=Some(4)) || (limited && state!=Some(0)) {
                return Err(Error::Conflict("character customization mode changed"));
            }
            check_apparel(&tx,character,id(profile.docked_station()?)?,&command.required_apparel)?;
            let existing: Option<(Vec<u8>,Vec<u8>,Vec<u8>,Vec<u8>,i64)> = tx.prepare_cached("SELECT session,fingerprint,appearance,portrait,expected_revision FROM recustomization_pending WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
            if let Some(v)=existing { if v!=(command.session_id.to_le_bytes().to_vec(),command.fingerprint.to_vec(),command.appearance,command.portrait,revision) {return Err(Error::Conflict("another recustomization is pending"));} let mut stmt=tx.prepare_cached("SELECT type_id FROM recustomization_apparel WHERE character_id=?1 ORDER BY type_id")?; let saved=stmt.query_map([character],|r|r.get::<_,i64>(0))?.collect::<std::result::Result<Vec<_>,_>>()?; drop(stmt); if saved != command.required_apparel.iter().map(|v|id(*v)).collect::<Result<Vec<_>>>()? {return Err(Error::Conflict("pending apparel differs"));} tx.commit()?; return Ok(()); }
            let operation: Vec<u8> = if limited {
                use sha2::{Digest, Sha256};
                let mut hash = Sha256::new();
                hash.update(command.fingerprint); hash.update(command.session_id.to_le_bytes());
                hash.update(character.to_le_bytes()); hash.update(revision.to_le_bytes());
                let operation = hash.finalize()[..16].to_vec();
                tx.prepare_cached("INSERT OR IGNORE INTO recustomization_forces VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![operation,account,character,revision,command.catalog_generation as i64,command.catalog_manifest.as_slice()])?;
                operation
            } else {
                tx.prepare_cached("SELECT operation FROM recustomization_forces f WHERE f.character_id=?1 AND f.account_id=?2 AND NOT EXISTS(SELECT 1 FROM recustomization_completions c WHERE c.operation=f.operation) ORDER BY rowid DESC LIMIT 1")?.query_row(params![character,account],|r|r.get(0)).optional()?.ok_or(Error::Conflict("missing force permit"))?
            };

            tx.prepare_cached("INSERT INTO recustomization_pending VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?.execute(params![character,account,operation,command.session_id.to_le_bytes().as_slice(),command.fingerprint.as_slice(),command.appearance,command.portrait,revision])?;
            let audited=tx.prepare_cached("INSERT INTO recustomization_stage_audit(operation,session,fingerprint,expected_revision) VALUES(?1,?2,?3,?4) ON CONFLICT(operation,session,fingerprint) DO UPDATE SET expected_revision=excluded.expected_revision WHERE recustomization_stage_audit.expected_revision=excluded.expected_revision")?.execute(params![operation,command.session_id.to_le_bytes().as_slice(),command.fingerprint.as_slice(),revision])?;
            if audited!=1 {return Err(Error::Conflict("recustomization audit changed"));}
            for item in command.required_apparel {tx.prepare_cached("INSERT INTO recustomization_apparel VALUES(?1,?2)")?.execute(params![character,id(item)?])?;}
            tx.commit()?; Ok(())
        })
    }

    /// Caller must establish that this exact session is closed, or have
    /// exclusive authority during startup recovery. Keeps forced state intact.
    pub fn discard_closed_recustomization_stage(
        &self,
        account_id: u64,
        character_id: u64,
        session_id: u64,
    ) -> Result<bool> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.call(move |conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;verify_owner(&tx,account,character)?;let changed=tx.prepare_cached("DELETE FROM recustomization_pending WHERE account_id=?1 AND character_id=?2 AND session=?3")?.execute(params![account,character,session_id.to_le_bytes().as_slice()])?;tx.commit()?;Ok(changed==1)})
    }

    /// Explicit startup recovery only, under exclusive server startup before
    /// listeners and before any login sessions exist. Audit rows and forced
    /// lifecycle state remain intact for a fresh authenticated attempt.
    pub fn recover_abandoned_recustomization_stages_at_startup(&self) -> Result<u64> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let count = tx.prepare_cached("DELETE FROM recustomization_pending")?.execute([])?;
            tx.commit()?;
            Ok(count as u64)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};

    #[test]
    fn forced_stage_keeps_old_avatar_until_matching_portrait_and_rejects_stale_retry() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let db = fixture(&temp.path().join("recustomization.sqlite"))?;
        let mut creation = command(1, "Portrait Retry", 73);
        creation.appearance_v1 = b"CCA1old".to_vec();
        creation.portrait_v1 = b"CCP1old".to_vec();
        let character = db.create_character_transaction(creation)?.character_id;
        let before = db.character_state_snapshot(1, character)?;
        let fresh = db.capture_client_portrait_upload(1, character, 10)?;
        let old_jpeg = vec![0xff, 0xd8, 0x01, 0xff, 0xd9];
        db.store_client_portrait(1, character, old_jpeg.clone(), fresh)?;
        db.force_character_recustomization(
            1,
            character,
            [1; 16],
            before.data_revision,
            before.catalog_generation,
            before.catalog_manifest_sha256,
        )?;
        assert!(
            db.require_character_ready_for_selection(1, character)
                .is_err()
        );
        let forced = db.character_state_snapshot(1, character)?;
        let session_guard = std::sync::Arc::new(db.recustomization_session_guard(1, 10)?);
        let in_flight = std::sync::Arc::clone(&session_guard);
        let command = RecustomizationStage {
            account_id: 1,
            character_id: character,
            session_id: 10,
            expected_revision: forced.data_revision,
            catalog_generation: forced.catalog_generation,
            catalog_manifest: forced.catalog_manifest_sha256,
            fingerprint: [2; 32],
            appearance: b"CCA1new".to_vec(),
            portrait: b"CCP1new".to_vec(),
            required_apparel: vec![],
        };
        db.stage_character_recustomization(command.clone())?;
        db.stage_character_recustomization(command.clone())?;
        assert!(db.capture_client_portrait_upload(1, character, 11).is_err());
        let capture = db.capture_client_portrait_upload(1, character, 10)?;
        assert!(
            db.store_client_portrait(1, character, vec![0], capture.clone())
                .is_err()
        );
        assert_eq!(
            db.character_customization(1, character)?.appearance_v1,
            b"CCA1old"
        );
        assert_eq!(db.client_portrait(character)?.unwrap().1, old_jpeg);
        let mut next = command;
        next.session_id = 11;
        next.fingerprint = [3; 32];
        next.appearance = b"CCA1next".to_vec();
        // Closing the session cannot race ahead of a canceled handler still
        // writing on the bounded worker; its retained lease keeps the stage.
        drop(session_guard);
        assert!(db.stage_character_recustomization(next.clone()).is_err());
        drop(in_flight);
        db.flush()?; // Wait for the writer's queued, exact-session cleanup.
        db.stage_character_recustomization(next)?;
        let jpeg = vec![0xff, 0xd8, 0x02, 0xff, 0xd9];
        assert!(
            db.store_client_portrait(1, character, jpeg.clone(), capture)
                .is_err()
        );
        assert_eq!(
            db.character_customization(1, character)?.appearance_v1,
            b"CCA1old"
        );
        let current = db.capture_client_portrait_upload(1, character, 11)?;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_portrait_images SET revision=9223372036854775807 WHERE character_id=?1")?.execute([character as i64])?;
            Ok(())
        })?;
        assert!(
            db.store_client_portrait(1, character, jpeg.clone(), current.clone())
                .is_err()
        );
        assert_eq!(
            db.character_customization(1, character)?.appearance_v1,
            b"CCA1old"
        );
        assert_eq!(db.client_portrait(character)?.unwrap().1, old_jpeg);
        assert!(
            db.require_character_ready_for_selection(1, character)
                .is_err()
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_portrait_images SET revision=1 WHERE character_id=?1")?.execute([character as i64],
            )?;
            Ok(())
        })?;
        db.store_client_portrait(1, character, jpeg.clone(), current)?;
        assert_eq!(
            db.character_customization(1, character)?.appearance_v1,
            b"CCA1next"
        );
        assert_eq!(db.client_portrait(character)?.unwrap().1, jpeg);
        db.require_character_ready_for_selection(1, character)?;
        let retry = db.capture_client_portrait_upload(1, character, 11)?;
        db.store_client_portrait(1, character, jpeg, retry)?;
        db.shutdown()?;
        Ok(())
    }
}
