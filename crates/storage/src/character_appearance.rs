//! Owned selected-character appearance and immutable public facts in one read view.
use super::{
    CharacterCustomizationSnapshot, CharacterStateSnapshot, Error, Result, Storage, characters, id,
};
use rusqlite::{TransactionBehavior, types::ValueRef};


pub struct CharacterAppearanceSnapshot {
    pub profile: CharacterStateSnapshot,
    pub customization: CharacterCustomizationSnapshot,
    pub paperdoll_state: u8,
}
impl Storage {
    /// Blocking: invoke on a bounded worker. This is a selected, docked read;
    /// it is intentionally not the pending-deletion/public character-detail API.
    pub fn character_appearance_snapshot_docked(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<CharacterAppearanceSnapshot> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64
                || profile.delete_prepare_time.is_some_and(|time| time > 0)
            {
                return Err(Error::Conflict("selected appearance context changed"));
            }
            let customization = characters::customization_in_transaction(&tx, account, character)?;
            let paperdoll_state = tx
                .prepare_cached("SELECT paperdoll_state FROM character_customization WHERE character_id=?1")?.query_row([character],
                    |row| match row.get_ref(0)? {
                        ValueRef::Null => Ok(None),
                        ValueRef::Integer(value) if (0..=4).contains(&value) => {
                            Ok(Some(value as u8))
                        }
                        _ => Err(rusqlite::Error::InvalidColumnType(
                            0,
                            "paperdoll_state".into(),
                            row.get_ref(0)?.data_type(),
                        )),
                    },
                )?
                .ok_or(Error::IncompleteCharacterProfile)?;
            tx.commit()?;
            Ok(CharacterAppearanceSnapshot {
                profile,
                customization,
                paperdoll_state,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};


    #[test]
    fn owned_current_snapshot_preserves_canonical_bytes_and_rejects_unknown_or_stale_state()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = fixture(&temp.path().join("appearance.sqlite"))?;
        let mut command = command(1, "Saved Appearance", 1);
        command.appearance_v1 = b"CCA1canonical".to_vec();
        command.portrait_v1 = b"CCP1canonical".to_vec();
        let created = db.create_character_transaction(command)?;
        let first = db.character_appearance_snapshot_docked(1, created.character_id, 1)?;
        assert_eq!(first.profile.name, "Saved Appearance");
        assert_eq!(first.customization.appearance_v1, b"CCA1canonical");
        assert_eq!(first.customization.portrait_v1, b"CCP1canonical");
        assert_eq!(first.paperdoll_state, 0);
        assert!(matches!(
            db.character_appearance_snapshot_docked(2, created.character_id, 1),
            Err(Error::NotFound)
        ));
        assert!(
            db.character_appearance_snapshot_docked(1, created.character_id, 2)
                .is_err()
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_customization SET paperdoll_state=NULL WHERE character_id=?1")?.execute([created.character_id as i64],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_appearance_snapshot_docked(1, created.character_id, 1),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_customization SET paperdoll_state=4 WHERE character_id=?1")?.execute([created.character_id as i64],
            )?;
            Ok(())
        })?;
        assert_eq!(
            db.character_appearance_snapshot_docked(1, created.character_id, 1)?
                .paperdoll_state,
            4
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE characters SET delete_prepare_time=123 WHERE id=?1")?.execute([created.character_id as i64],
            )?;
            Ok(())
        })?;
        assert!(
            db.character_appearance_snapshot_docked(1, created.character_id, 1)
                .is_err()
        );
        db.shutdown()?;
        Ok(())
    }
}
