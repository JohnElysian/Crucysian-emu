//! Creation-origin employment and security transaction histories.
//! The explicit docked recovery path is valid only for a reviewed local world
//! where neither corporation transfers nor security mutations have been enabled.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    map_history::{self, HistorySource},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE employment_history_origins(character_id INTEGER PRIMARY KEY REFERENCES characters(id), created INTEGER NOT NULL CHECK(created>0), complete INTEGER NOT NULL CHECK(complete IN(0,1)));
      CREATE TABLE employment_history(character_id INTEGER NOT NULL REFERENCES employment_history_origins(character_id), corporation_id INTEGER NOT NULL CHECK(corporation_id>0), start_date INTEGER NOT NULL CHECK(start_date>0), PRIMARY KEY(character_id,start_date));
      CREATE TABLE security_history_origins(character_id INTEGER PRIMARY KEY REFERENCES characters(id), created INTEGER NOT NULL CHECK(created>0), complete INTEGER NOT NULL CHECK(complete IN(0,1)));
      CREATE TABLE standing_history_origins(character_id INTEGER PRIMARY KEY REFERENCES characters(id), created INTEGER NOT NULL CHECK(created>0), complete INTEGER NOT NULL CHECK(complete IN(0,1)));
      CREATE TABLE security_history(event_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL REFERENCES security_history_origins(character_id), from_id INTEGER NOT NULL CHECK(from_id>10000 AND from_id<90000000), event_time INTEGER NOT NULL CHECK(event_time>0), event_type INTEGER NOT NULL CHECK(event_type>0), modification REAL NOT NULL, old_rating REAL NOT NULL, new_rating REAL NOT NULL, int_1 INTEGER, int_2 INTEGER, int_3 INTEGER, message TEXT NOT NULL CHECK(length(message)<=4000));
      CREATE INDEX security_history_owner ON security_history(character_id,event_id DESC);
      CREATE TABLE security_history_permits(character_id INTEGER PRIMARY KEY REFERENCES characters(id));
      CREATE TRIGGER employment_no_delete BEFORE DELETE ON employment_history BEGIN SELECT RAISE(ABORT,'employment history immutable'); END;
      CREATE TRIGGER employment_no_update BEFORE UPDATE ON employment_history BEGIN SELECT RAISE(ABORT,'employment history immutable'); END;
      CREATE TRIGGER employment_insert_current BEFORE INSERT ON employment_history WHEN NOT EXISTS(SELECT 1 FROM employment_history_origins o JOIN current_corporation_memberships m ON m.character_id=o.character_id WHERE o.character_id=NEW.character_id AND o.complete=1 AND NEW.start_date>=o.created AND m.corporation_id=NEW.corporation_id AND m.start_filetime=NEW.start_date) BEGIN SELECT RAISE(ABORT,'employment event must match current membership'); END;
      CREATE TRIGGER security_no_delete BEFORE DELETE ON security_history BEGIN SELECT RAISE(ABORT,'security history immutable'); END;
      CREATE TRIGGER security_no_update BEFORE UPDATE ON security_history BEGIN SELECT RAISE(ABORT,'security history immutable'); END;
      CREATE TRIGGER employment_origin_no_delete BEFORE DELETE ON employment_history_origins BEGIN SELECT RAISE(ABORT,'employment origin immutable'); END;
      CREATE TRIGGER standing_origin_no_delete BEFORE DELETE ON standing_history_origins BEGIN SELECT RAISE(ABORT,'standing origin immutable'); END;
      CREATE TRIGGER standing_origin_no_replace BEFORE INSERT ON standing_history_origins WHEN EXISTS(SELECT 1 FROM standing_history_origins WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'standing origin cannot be replaced'); END;
      CREATE TRIGGER standing_origin_change BEFORE UPDATE ON standing_history_origins WHEN NEW.character_id<>OLD.character_id OR NEW.created<>OLD.created OR NEW.complete>OLD.complete BEGIN SELECT RAISE(ABORT,'standing origin immutable'); END;
      CREATE TRIGGER standing_unjournaled_insert AFTER INSERT ON character_npc_standings WHEN NOT EXISTS(SELECT 1 FROM security_history_permits WHERE character_id=NEW.character_id) BEGIN UPDATE standing_history_origins SET complete=0 WHERE character_id=NEW.character_id AND complete=1; END;
      CREATE TRIGGER standing_unjournaled_update AFTER UPDATE ON character_npc_standings WHEN NOT EXISTS(SELECT 1 FROM security_history_permits WHERE character_id=OLD.character_id) BEGIN UPDATE standing_history_origins SET complete=0 WHERE character_id=OLD.character_id AND complete=1; END;
      CREATE TRIGGER standing_unjournaled_delete AFTER DELETE ON character_npc_standings WHEN NOT EXISTS(SELECT 1 FROM security_history_permits WHERE character_id=OLD.character_id) BEGIN UPDATE standing_history_origins SET complete=0 WHERE character_id=OLD.character_id AND complete=1; END;
      CREATE TRIGGER security_origin_no_delete BEFORE DELETE ON security_history_origins BEGIN SELECT RAISE(ABORT,'security origin immutable'); END;
      CREATE TRIGGER employment_origin_no_replace BEFORE INSERT ON employment_history_origins WHEN EXISTS(SELECT 1 FROM employment_history_origins WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'employment origin cannot be replaced'); END;
      CREATE TRIGGER security_origin_no_replace BEFORE INSERT ON security_history_origins WHEN EXISTS(SELECT 1 FROM security_history_origins WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'security origin cannot be replaced'); END;
      CREATE TRIGGER employment_no_replace BEFORE INSERT ON employment_history WHEN EXISTS(SELECT 1 FROM employment_history WHERE character_id=NEW.character_id AND start_date=NEW.start_date) BEGIN SELECT RAISE(ABORT,'employment record cannot be replaced'); END;
      CREATE TRIGGER security_no_replace BEFORE INSERT ON security_history WHEN EXISTS(SELECT 1 FROM security_history WHERE event_id=NEW.event_id) BEGIN SELECT RAISE(ABORT,'security record cannot be replaced'); END;
      CREATE TRIGGER employment_origin_change BEFORE UPDATE ON employment_history_origins WHEN NEW.character_id<>OLD.character_id OR NEW.created<>OLD.created OR NEW.complete>OLD.complete BEGIN SELECT RAISE(ABORT,'employment origin immutable'); END;
      CREATE TRIGGER security_origin_change BEFORE UPDATE ON security_history_origins WHEN NEW.character_id<>OLD.character_id OR NEW.created<>OLD.created OR NEW.complete>OLD.complete BEGIN SELECT RAISE(ABORT,'security origin immutable'); END;
      CREATE TRIGGER employment_new_membership BEFORE UPDATE OF corporation_id,start_filetime ON current_corporation_memberships
        WHEN EXISTS(SELECT 1 FROM employment_history_origins WHERE character_id=OLD.character_id AND complete=1)
          AND (NEW.corporation_id<>OLD.corporation_id OR NEW.start_filetime<>OLD.start_filetime)
          AND (NEW.corporation_id=OLD.corporation_id OR NEW.start_filetime<=OLD.start_filetime)
        BEGIN SELECT RAISE(ABORT,'employment transfer requires new corporation and later start'); END;
      CREATE TRIGGER employment_transfer AFTER UPDATE OF corporation_id,start_filetime ON current_corporation_memberships
        WHEN EXISTS(SELECT 1 FROM employment_history_origins WHERE character_id=OLD.character_id AND complete=1)
          AND NEW.corporation_id<>OLD.corporation_id
        BEGIN INSERT INTO employment_history VALUES(NEW.character_id,NEW.corporation_id,NEW.start_filetime); END;
      CREATE TRIGGER employment_membership_removed BEFORE DELETE ON current_corporation_memberships
        WHEN EXISTS(SELECT 1 FROM employment_history_origins WHERE character_id=OLD.character_id AND complete=1)
        BEGIN SELECT RAISE(ABORT,'employment requires a current membership'); END;
      CREATE TRIGGER security_unjournaled AFTER UPDATE OF rating ON character_security
        WHEN NEW.rating<>OLD.rating AND NOT EXISTS(SELECT 1 FROM security_history_permits WHERE character_id=OLD.character_id)
        BEGIN UPDATE security_history_origins SET complete=0 WHERE character_id=OLD.character_id AND complete=1; END;
      CREATE TRIGGER security_event_revision AFTER INSERT ON security_history BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER employment_event_revision AFTER INSERT ON employment_history BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
    "#)?;
    Ok(())
}

