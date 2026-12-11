//! Current corporation reads. NPC employees are immutable target facts prepared
//! by the server; local player membership comes only from the canonical table.
use super::{
    CharacterStateSnapshot, Error, Result, Storage,
    character_services::{self, CurrentMembership},
    characters, id,
    owner_lookup::PublicCharacterOwner,
};
use rusqlite::{Transaction, params, types::ValueRef};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};


/// Which committed rosters a cached copy may stand for. The writer's hooks make it
/// odd from the moment a commit that changed a membership or a character row starts
/// becoming visible until that writer job ends; it is even and unchanged across any
/// stretch in which every roster read the same committed state. Readers keep a
/// roster only for an even generation that did not move while they read it.
#[derive(Default)]
pub(crate) struct RosterGeneration {
    pending: AtomicBool,
    generation: AtomicU64,
}
impl RosterGeneration {
    /// The writer's update hook: a row of `table` changed in the open transaction.
    pub(crate) fn changed(&self, table: &str) {
        if matches!(table, "current_corporation_memberships" | "characters") {
            self.pending.store(true, Ordering::Relaxed);
        }
    }
    /// The writer's commit hook, before the commit is visible.
    pub(crate) fn committing(&self) {
        if self.pending.swap(false, Ordering::Relaxed) {
            let now = self.generation.load(Ordering::Relaxed);
            if now % 2 == 0 {
                self.generation.store(now + 1, Ordering::Release);
            }
        }
    }
    pub(crate) fn rolled_back(&self) {
        self.pending.store(false, Ordering::Relaxed);
    }
    /// After each writer job: whatever it committed is visible now.
    pub(crate) fn settle(&self) {
        let now = self.generation.load(Ordering::Relaxed);
        if now % 2 == 1 {
            self.generation.store(now + 1, Ordering::Release);
        }
    }
    fn stable(&self) -> Option<u64> {
        let now = self.generation.load(Ordering::Acquire);
        (now % 2 == 0).then_some(now)
    }
}
pub struct CorporationContextSnapshot {
    pub profile: CharacterStateSnapshot,
    pub membership: CurrentMembership,
}
pub struct CorporationRosterSnapshot {
    pub context: CorporationContextSnapshot,
    pub players: Vec<PublicCharacterOwner>,
}

