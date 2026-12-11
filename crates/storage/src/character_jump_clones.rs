//! Dormant jump-clone records, distinct from the active medical clone.
//! Station installation checks skills and standings, charges the genuine fee and
//! reserves notifications before commit. Clone travel waits for space/session
//! transfer; the dormant clone and its implant custody are already authoritative.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    inventory::{self, InventoryItem},
    universe,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub struct JumpClone {
    pub clone_id: u64,
    pub location_id: u64,
}
pub struct JumpCloneSnapshot {
    pub profile: CharacterStateSnapshot,
    pub clones: Vec<JumpClone>,
    pub implants: Vec<(u64, InventoryItem)>,
    pub last_jump: Option<u64>,
}
/// Infomorph Psychology: one jump clone per level.
const SKILL_INFOMORPH_PSYCHOLOGY: i64 = 24242;
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE jump_clone_origins(
       character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
       created_filetime INTEGER NOT NULL CHECK(created_filetime>0),
       initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>=created_filetime),
       origin_kind INTEGER NOT NULL CHECK(origin_kind IN(1,2)),
       policy_version INTEGER NOT NULL CHECK(policy_version=1),
       last_jump INTEGER CHECK(last_jump IS NULL OR last_jump>0));
     CREATE TABLE jump_clone_records(
       clone_id INTEGER PRIMARY KEY REFERENCES world_ids(id),
       character_id INTEGER NOT NULL REFERENCES jump_clone_origins(character_id),
       location_id INTEGER NOT NULL CHECK(location_id>0),
       destroyed INTEGER NOT NULL CHECK(destroyed IN(0,1)));
     CREATE TRIGGER jump_clone_origin_no_replace BEFORE INSERT ON jump_clone_origins
       WHEN EXISTS(SELECT 1 FROM jump_clone_origins WHERE character_id=NEW.character_id)
       BEGIN SELECT RAISE(ABORT,'jump clone origin cannot be replaced'); END;
     CREATE TRIGGER jump_clone_origin_immutable BEFORE UPDATE ON jump_clone_origins
       WHEN NEW.character_id<>OLD.character_id OR NEW.created_filetime<>OLD.created_filetime
        OR NEW.initialized_filetime<>OLD.initialized_filetime OR NEW.origin_kind<>OLD.origin_kind
        OR NEW.policy_version<>OLD.policy_version OR NEW.last_jump IS NOT OLD.last_jump
       BEGIN SELECT RAISE(ABORT,'jump transitions are not implemented'); END;
     CREATE TRIGGER jump_clone_origin_no_delete BEFORE DELETE ON jump_clone_origins
       BEGIN SELECT RAISE(ABORT,'jump clone origin is immutable'); END;
     CREATE UNIQUE INDEX jump_clone_active_location ON jump_clone_records(character_id,location_id) WHERE destroyed=0;
     CREATE TRIGGER jump_clone_insert_revision AFTER INSERT ON jump_clone_records
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
     CREATE TRIGGER jump_clone_immutable BEFORE UPDATE ON jump_clone_records
       WHEN NEW.clone_id<>OLD.clone_id OR NEW.character_id<>OLD.character_id OR NEW.location_id<>OLD.location_id
         OR OLD.destroyed<>0 OR NEW.destroyed<>1
       BEGIN SELECT RAISE(ABORT,'invalid jump clone transition'); END;
     CREATE TRIGGER jump_clone_no_delete BEFORE DELETE ON jump_clone_records
       BEGIN SELECT RAISE(ABORT,'jump clone identities are retained'); END;
     CREATE TRIGGER jump_clone_revision AFTER UPDATE OF destroyed ON jump_clone_records
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;")?;
    Ok(())
}
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    let valid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s USING(character_id)
       WHERE p.character_id=?1 AND p.created_filetime=?2 AND s.initialized_filetime=?2 AND s.policy_version=1
       AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.character_id=?1))")?.query_row(params![character,created],|r|r.get(0))?;
    if character <= 0 || created <= 0 || !valid {
        return Err(Error::Invalid("jump clone origin is not genuine creation"));
    }
    tx.prepare_cached("INSERT INTO jump_clone_origins VALUES(?1,?2,?2,1,1,NULL)")?.execute(params![character, created],
    )?;
    Ok(())
}
fn checked_origin(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    revision: i64,
) -> Result<(CharacterStateSnapshot, Option<u64>)> {
    let profile = characters::snapshot_in_transaction(tx, account, character)?;
    if profile.context_revision != revision as u64
        || profile.delete_prepare_time.is_some_and(|x| x > 0)
    {
        return Err(Error::Conflict("jump clone selection changed"));
    }
    let origin:Option<(i64,i64,i64,i64,Option<i64>)>=tx.prepare_cached("SELECT created_filetime,initialized_filetime,origin_kind,policy_version,last_jump FROM jump_clone_origins WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let (created, initialized, kind, policy, last) =
        origin.ok_or(Error::IncompleteCharacterProfile)?;
    if created != id(profile.created_filetime)?
        || initialized < created
        || !matches!(kind, 1 | 2)
        || policy != 1
        || (kind == 1 && initialized != created)
        || last.is_some_and(|v| v <= 0)
    {
        return Err(Error::Integrity("invalid jump clone origin".into()));
    }
    Ok((profile, last.map(|v| v as u64)))
}
impl Storage {
    /// Station installation is one transaction: skill/standing admission, fee,
    /// durable identity and notification reservation either all commit or none do.
    pub fn install_station_jump_clone<P, F>(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        now: u64,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(u64, i64) -> Result<P> + Send + 'static,
    {
        let (account, character, revision, now) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(now)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (profile,_)=checked_origin(&tx,account,character,revision)?;
            // One clone per Infomorph Psychology level; refusals are the client's own messages.
            let skill=super::player_corporations::skill_level(&tx,character,SKILL_INFOMORPH_PSYCHOLOGY)?;
            if skill<=0 { return Err(Error::Refused("JumpCharStoringMaxClonesNone")); }
            let count:i64=tx.prepare_cached("SELECT count(*) FROM jump_clone_records WHERE character_id=?1 AND destroyed=0")?.query_row([character],|r|r.get(0))?;
            if count>=skill { return Err(Error::JumpCloneLimit { have: count, max: skill }); }
            let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM jump_clone_records WHERE character_id=?1 AND location_id=?2 AND destroyed=0)")?.query_row(params![character,id(profile.docked_station()?)?],|r|r.get(0))?;
            if exists { return Err(Error::Refused("JumpAlreadyHaveStationClone")); }
            let owner:i64=tx.prepare_cached("SELECT ownerID FROM static_npcStations WHERE stationID=?1")?.query_row([id(profile.docked_station()?)?],|r|r.get(0))?;
            let personal:f64=tx.prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?.query_row(params![character,owner],|r|r.get(0)).optional()?.unwrap_or(0.0);
            let corporate:Option<f64>=tx.prepare_cached("SELECT AVG(s.standing) FROM character_npc_standings s JOIN current_corporation_memberships m USING(character_id) WHERE m.corporation_id=?1 AND s.from_id=?2 AND m.start_filetime<=?3")?.query_row(params![id(profile.corporation_id)?,owner,now-7*864_000_000_000],|r|r.get(0))?;
            if personal.max(corporate.unwrap_or(0.0))<8.0 { return Err(Error::Invalid("jump clone requires standing 8")); }
            let balance=super::wallet_ledger::post_service_payment(&tx,&profile,super::wallet_ledger::ServicePayment {
                ref_type:55,owner_to:owner,reference_id:Some(id(profile.docked_station()?)?),amount_minor:10_000_000,occurred_filetime:now,
            })?;
            let check=characters::StaticIdCheck::load(&tx)?;
            let clone=characters::allocate_skill_item(&tx,&check)?;
            // The allocator only advances the item sequence; an item row reserves its world
            // ID by trigger, and a clone has no item row, so it reserves its own. A clone ID
            // lives in the item space (its implants are located in it): our reading.
            tx.prepare_cached("INSERT INTO world_ids VALUES(?1,'item')")?.execute([clone])?;
            tx.prepare_cached("INSERT INTO jump_clone_records VALUES(?1,?2,?3,0)")?.execute(params![clone,character,id(profile.docked_station()?)?])?;
            let reservation=prepare(clone as u64,balance)?;
            tx.commit()?; Ok(reservation)
        })
    }
    /// Destroy a dormant clone and its implants through the same audited item
    /// lifecycle as unplugging. Publication is admitted before commit.
    pub fn destroy_empty_jump_clone<P, F>(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        clone_id: u64,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce() -> Result<P> + Send + 'static,
    {
        let (account, character, revision, clone) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(clone_id)?,
        );
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (profile,_) = checked_origin(&tx, account, character, revision)?;
            let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM jump_clone_records WHERE clone_id=?1 AND character_id=?2 AND destroyed=0)")?.query_row(params![clone, character], |r| r.get(0),
            )?;
            if !exists { return Err(Error::NotFound); }
            let implants: Vec<i64> = {
                let mut q=tx.prepare_cached("SELECT id FROM items WHERE location_id=?1 ORDER BY id LIMIT 11")?;
                q.query_map([clone],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            if implants.len()>10 { return Err(Error::Integrity("clone implant bound".into())); }
            let now=crucysian_domain::clock::filetime_now().map_err(|_|Error::Invalid("clone clock"))?;
            for implant in implants {
                super::inventory_trash::destroy_clone_implant(&tx,&profile,implant as u64,clone as u64,now)?;
            }
            if tx.prepare_cached("UPDATE jump_clone_records SET destroyed=1 WHERE clone_id=?1 AND character_id=?2 AND destroyed=0")?.execute(params![clone, character],
            )? != 1 {
                return Err(Error::Conflict("jump clone changed"));
            }
            let publication = prepare()?;
            tx.commit()?;
            Ok(publication)
        })
    }

    /// Explicit pre-listener recovery only for audited local-created characters.
    pub fn initialize_jump_clone_origins(&self) -> Result<usize> {
        let now = id(crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("jump clone origin clock"))?)?;
        self.call(move |conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "jump_clone_origins")?;
            universe::require_empty_new_universe(&tx)?;
            let missing:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN jump_clone_origins i ON i.character_id=c.id WHERE i.character_id IS NULL)")?.query_row([covered_through],|r|r.get(0))?;
            if !missing {crate::startup_coverage::cover_characters(&tx, "jump_clone_origins")?; tx.commit()?;return Ok(0);}
            let any:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM jump_clone_records)")?.query_row([],|r|r.get(0))?;
            if any{return Err(Error::Conflict("jump clone recovery found existing clones"));}
            let invalid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?2) c
                LEFT JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id
                LEFT JOIN character_profiles p ON p.character_id=c.id
                LEFT JOIN character_service_initializations s ON s.character_id=c.id
                WHERE cr.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL
                  OR cr.ship_item_id<>p.ship_item_id OR cr.name<>c.name COLLATE NOCASE
                  OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1 OR p.created_filetime>?1)")?.query_row(rusqlite::params![now, covered_through],|r|r.get(0))?;
            if invalid{return Err(Error::Conflict("unexplained jump clone origin"));}
            let count=tx.prepare_cached("INSERT INTO jump_clone_origins
                SELECT p.character_id,p.created_filetime,?1,2,1,NULL FROM (SELECT * FROM character_profiles WHERE character_id>?2) p
                WHERE NOT EXISTS(SELECT 1 FROM jump_clone_origins i WHERE i.character_id=p.character_id)")?.execute(rusqlite::params![now, covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "jump_clone_origins")?; tx.commit()?;Ok(count)
        })
    }
    pub fn jump_clone_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
    ) -> Result<JumpCloneSnapshot> {
        let (account, character, revision) =
            (id(account_id)?, id(character_id)?, id(context_revision)?);
        self.read(move |conn|{
            let tx=conn.transaction()?;
            let (profile,last_jump)=checked_origin(&tx,account,character,revision)?;
            let mut clones=Vec::new();
            {
                let mut stmt=tx.prepare_cached("SELECT clone_id,location_id FROM jump_clone_records WHERE character_id=?1 AND destroyed=0 ORDER BY clone_id LIMIT 33")?;
                let mut rows=stmt.query([character])?;
                while let Some(row)=rows.next()?{
                    if clones.len()==32{return Err(Error::Invalid("jump clone count exceeds bound"));}
                    let (clone,location):(i64,i64)=(row.get(0)?,row.get(1)?);
                    if clone<=0 || location<=0{return Err(Error::Integrity("invalid jump clone".into()));}
                    clones.push(JumpClone{clone_id:clone as u64,location_id:location as u64});
                }
            }
            let mut implants=Vec::new();
            for clone in &clones {
                let clone_id=id(clone.clone_id)?;
                let foreign:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1 AND owner_id<>?2)")?.query_row(params![clone_id,character],|r|r.get(0))?;
                if foreign{return Err(Error::Integrity("foreign dormant-clone item".into()));}
                let mut stmt=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?2 ORDER BY i.id LIMIT 11")?;
                let mut rows=stmt.query(params![character,clone_id])?;
                let mut count=0;
                while let Some(row)=rows.next()?{
                    if count==10{return Err(Error::Invalid("dormant clone implant limit"));}
                    let item=inventory::decode_item(row,character as u64,clone.clone_id)?;
                    if item.flag_id!=89 || item.encoded_singleton!=1 || item.item.quantity!=1 {return Err(Error::Integrity("invalid dormant clone implant custody".into()));}
                    implants.push((clone.clone_id,item));count+=1;
                }
            }
            tx.commit()?;Ok(JumpCloneSnapshot{profile,clones,implants,last_jump})
        })
    }
}