/// Called from the actual character creation transaction after service state.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    let origin:Option<i64>=tx.prepare_cached("SELECT corporation_id FROM current_corporation_memberships WHERE character_id=?1 AND start_filetime=?2")?.query_row(params![character,created],|r|r.get(0)).optional()?;
    let corp = origin.ok_or(Error::IncompleteCharacterProfile)?;
    tx.prepare_cached("INSERT INTO employment_history_origins VALUES(?1,?2,1)")?.execute(params![character, created],
    )?;
    tx.prepare_cached("INSERT INTO employment_history VALUES(?1,?2,?3)")?.execute(params![character, corp, created],
    )?;
    tx.prepare_cached("INSERT INTO security_history_origins VALUES(?1,?2,1)")?.execute(params![character, created],
    )?;
    tx.prepare_cached("INSERT INTO standing_history_origins VALUES(?1,?2,1)")?.execute(params![character, created],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Employment {
    pub corporation_id: u64,
    pub start_date: u64,
}
pub struct EmploymentSnapshot {
    pub caller: CharacterStateSnapshot,
    pub target: CharacterStateSnapshot,
    pub entries: Vec<Employment>,
}
#[derive(Debug, Clone)]
pub struct SecurityEvent {
    pub from_id: u64,
    pub event_id: u64,
    pub occurred: u64,
    pub event_type: u32,
    pub modification: f64,
    pub int_1: Option<u64>,
    pub int_2: Option<u64>,
    pub int_3: Option<u64>,
    pub message: String,
}
pub struct SecuritySnapshot {
    pub profile: CharacterStateSnapshot,
    pub events: Vec<SecurityEvent>,
}
pub struct StandingChange {
    pub from_id: u32,
    pub change: SecurityChange,
}
pub struct SecurityChange {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_revision: u64,
    pub occurred: u64,
    pub event_type: u32,
    pub new_rating: f64,
    pub modification: f64,
    pub int_1: Option<u64>,
    pub int_2: Option<u64>,
    pub int_3: Option<u64>,
    pub message: String,
}

/// One crime's loss of security status, or of a faction's standing. `modification` is
/// the client's own number for a standing change (`OnStandingsModified`, 00063:60-70):
/// a negative one moves the rating that fraction of its way down to -10.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct SecurityLoss {
    pub character_id: u64,
    /// The faction that thinks less of the pilot; None: CONCORD (security status).
    pub faction: Option<u64>,
    pub occurred: u64,
    pub event_type: u32,
    pub modification: f64,
    /// The victim's owner, the solar system, and the victim's ship type: what the
    /// security log prints (00920:317-346).
    pub victim: u64,
    pub solar_system_id: u64,
    pub type_id: u32,
}
const LOWEST_RATING: f64 = -10.0;
impl SecurityLoss {
    /// Its victim, place and type as the log keeps them, if it is a loss at all.
    fn check(&self) -> Result<[Option<i64>; 3]> {
        if self.event_type == 0 || self.type_id == 0 || !(self.modification < 0.0 && self.modification >= -1.0) {
            return Err(Error::Invalid("invalid security loss"));
        }
        Ok([Some(id(self.victim)?), Some(id(self.solar_system_id)?), Some(i64::from(self.type_id))])
    }
    fn leaves(&self, rating: f64) -> f64 {
        (rating + (rating - LOWEST_RATING) * self.modification).max(LOWEST_RATING)
    }
}
/// Take a faction's standing from a pilot, and return what it leaves.
pub(crate) fn lose_standing(tx: &Transaction<'_>, loss: &SecurityLoss) -> Result<f64> {
    let ints = loss.check()?;
    let (character, faction) = (id(loss.character_id)?, id(loss.faction.ok_or(Error::Invalid("no faction"))?)?);
    let prior: Option<f64> = tx
        .prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?
        .query_row(params![character, faction], |r| r.get(0))
        .optional()?;
    let old = prior.unwrap_or(0.0);
    let new = loss.leaves(old);
    if new == old {
        return Ok(old);
    }
    tx.prepare_cached("INSERT INTO security_history_permits VALUES(?1)")?.execute([character])?;
    if prior.is_some() {
        tx.prepare_cached("UPDATE character_npc_standings SET standing=?3 WHERE character_id=?1 AND from_id=?2")?
    } else {
        tx.prepare_cached("INSERT INTO character_npc_standings VALUES(?1,?2,?3)")?
    }
    .execute(params![character, faction, new])?;
    let journal: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM standing_history_origins WHERE character_id=?1 AND complete=1)")?
        .query_row([character], |r| r.get(0))?;
    if journal {
        tx.prepare_cached("INSERT INTO security_history(character_id,from_id,event_time,event_type,modification,old_rating,new_rating,int_1,int_2,int_3,message) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'')")?
            .execute(params![character, faction, id(loss.occurred)?, loss.event_type, loss.modification, old, new, ints[0], ints[1], ints[2]])?;
    }
    tx.prepare_cached("DELETE FROM security_history_permits WHERE character_id=?1")?.execute([character])?;
    Ok(new)
}

