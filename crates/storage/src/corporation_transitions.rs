//! Shared durable corporation membership transition. No client path may update
//! membership separately from its history, metadata, context and publication.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id,
    character_services::{self, CurrentMembership, CorporationRoles},
    character_publication::{CharacterPublicationGuard, TransitionPublication}};
use rusqlite::{Transaction, TransactionBehavior, OptionalExtension, params};

#[derive(Clone, Copy)]
pub struct MembershipRequest {
    pub operation: [u8; 16],
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub expected_data_revision: u64,
    pub destination_corporation_id: u64,
    pub now_filetime: u64,
}
pub struct MembershipExecution<P> {
    pub profile: CharacterStateSnapshot,
    pub publication: CharacterPublicationGuard,
    pub prepared: P,
}
pub struct MembershipBefore {
    pub membership: CurrentMembership,
    pub base_id: Option<u64>,
    pub account_key: u32,
    pub consumed_letter:Option<super::militia::ConsumedLetter>,
    /// Headquarters of the corporation being left and the one being joined.
    pub hq_id: Option<u64>,
    pub new_hq_id: Option<u64>,
}
fn corporation_hq(tx:&Transaction<'_>,corporation:i64)->Result<Option<u64>> {
    let hq:Option<Option<i64>>=tx.prepare_cached("SELECT station_id FROM player_corporations WHERE corporation_id=?1
         UNION ALL SELECT stationID FROM static_cache_2800006 WHERE corporationID=?1 LIMIT 1")?.query_row([corporation],|r|r.get(0)).optional()?;
    Ok(hq.flatten().map(|id|id as u64))
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE corporation_membership_events(
        operation BLOB PRIMARY KEY CHECK(typeof(operation)='blob' AND length(operation)=16),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        from_corporation INTEGER NOT NULL CHECK(from_corporation>0),
        to_corporation INTEGER NOT NULL CHECK(to_corporation>0),
        old_context_revision INTEGER NOT NULL CHECK(old_context_revision>0),
        new_context_revision INTEGER NOT NULL CHECK(new_context_revision=old_context_revision+1),
        occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0),
        UNIQUE(character_id,new_context_revision));
      CREATE TRIGGER corporation_membership_events_no_update BEFORE UPDATE ON corporation_membership_events
        BEGIN SELECT RAISE(ABORT,'membership event immutable'); END;
      CREATE TRIGGER corporation_membership_events_no_delete BEFORE DELETE ON corporation_membership_events
        BEGIN SELECT RAISE(ABORT,'membership event immutable'); END;")?;
    Ok(())
}

