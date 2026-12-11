//! Canonical current membership for an already fenced live-presence snapshot.
use super::{
    CharacterStateSnapshot, Error, Result, Storage,
    character_services::{self, CurrentMembership},
    characters,
};
use std::sync::Arc;
impl Storage {
    pub fn station_presence_memberships(
        &self,
        expected: Vec<Arc<CharacterStateSnapshot>>,
    ) -> Result<Vec<CurrentMembership>> {
        if expected.is_empty() || expected.len() > 4096 {
            return Err(Error::Invalid("station presence bounds"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let mut result = Vec::with_capacity(expected.len());
            for expected in expected {
                let current = characters::snapshot_in_transaction(
                    &tx,
                    expected.account_id as i64,
                    expected.character_id as i64,
                )?;
                if current != *expected {
                    return Err(Error::Conflict("station presence snapshot changed"));
                }
                result.push(character_services::membership_in_transaction(
                    &tx,
                    current.character_id as i64,
                )?);
            }
            tx.commit()?;
            Ok(result)
        })
    }
}