pub(super) fn context_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    revision: i64,
) -> Result<CorporationContextSnapshot> {
    let profile = characters::snapshot_in_transaction(tx, account, character)?;
    if profile.context_revision != revision as u64
        || profile.delete_prepare_time.is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("corporation selected context changed"));
    }
    let membership = character_services::membership_in_transaction(tx, character)?;
    if membership.corporation_id != profile.corporation_id {
        return Err(Error::Integrity(
            "corporation membership snapshot disagrees".into(),
        ));
    }
    Ok(CorporationContextSnapshot {
        profile,
        membership,
    })
}
impl Storage {
    pub fn corporation_context_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<CorporationContextSnapshot> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let result = context_in_transaction(&tx, account, character, revision)?;
            tx.commit()?;
            Ok(result)
        })
    }
    /// The roster generation now, when no roster change is becoming visible. Two
    /// equal answers bracket reads that all saw the same corporation rosters.
    pub fn corporation_roster_generation(&self) -> Option<u64> {
        self.shared.roster_generation.stable()
    }
    pub fn corporation_roster_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        max_members: usize,
    ) -> Result<CorporationRosterSnapshot> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        if max_members == 0 {
            return Err(Error::Invalid("corporation member read bounds"));
        }
        self.read(move|conn|{
            let tx=conn.transaction()?;
            let context=context_in_transaction(&tx,account,character,revision)?;
            let mut players=Vec::new();
            {
                let mut stmt=tx.prepare_cached("SELECT c.id,c.name,p.bloodline_id,p.gender_id,p.catalog_generation,p.catalog_manifest_sha256,w.kind FROM current_corporation_memberships m JOIN characters c ON c.id=m.character_id LEFT JOIN character_profiles p ON p.character_id=c.id LEFT JOIN world_ids w ON w.id=c.id WHERE m.corporation_id=?1 ORDER BY m.character_id LIMIT ?2")?;
                let mut rows=stmt.query(params![id(context.membership.corporation_id)?,(max_members+1) as i64])?;
                while let Some(row)=rows.next()? {
                    if players.len()==max_members {return Err(Error::Conflict("corporation roster exceeds limit"));}
                    let integer=|index| match row.get_ref(index)? {ValueRef::Integer(value) if value>0=>Ok(value as u64),ValueRef::Null=>Err(Error::IncompleteCharacterProfile),_=>Err(Error::Integrity("invalid corporation player identity".into()))};
                    let character_id=u32::try_from(integer(0)?).map_err(|_|Error::Integrity("corporation character exceeds I4".into()))?;
                    let name=match row.get_ref(1)? {ValueRef::Text(bytes) if !bytes.is_empty()&&bytes.len()<=1024&&!bytes.contains(&0)=>std::str::from_utf8(bytes).map_err(|_|Error::Integrity("invalid corporation member name".into()))?.to_owned(),_=>return Err(Error::Integrity("invalid corporation member name".into()))};
                    let bloodline_id=u32::try_from(integer(2)?).map_err(|_|Error::Integrity("corporation bloodline exceeds I4".into()))?;
                    let gender_id=match row.get_ref(3)?{ValueRef::Integer(value@0..=1)=>value as u8,_=>return Err(Error::IncompleteCharacterProfile)};
                    let catalog_generation=integer(4)?;
                    let catalog_manifest_sha256=match row.get_ref(5)?{ValueRef::Blob(bytes) if bytes.len()==32=>bytes.try_into().expect("length checked"),_=>return Err(Error::IncompleteCharacterProfile)};
                    if character_id>i32::MAX as u32||bloodline_id>i32::MAX as u32||!matches!(row.get_ref(6)?,ValueRef::Text(b"character")){return Err(Error::Integrity("invalid corporation member world identity".into()));}
                    players.push(PublicCharacterOwner{character_id,name,bloodline_id,gender_id,catalog_generation,catalog_manifest_sha256});
                }
            }
            if !players.iter().any(|row| u64::from(row.character_id)==context.profile.character_id){return Err(Error::Integrity("selected member absent from own corporation".into()));}
            tx.commit()?;Ok(CorporationRosterSnapshot{context,players})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn roster_uses_current_membership_and_keeps_pending_members_without_allowing_their_selection()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("corporation.sqlite");
        let db = fixture(&path)?;
        let first = db.create_character_transaction(command(1, "Corp First", 1))?;
        let second = db.create_character_transaction(command(2, "Corp Second", 2))?;
        let before = db.character_state_snapshot(1, first.character_id)?;
        let roster =
            db.corporation_roster_snapshot(1, first.character_id, before.context_revision, 4096)?;
        assert_eq!(roster.context.membership.corporation_id, 5);
        assert_eq!(
            roster
                .players
                .iter()
                .map(|p| p.character_id as u64)
                .collect::<Vec<_>>(),
            vec![first.character_id, second.character_id]
        );
        let conn = rusqlite::Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.prepare_cached("UPDATE characters SET delete_prepare_time=100 WHERE id=?1")?.execute([second.character_id as i64],
        )?;
        assert_eq!(
            db.corporation_roster_snapshot(1, first.character_id, before.context_revision, 4096)?
                .players
                .len(),
            2
        );
        assert!(
            db.corporation_context_snapshot(2, second.character_id, 1)
                .is_err()
        );
        assert!(
            db.corporation_context_snapshot(2, first.character_id, before.context_revision)
                .is_err()
        );
        assert!(
            db.corporation_context_snapshot(1, first.character_id, before.context_revision + 1)
                .is_err()
        );
        assert!(
            db.corporation_roster_snapshot(1, first.character_id, before.context_revision, 1)
                .is_err()
        );
        drop(conn);
        db.shutdown()?;
        Ok(())
    }
}