impl Storage {
    /// Militia admission and rank changes share the membership transaction.
    pub fn enlist_in_militia<P, F>(&self, request: MembershipRequest, faction:u64, letter:Option<u64>, prepare:F)
        -> Result<MembershipExecution<P>>
    where P: TransitionPublication,
          F: FnOnce(&CharacterStateSnapshot, &MembershipBefore, &CurrentMembership) -> Result<P> + Send + 'static {
        self.commit_corporation_membership(request,
            move |tx,before| super::militia::admit_enlistment(tx,before,request.destination_corporation_id,faction,letter,request.now_filetime),
            prepare,None)
    }
    pub fn retire_from_militia<P,F>(&self,request:MembershipRequest,prepare:F)
        -> Result<MembershipExecution<P>>
    where P:TransitionPublication,
          F:FnOnce(&CharacterStateSnapshot,&MembershipBefore,&CurrentMembership)->Result<P>+Send+'static {
        self.commit_corporation_membership(request,
            move |tx,before|{super::militia::admit_retirement(tx,before,request.destination_corporation_id)?;Ok(None)},prepare,None)
    }
    /// The last member resigning closes the corporation as they leave it.
    pub fn dissolve_corporation<P,F>(&self,request:MembershipRequest,prepare:F)
        -> Result<MembershipExecution<P>>
    where P:TransitionPublication,
          F:FnOnce(&CharacterStateSnapshot,&MembershipBefore,&CurrentMembership)->Result<P>+Send+'static {
        self.commit_corporation_membership(request,move |tx,before|{
            let corporation=before.corporation_id as i64;
            let others:i64=tx.prepare_cached("SELECT COUNT(*) FROM current_corporation_memberships WHERE corporation_id=?1 AND character_id<>?2")?.query_row(params![corporation,before.character_id as i64],|r|r.get(0))?;
            let in_alliance:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM corporation_affiliations WHERE corporation_id=?1 AND alliance_id IS NOT NULL)")?.query_row([corporation],|r|r.get(0))?;
            if others>0 {return Err(Error::Refused("CrpDestroyNonEmptyCorpWarning"));}
            if in_alliance {return Err(Error::Refused("CanNotDestroyCorpInAlliance"));}
            tx.prepare_cached("UPDATE player_corporations SET deleted=1,ceo_id=NULL WHERE corporation_id=?1")?.execute([corporation])?;
            // A closed corporation's applications to alliances and its shares die with it.
            tx.prepare_cached("DELETE FROM alliance_applications WHERE corporation_id=?1")?.execute([corporation])?;
            tx.prepare_cached("DELETE FROM corporation_shares WHERE corporation_id=?1")?.execute([corporation])?;
            for event in [17,13,14] {
                tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![before.character_id as i64,corporation,event,request.now_filetime as i64])?;
            }
            Ok(None)
        },prepare,None)
    }
    /// Whether this pilot is the CEO and the only member left.
    pub fn is_sole_ceo(&self,character:u64,corporation:i64)->Result<bool> {
        let character=id(character)?;
        self.read(move |conn|{
            Ok(conn.prepare_cached("SELECT p.ceo_id=?1 AND (SELECT COUNT(*) FROM current_corporation_memberships m WHERE m.corporation_id=?2)=1
                FROM player_corporations p WHERE p.corporation_id=?2")?.query_row(params![character,corporation],|r|r.get::<_,bool>(0)).optional()?.unwrap_or(false))
        })
    }
    /// The NPC corporation a pilot falls back to: the target bloodline table's own.
    pub fn bloodline_corporation(&self,bloodline:u64)->Result<u64> {
        let bloodline=id(bloodline)?;
        self.read(move |conn|{
            let found:Option<i64>=conn.prepare_cached("SELECT b.corporationID FROM static_cache_3200002 b
                JOIN static_cache_2800006 c ON c.corporationID=b.corporationID WHERE b.bloodlineID=?1 AND c.deleted=0")?.query_row([bloodline],|r|r.get(0)).optional()?;
            found.filter(|id|*id>0).map(|id|id as u64).ok_or(Error::IncompleteCharacterProfile)
        })
    }
    /// Leave a player corporation for the pilot's NPC corporation. The caller has already
    /// checked `can_leave_corporation`, and the transaction checks the stasis rule again.
    pub fn quit_corporation<P,F>(&self,request:MembershipRequest,prepare:F)
        -> Result<MembershipExecution<P>>
    where P:TransitionPublication,
          F:FnOnce(&CharacterStateSnapshot,&MembershipBefore,&CurrentMembership)->Result<P>+Send+'static {
        self.commit_corporation_membership(request,move |tx,before|{
            if crate::player_corporations::quit_refusal(tx,before.character_id as i64)?.is_some() {
                return Err(Error::Refused("CrpCantQuitNotInStasis"));
            }
            tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,14,?3)")?.execute(params![before.character_id as i64,before.corporation_id as i64,request.now_filetime as i64])?;
            Ok(None)
        },prepare,None)
    }
    /// The governing join/enlistment policy must be admitted by its owning domain.
    /// Destination affiliation must already exist as canonical, verified authority.
    /// This shared path clears the old corporation's privileges on every join.
    pub(super) fn commit_corporation_membership<P, F, A>(
        &self, request: MembershipRequest, authorize: A, prepare: F, granted: Option<CorporationRoles>,
    ) -> Result<MembershipExecution<P>>
    where P: TransitionPublication,
          A: FnOnce(&Transaction<'_>, &CharacterStateSnapshot) -> Result<Option<super::militia::ConsumedLetter>> + Send + 'static,
          F: FnOnce(&CharacterStateSnapshot, &MembershipBefore, &CurrentMembership) -> Result<P> + Send + 'static,
    {
        let resources = self.publication_resources()?;
        let (profile, token, prepared) = self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (account, character, destination, now) = (
                id(request.account_id)?, id(request.character_id)?,
                id(request.destination_corporation_id)?, id(request.now_filetime)?);
            let before = characters::snapshot_in_transaction(&tx, account, character)?;
            if before.context_revision != request.expected_context_revision
                || before.data_revision != request.expected_data_revision
                || before.delete_prepare_time.is_some_and(|v| v>0)
                || before.corporation_id == request.destination_corporation_id {
                return Err(Error::Conflict("corporation transition context changed"));
            }
            let membership = character_services::membership_in_transaction(&tx, character)?;
            if now <= id(membership.start_filetime)? {
                return Err(Error::Invalid("membership time must advance"));
            }
            let metadata: Option<(Option<i64>, u32)> = tx.prepare_cached("SELECT base_id,account_key FROM corporation_member_metadata
                 WHERE character_id=?1 AND corporation_id=?2 AND membership_start_filetime=?3")?.query_row(params![character,id(membership.corporation_id)?,id(membership.start_filetime)?],
                |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
            let (base_id, account_key) = metadata.ok_or(Error::IncompleteCharacterProfile)?;
            let base_id = base_id.map(u64::try_from).transpose()
                .map_err(|_| Error::Integrity("negative corporation base".into()))?;
            let consumed_letter=authorize(&tx,&before)?;
            // Founding a corporation creates this inside `authorize`.
            let affiliation: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM corporation_affiliations WHERE corporation_id=?1)")?.query_row([destination], |r| r.get(0))?;
            if !affiliation { return Err(Error::IncompleteCharacterProfile); }
            let hq_id=corporation_hq(&tx,id(membership.corporation_id)?)?;
            let new_hq_id=corporation_hq(&tx,destination)?;
            let old = MembershipBefore { membership, base_id, account_key, consumed_letter, hq_id, new_hq_id };
            move_membership(&tx, character, id(before.corporation_id)?, destination, now, granted.unwrap_or_default())?;
            let after = characters::snapshot_in_transaction(&tx, account, character)?;
            if after.context_revision != before.context_revision.checked_add(1)
                .ok_or(Error::Invalid("corporation context overflow"))?
                || after.data_revision <= before.data_revision
                || after.ship_item_id != before.ship_item_id || after.station_id != before.station_id {
                return Err(Error::Integrity("corporation transition changed unrelated context".into()));
            }
            let membership = character_services::membership_in_transaction(&tx, character)?;
            tx.prepare_cached("INSERT INTO corporation_membership_events VALUES(?1,?2,?3,?4,?5,?6,?7)")?.execute(params![request.operation.as_slice(),character,id(before.corporation_id)?,destination,
                        id(before.context_revision)?,id(after.context_revision)?,now])?;
            let mut prepared = prepare(&after, &old, &membership)?;
            let fence = super::character_publication::fence_in_transaction(&tx, character, resources)?;
            tx.commit()?;
            prepared.committed();
            Ok((after, fence.committed(), prepared))
        })?;
        Ok(MembershipExecution { profile, publication: self.publication_guard(token), prepared })
    }
}