/// One entry of the CONCORD security log, with the rating it leaves behind.
struct SecurityEntry<'a> {
    occurred: i64,
    event_type: u32,
    modification: f64,
    old: f64,
    new: f64,
    ints: [Option<i64>; 3],
    message: &'a str,
}
/// Change a rating. The permit keeps the rating trigger from calling this change
/// unjournaled; `journal` is false for a pilot whose log was already incomplete.
fn write_rating(tx: &Transaction<'_>, character: i64, entry: &SecurityEntry<'_>, journal: bool) -> Result<()> {
    tx.prepare_cached("INSERT INTO security_history_permits VALUES(?1)")?.execute([character])?;
    tx.prepare_cached("UPDATE character_security SET rating=?2 WHERE character_id=?1")?.execute(params![character, entry.new])?;
    if journal {
        tx.prepare_cached("INSERT INTO security_history(character_id,from_id,event_time,event_type,modification,old_rating,new_rating,int_1,int_2,int_3,message) VALUES(?1,1000125,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?
            .execute(params![character, entry.occurred, entry.event_type, entry.modification, entry.old, entry.new, entry.ints[0], entry.ints[1], entry.ints[2], entry.message])?;
    }
    tx.prepare_cached("DELETE FROM security_history_permits WHERE character_id=?1")?.execute([character])?;
    Ok(())
}

/// Apply a loss inside the same commit as its delivery receipt.
pub(super) fn apply_loss(tx: &Transaction<'_>, loss: &SecurityLoss) -> Result<f64> {
    let (character, occurred) = (id(loss.character_id)?, id(loss.occurred)?);
    if loss.faction.is_some() {
        return lose_standing(tx, loss);
    }
    let ints = loss.check()?;
    let (old, journal): (f64, bool) = tx
        .prepare_cached(
            "SELECT s.rating, EXISTS(SELECT 1 FROM security_history_origins o WHERE o.character_id=s.character_id AND o.complete=1)
             FROM character_security s WHERE s.character_id=?1",
        )?
        .query_row([character], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or(Error::NotFound)?;
    let new = loss.leaves(old);
    if new != old {
        let entry = SecurityEntry { occurred, event_type: loss.event_type, modification: loss.modification, old, new, ints, message: "" };
        write_rating(tx, character, &entry, journal)?;
    }
    Ok(new)
}

impl Storage {
    /// Exclusive reviewed startup only. Attests that this world never enabled
    /// membership transfer or security mutation before these journals existed.
    pub fn initialize_reviewed_docked_character_histories(
        &self,
        source: HistorySource,
    ) -> Result<usize> {
        self.call(move|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "character_histories")?;
            map_history::authority(&tx,source)?; super::combat_history::authority(&tx,source)?;
            let unknown:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN character_creation_receipts r ON r.character_id=c.id AND r.account_id=c.account_id LEFT JOIN character_profiles p ON p.character_id=c.id LEFT JOIN current_corporation_memberships m ON m.character_id=c.id LEFT JOIN character_security s ON s.character_id=c.id WHERE (NOT EXISTS(SELECT 1 FROM employment_history_origins e WHERE e.character_id=c.id) OR NOT EXISTS(SELECT 1 FROM security_history_origins h WHERE h.character_id=c.id)) AND (r.character_id IS NULL OR p.character_id IS NULL OR m.character_id IS NULL OR s.character_id IS NULL OR r.name<>c.name COLLATE NOCASE OR r.ship_item_id<>p.ship_item_id OR (NOT EXISTS(SELECT 1 FROM employment_history_origins e WHERE e.character_id=c.id) AND (m.corporation_id<>p.corporation_id OR m.start_filetime<>p.created_filetime)) OR (NOT EXISTS(SELECT 1 FROM security_history_origins h WHERE h.character_id=c.id) AND s.rating<>0.0)))")?.query_row([covered_through],|r|r.get(0))?;
            if unknown {return Err(Error::Conflict("local character history origin is not pristine"));}
            let missing={let mut q=tx.prepare_cached("SELECT p.character_id,p.created_filetime,m.corporation_id FROM (SELECT * FROM character_profiles WHERE character_id>?1) p JOIN current_corporation_memberships m ON m.character_id=p.character_id WHERE NOT EXISTS(SELECT 1 FROM employment_history_origins i WHERE i.character_id=p.character_id)")?;let rows=q.query_map([covered_through],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;rows};
            let changed=missing.len();for (character,created,corporation) in missing {tx.prepare_cached("INSERT INTO employment_history_origins VALUES(?1,?2,1)")?.execute(params![character,created])?;tx.prepare_cached("INSERT INTO employment_history VALUES(?1,?2,?3)")?.execute(params![character,corporation,created])?;}
            let unknown_standing:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM character_profiles WHERE character_id>?1) p LEFT JOIN character_standings_initializations i ON i.character_id=p.character_id WHERE NOT EXISTS(SELECT 1 FROM standing_history_origins h WHERE h.character_id=p.character_id) AND (i.initialized_filetime IS NULL OR i.initialized_filetime<>p.created_filetime OR EXISTS(SELECT 1 FROM character_npc_standings s WHERE s.character_id=p.character_id)))")?.query_row([covered_through],|r|r.get(0))?;
            if unknown_standing {return Err(Error::Conflict("local standing history origin is not pristine"));}
            tx.prepare_cached("INSERT INTO standing_history_origins SELECT p.character_id,p.created_filetime,1 FROM (SELECT * FROM character_profiles WHERE character_id>?1) p WHERE NOT EXISTS(SELECT 1 FROM standing_history_origins i WHERE i.character_id=p.character_id)")?.execute([covered_through])?;
            tx.prepare_cached("INSERT INTO security_history_origins SELECT p.character_id,p.created_filetime,1 FROM (SELECT * FROM character_profiles WHERE character_id>?1) p WHERE NOT EXISTS(SELECT 1 FROM security_history_origins i WHERE i.character_id=p.character_id)")?.execute([covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "character_histories")?; tx.commit()?;Ok(changed)
        })
    }
    pub fn employment_history_snapshot(
        &self,
        account: u64,
        character: u64,
        revision: u64,
        target: u64,
    ) -> Result<EmploymentSnapshot> {
        self.read(move|conn| {let tx=conn.transaction()?;
            let caller=characters::snapshot_in_transaction(&tx,id(account)?,id(character)?)?;
            if caller.context_revision!=revision || caller.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("employment selected context changed"));}
            let target_id=id(target)?;
            let target_account:i64=tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([target_id],|r|r.get(0)).optional()?.ok_or(Error::NotFound)?;
            let profile=characters::detail_snapshot_in_transaction(&tx,target_account,target_id)?;
            let complete:Option<(i64,i64)>=tx.prepare_cached("SELECT created,complete FROM employment_history_origins WHERE character_id=?1")?.query_row([target_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            if complete!=Some((id(profile.created_filetime)?,1)) {return Err(Error::IncompleteCharacterProfile);}
            let mut stmt=tx.prepare_cached("SELECT corporation_id,start_date FROM employment_history WHERE character_id=?1 ORDER BY start_date DESC LIMIT 4097")?;
            let rows=stmt.query_map([target_id],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?; drop(stmt);
            if rows.is_empty()||rows.len()>4096||rows.iter().any(|(corp,date)|*corp<=0||*date<=0) {return Err(Error::Integrity("invalid employment history".into()));}
            let current=super::character_services::membership_in_transaction(&tx,target_id)?;
            if rows[0]!=(id(current.corporation_id)?,id(current.start_filetime)?) || rows.last().map(|v|v.1)!=Some(id(profile.created_filetime)?) {return Err(Error::Integrity("employment history does not explain membership".into()));}
            let entries=rows.into_iter().map(|(corporation_id,start_date)|Employment{corporation_id:corporation_id as u64,start_date:start_date as u64}).collect(); tx.commit()?;Ok(EmploymentSnapshot{caller,target:profile,entries})
        })
    }
    pub fn security_history_snapshot(
        &self,
        account: u64,
        character: u64,
        revision: u64,
        from: Option<u32>,
        direction: u8,
        cursor: Option<u64>,
        event_type: Option<u32>,
        boundary_time: Option<u64>,
    ) -> Result<SecuritySnapshot> {
        if direction > 1 {
            return Err(Error::Invalid("standing history direction"));
        }
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,id(account)?,id(character)?)?;
            if profile.context_revision!=revision || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("standing history context changed"));}
            let require_security=from.is_none() || from==Some(super::standings::CONCORD_OWNER_ID);
            let require_standing=from != Some(super::standings::CONCORD_OWNER_ID);
            for (table,required) in [("security_history_origins",require_security),("standing_history_origins",require_standing)] {
                if required {
                    let marker:Option<(i64,i64)>=tx.query_row(&format!("SELECT created,complete FROM {table} WHERE character_id=?1"),[id(character)?],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                    if marker!=Some((id(profile.created_filetime)?,1)) {return Err(Error::IncompleteCharacterProfile);}
                }
            }
            let ordering=if direction==1 {"DESC"} else {"ASC"};
            let comparison=if direction==1 {"<"} else {">"};
            let sql=format!("SELECT event_id,from_id,event_time,event_type,modification,int_1,int_2,int_3,message FROM security_history WHERE character_id=?1 AND (?2 IS NULL OR from_id=?2) AND (?3 IS NULL OR event_id{comparison}?3) AND (?4 IS NULL OR event_type=?4) AND (?5 IS NULL OR event_time{comparison}=?5) ORDER BY event_id {ordering} LIMIT 25");
            let mut stmt=tx.prepare(&sql)?;
            let rows=stmt.query_map(params![id(character)?,from,cursor.map(id).transpose()?,event_type,boundary_time.map(id).transpose()?],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,u32>(3)?,r.get::<_,f64>(4)?,r.get::<_,Option<i64>>(5)?,r.get::<_,Option<i64>>(6)?,r.get::<_,Option<i64>>(7)?,r.get::<_,String>(8)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
            drop(stmt);
            let mut events=Vec::with_capacity(rows.len());
            for (event_id,from_id,occurred,event_type,modification,int_1,int_2,int_3,message) in rows {
                if event_id<=0||from_id<=10000||from_id>=90000000||occurred<=0||event_type==0||!modification.is_finite()||message.contains('\0')||[int_1,int_2,int_3].iter().flatten().any(|v|*v<=0) {return Err(Error::Integrity("invalid standing event".into()));}
                events.push(SecurityEvent{event_id:event_id as u64,from_id:from_id as u64,occurred:occurred as u64,event_type,modification,int_1:int_1.map(|v|v as u64),int_2:int_2.map(|v|v as u64),int_3:int_3.map(|v|v as u64),message});
            }
            if direction==1 { events.reverse(); }
            tx.commit()?;Ok(SecuritySnapshot{profile,events})
        })
    }
    /// Trusted future authority supplies the actual event reason and relative
    /// modification; rating and complete transaction are committed together.
    pub fn record_security_change(&self, change: SecurityChange) -> Result<()> {
        if !change.new_rating.is_finite()
            || !(-10.0..=10.0).contains(&change.new_rating)
            || !change.modification.is_finite()
            || change.event_type == 0
            || change.message.chars().count() > 4000
            || change.message.contains('\0')
        {
            return Err(Error::Invalid("invalid security change"));
        }
        self.call(move|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;let character=id(change.character_id)?;let profile=characters::snapshot_in_transaction(&tx,id(change.account_id)?,character)?;
            if profile.data_revision!=change.expected_revision {return Err(Error::Conflict("security change revision changed"));}
            let complete:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM security_history_origins WHERE character_id=?1 AND created=?2 AND complete=1)")?.query_row(params![character,id(profile.created_filetime)?],|r|r.get(0))?;if !complete {return Err(Error::IncompleteCharacterProfile);}
            if change.occurred<profile.created_filetime {return Err(Error::Invalid("security event predates character"));}
            let old:f64=tx.prepare_cached("SELECT rating FROM character_security WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
            if old==change.new_rating {return Err(Error::Invalid("security change has no effect"));}
            let ints=[change.int_1.map(id).transpose()?,change.int_2.map(id).transpose()?,change.int_3.map(id).transpose()?];
            let entry=SecurityEntry{occurred:id(change.occurred)?,event_type:change.event_type,modification:change.modification,old,new:change.new_rating,ints,message:&change.message};
            write_rating(&tx,character,&entry,true)?;tx.commit()?;Ok(())
        })
    }

    /// Commit the actual source, reason, and personal NPC standing together.
    pub fn record_personal_standing_change(&self, event: StandingChange) -> Result<()> {
        let StandingChange { from_id, change } = event;
        if !crucysian_domain::ids::is_npc(from_id)
            || from_id == super::standings::CONCORD_OWNER_ID
            || !change.new_rating.is_finite()
            || !(-10.0..=10.0).contains(&change.new_rating)
            || !change.modification.is_finite()
            || change.event_type == 0
            || change.message.chars().count() > 4000
            || change.message.contains('\0')
        {
            return Err(Error::Invalid("invalid personal standing change"));
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let character=id(change.character_id)?;
            let profile=characters::snapshot_in_transaction(&tx,id(change.account_id)?,character)?;
            if profile.data_revision!=change.expected_revision {return Err(Error::Conflict("standing change revision changed"));}
            let complete:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM standing_history_origins WHERE character_id=?1 AND created=?2 AND complete=1)")?.query_row(params![character,id(profile.created_filetime)?],|r|r.get(0))?;
            if !complete {return Err(Error::IncompleteCharacterProfile);}
            if change.occurred<profile.created_filetime {return Err(Error::Invalid("standing event predates character"));}
            let prior:Option<f64>=tx.prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?.query_row(params![character,from_id],|r|r.get(0)).optional()?;
            let old=prior.unwrap_or(0.0);
            if old==change.new_rating {return Err(Error::Invalid("standing change has no effect"));}
            tx.prepare_cached("INSERT INTO security_history_permits VALUES(?1)")?.execute([character])?;
            if prior.is_some() {
                tx.prepare_cached("UPDATE character_npc_standings SET standing=?3 WHERE character_id=?1 AND from_id=?2")?.execute(params![character,from_id,change.new_rating])?;
            } else {
                tx.prepare_cached("INSERT INTO character_npc_standings VALUES(?1,?2,?3)")?.execute(params![character,from_id,change.new_rating])?;
            }
            tx.prepare_cached("INSERT INTO security_history(character_id,from_id,event_time,event_type,modification,old_rating,new_rating,int_1,int_2,int_3,message) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")?.execute(params![character,from_id,id(change.occurred)?,change.event_type,change.modification,old,change.new_rating,change.int_1.map(id).transpose()?,change.int_2.map(id).transpose()?,change.int_3.map(id).transpose()?,change.message])?;
            tx.prepare_cached("DELETE FROM security_history_permits WHERE character_id=?1")?.execute([character])?;
            tx.commit()?;Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use crate::space_events::{EventResult, SpaceEvent};

    fn deliver(db: &Storage, sequence: u128, loss: SecurityLoss) -> Result<f64> {
        match db.record_space_event(sequence.to_le_bytes(), SpaceEvent::Standing(loss).into())? {
            EventResult::Standing(rating) => Ok(rating),
            other => panic!("unexpected receipt: {other:?}"),
        }
    }

    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-storage security_loss_timing -- --ignored --nocapture"]
    fn security_loss_timing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("crimes.sqlite"))?;
        let character_id = db.create_character_transaction(command(1, "Crime Pilot", 94))?.character_id;
        let loss = SecurityLoss { character_id, faction: None, occurred: 300, event_type: 76, modification: -0.005, victim: 1000125, solar_system_id: 30000142, type_id: 3885 };
        let mut times = Vec::new();
        for seq in 0..200 {
            let start = std::time::Instant::now();
            deliver(&db, seq, loss)?;
            times.push(start.elapsed().as_secs_f64() * 1e3);
        }
        times.sort_unstable_by(f64::total_cmp);
        eprintln!("security loss: median {:.3} ms, max {:.3} ms", times[100], times[199]);
        Ok(())
    }
    #[test]
    fn a_crime_takes_its_share_of_the_rating_and_is_logged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("crimes.sqlite"))?;
        let character = db.create_character_transaction(command(1, "Crime Pilot", 94))?.character_id;
        let loss = SecurityLoss {
            character_id: character,
            faction: None,
            occurred: 300,
            event_type: 76,
            modification: -0.005,
            victim: 1000125,
            solar_system_id: 30000142,
            type_id: 3885,
        };
        let first = deliver(&db, 1, loss)?;
        assert!((first + 0.05).abs() < 1e-12);
        assert_eq!(deliver(&db, 1, loss)?, first);
        assert!(matches!(deliver(&db, 1, SecurityLoss { victim: 42, ..loss }), Err(Error::Conflict(_))));
        // The same crime costs less the lower the rating is, and never passes -10.
        let second = deliver(&db, 2, loss)?;
        assert!((second + 0.09975).abs() < 1e-12);
        assert_eq!(deliver(&db, 3, SecurityLoss { modification: -1.0, ..loss })?, -10.0);
        assert_eq!(deliver(&db, 4, loss)?, -10.0);
        assert!(deliver(&db, 5, SecurityLoss { modification: 0.1, ..loss }).is_err());
        let profile = db.character_state_snapshot(1, character)?;
        let log = db.security_history_snapshot(1, character, profile.context_revision, Some(1000125), 1, None, None, None)?.events;
        assert_eq!(log.len(), 3);
        assert_eq!((log[0].int_1, log[0].int_2, log[0].int_3), (Some(1000125), Some(30000142), Some(3885)));
        assert_eq!(db.read_law(character, 400)?.security, -10.0);

        db.call(|conn| Ok(conn.execute_batch("CREATE TABLE IF NOT EXISTS static_cache_800006(typeID INTEGER,attributeID INTEGER,value REAL)")?))?;
        // A faction's standing falls the same way, from neutral, and counts as its grudge.
        let grudge = SecurityLoss { faction: Some(500_001), modification: -0.25, ..loss };
        assert_eq!(deliver(&db, 5, grudge)?, -2.5);
        assert_eq!(deliver(&db, 5, grudge)?, -2.5);
        assert_eq!(deliver(&db, 6, grudge)?, -4.375);
        let law = db.read_law(character, 400)?;
        assert_eq!((law.standings.toward(500_001), law.standings.toward(500_002)), (-4.375, 0.0));
        let softened = crate::standings::EmpireStandings { diplomacy: 5, ..law.standings };
        assert!((softened.toward(500_001) + 1.5).abs() < 1e-9);
        Ok(())
    }
    #[test]
    fn histories_track_real_transfers_and_security_changes_and_invalidate_untracked_writes()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("histories.sqlite"))?;
        let made = db.create_character_transaction(command(1, "History Pilot", 94))?;
        let character = made.character_id;
        let initial = db.character_state_snapshot(1, character)?;
        let history =
            db.employment_history_snapshot(1, character, initial.context_revision, character)?;
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].corporation_id, 5);
        db.call(move|conn|{conn.prepare_cached("INSERT INTO corporation_affiliations(corporation_id,alliance_id,alliance_member_start_filetime,war_faction_id,policy_version) VALUES(55,NULL,NULL,NULL,1)")?.execute([])?;conn.prepare_cached("UPDATE current_corporation_memberships SET corporation_id=55,start_filetime=200 WHERE character_id=?1")?.execute([id(character)?])?;Ok(())})?;
        let current = db.character_state_snapshot(1, character)?;
        let history =
            db.employment_history_snapshot(1, character, current.context_revision, character)?;
        assert_eq!(
            history
                .entries
                .iter()
                .map(|v| v.corporation_id)
                .collect::<Vec<_>>(),
            vec![55, 5]
        );
        assert!(
            db.security_history_snapshot(
                1,
                character,
                current.context_revision,
                Some(1000125),
                1,
                None,
                None,
                None
            )?
            .events
            .is_empty()
        );
        db.record_security_change(SecurityChange {
            account_id: 1,
            character_id: character,
            expected_revision: current.data_revision,
            occurred: 210,
            event_type: 1,
            new_rating: 0.5,
            modification: 0.05,
            int_1: Some(5),
            int_2: None,
            int_3: None,
            message: "recorded".into(),
        })?;
        let current = db.character_state_snapshot(1, character)?;
        let events = db
            .security_history_snapshot(
                1,
                character,
                current.context_revision,
                Some(1000125),
                1,
                None,
                None,
                None,
            )?
            .events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].modification, 0.05);
        assert_eq!(events[0].int_1, Some(5));
        for index in 1..=27 {
            let current = db.character_state_snapshot(1, character)?;
            db.record_personal_standing_change(StandingChange {
                from_id: 500001,
                change: SecurityChange {
                    account_id: 1,
                    character_id: character,
                    expected_revision: current.data_revision,
                    occurred: 210 + index,
                    event_type: 2,
                    new_rating: index as f64 / 100.0,
                    modification: 0.01,
                    int_1: None,
                    int_2: None,
                    int_3: None,
                    message: "mission".into(),
                },
            })?;
        }
        let newest = db
            .security_history_snapshot(
                1,
                character,
                current.context_revision,
                None,
                1,
                None,
                None,
                None,
            )?
            .events;
        assert_eq!(newest.len(), 25);
        assert!(newest.windows(2).all(|w| w[0].event_id < w[1].event_id));
        let older = db
            .security_history_snapshot(
                1,
                character,
                current.context_revision,
                None,
                1,
                Some(newest[0].event_id),
                None,
                None,
            )?
            .events;
        assert_eq!(older.len(), 3);
        assert_eq!(older[0].from_id, 1000125);
        let returned = db
            .security_history_snapshot(
                1,
                character,
                current.context_revision,
                None,
                0,
                Some(older.last().unwrap().event_id),
                None,
                None,
            )?
            .events;
        assert_eq!(
            returned.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            newest.iter().map(|e| e.event_id).collect::<Vec<_>>()
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_npc_standings SET standing=1 WHERE character_id=?1")?.execute([id(character)?],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.security_history_snapshot(
                1,
                character,
                current.context_revision,
                None,
                1,
                None,
                None,
                None
            ),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert_eq!(
            db.security_history_snapshot(
                1,
                character,
                current.context_revision,
                Some(1000125),
                1,
                None,
                None,
                None
            )?
            .events
            .len(),
            1
        );
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_security SET rating=0 WHERE character_id=?1")?.execute([id(character)?],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.security_history_snapshot(
                1,
                character,
                current.context_revision,
                Some(1000125),
                1,
                None,
                None,
                None
            ),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.shutdown()?;
        Ok(())
    }
}