/// The one membership move every corporation change makes, whoever's session acts:
/// the new membership, cleared member metadata and the corporation chat channel.
/// Existing membership triggers create the employment event and advance context
/// exactly once. Never modify the immutable creation profile.
pub(super) fn move_membership(
    tx: &Transaction<'_>, character: i64, from: i64, destination: i64, now: i64, roles: CorporationRoles,
) -> Result<()> {
    tx.prepare_cached("UPDATE current_corporation_memberships SET corporation_id=?2,
                start_filetime=?3,title='',role_masks=?4 WHERE character_id=?1")?.execute(params![character,destination,now,roles.encode().as_slice()])?;
    tx.prepare_cached("UPDATE corporation_member_metadata SET corporation_id=?2,
                membership_start_filetime=?3,division_id=NULL,squadron_id=NULL,
                base_id=NULL,title_mask=zeroblob(8),block_roles=0,policy_version=2,
                account_key=?4 WHERE character_id=?1")?.execute(params![character,destination,now,crucysian_domain::ids::MASTER_ACCOUNT_KEY])?;
    super::chat::move_corporation_channel(tx, character, from, destination, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{fixture, command};
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    struct Publication(Arc<AtomicBool>);
    impl TransitionPublication for Publication {
        fn committed(&mut self) { self.0.store(true, Ordering::Release); }
    }
    #[test]
    fn membership_history_metadata_and_publication_commit_or_rollback_together() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("membership.sqlite"))?;
        let made = db.create_character_transaction(command(1, "Member Pilot", 118))?;
        db.call(|conn| {
            conn.prepare_cached("INSERT INTO corporation_affiliations VALUES(55,NULL,NULL,NULL,1)")?.execute([])?;
            // Headquarters lookups read the client's NPC corporation table.
            conn.execute_batch("CREATE TABLE IF NOT EXISTS static_cache_2800006(corporationID INTEGER, stationID INTEGER, deleted INTEGER)")?;
            Ok(())
        })?;
        let before = db.character_state_snapshot(1, made.character_id)?;
        let request = MembershipRequest { operation: [4;16], account_id:1,
            character_id:made.character_id, expected_context_revision:before.context_revision,
            expected_data_revision:before.data_revision, destination_corporation_id:55,
            now_filetime:before.created_filetime+10 };
        let failed = db.commit_corporation_membership::<Publication,_,_>(request, |_,_|Ok(None),
            |_,_,_| Err(Error::Invalid("injected admission failure")), None);
        assert!(matches!(failed, Err(Error::Invalid("injected admission failure"))), "{:?}", failed.as_ref().err());
        assert_eq!(db.character_state_snapshot(1, made.character_id)?, before);
        let armed = Arc::new(AtomicBool::new(false)); let flag = Arc::clone(&armed);
        let execution = db.commit_corporation_membership(request, |_,_|Ok(None), move |profile, old, new| {
            assert_eq!(old.membership.corporation_id, before.corporation_id);
            assert_eq!(profile.corporation_id, new.corporation_id);
            Ok(Publication(flag))
        }, None)?;
        assert!(armed.load(Ordering::Acquire));
        let after = execution.profile.clone();
        assert_eq!(after.corporation_id,55);
        assert_eq!(after.context_revision,request.expected_context_revision+1);
        assert_eq!(after.ship_item_id,before.ship_item_id);
        drop(execution);
        let history = db.employment_history_snapshot(1,made.character_id,after.context_revision,made.character_id)?;
        assert_eq!(history.entries[0].corporation_id,55);
        assert_eq!(history.entries.len(),2);
        let member = db.corporation_member_snapshot(1,made.character_id,after.context_revision,made.character_id)?;
        assert_eq!(member.membership.corporation_id,55);
        assert_eq!(member.membership.roles,CorporationRoles::default());
        db.shutdown()?;
        Ok(())
    }
}
