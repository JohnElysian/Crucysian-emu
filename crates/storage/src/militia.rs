//! Verified militia catalog, explicit local-world rank origins and enlistment.
//! Absence means neutral standing only with the genuine neutral-origin marker.
use super::{Error, Result, Storage, CharacterStateSnapshot, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeSet;

#[derive(Debug)]
pub enum MilitiaRejection { AlreadyEnlisted, StandingTooLow, UnknownFaction, NotEnlisted, InvalidLetter }
impl MilitiaRejection {
    pub fn public_message(&self)->&'static str {match self {
        Self::AlreadyEnlisted=>"You are already enlisted in a militia.",
        Self::StandingTooLow=>"Your standing with this faction must be at least 0.5.",
        Self::UnknownFaction=>"This faction has no verified militia corporation.",
        Self::NotEnlisted=>"You are not an individual NPC militia member.",
        Self::InvalidLetter=>"The recommendation letter must be in your station hangar.",
    }}
}
impl std::fmt::Display for MilitiaRejection {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {f.write_str(self.public_message())}
}
impl std::error::Error for MilitiaRejection {}
pub struct ConsumedLetter {
    pub item:super::inventory::InventoryItem,
    pub previous_quantity:u64,
    pub previous_location:u64,
    pub previous_flag:u32,
}
#[derive(Clone, Debug)]
pub struct MilitiaRank { pub faction_id:u64, pub current_rank:u8, pub highest_rank:u8 }
pub struct MilitiaRanks {
    pub profile:CharacterStateSnapshot,
    pub subject:CharacterStateSnapshot,
    pub active_faction:Option<u64>,
    pub ranks:Vec<MilitiaRank>,
}
pub(super) fn migrate(tx:&Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE militia_catalog(
      faction_id INTEGER PRIMARY KEY CHECK(faction_id>0),
      corporation_id INTEGER NOT NULL UNIQUE CHECK(corporation_id>0),
      catalog_sha256 BLOB NOT NULL CHECK(length(catalog_sha256)=32));
      CREATE TABLE militia_rank_origins(
      character_id INTEGER PRIMARY KEY REFERENCES characters(id),
      created_filetime INTEGER NOT NULL CHECK(created_filetime>0),
      policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE militia_ranks(
      character_id INTEGER NOT NULL REFERENCES militia_rank_origins(character_id),
      faction_id INTEGER NOT NULL REFERENCES militia_catalog(faction_id),
      current_rank INTEGER NOT NULL CHECK(current_rank BETWEEN 0 AND 9),
      highest_rank INTEGER NOT NULL CHECK(highest_rank BETWEEN current_rank AND 9),
      PRIMARY KEY(character_id,faction_id));
      CREATE TRIGGER militia_rank_revision_insert AFTER INSERT ON militia_ranks
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER militia_rank_revision_update AFTER UPDATE ON militia_ranks
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;")?;
    for table in ["militia_catalog","militia_rank_origins"] {
        for action in ["UPDATE","DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_no_{action} BEFORE {action} ON {table}
                BEGIN SELECT RAISE(ABORT,'militia origin/catalog immutable'); END;"))?;
        }
    }
    Ok(())
}
pub(super) fn initialize_character(tx:&Transaction<'_>, character:i64, created:i64) -> Result<()> {
    // This hook runs only in genuine creation, before a runtime exists.
    tx.prepare_cached("INSERT INTO militia_rank_origins
        SELECT ?1,?2,1 WHERE EXISTS(SELECT 1 FROM militia_catalog)")?.execute(params![character,created])?;
    Ok(())
}
impl Storage {
    /// Explicit sealed-world startup, never inferred by an ordinary read/migration.
    pub fn initialize_local_militia(&self, catalog:[u8;32], factions:Vec<(u64,u64)>) -> Result<()> {
        if factions.len()!=4 || factions.iter().map(|v|v.0).collect::<BTreeSet<_>>().len()!=4
            || factions.iter().map(|v|v.1).collect::<BTreeSet<_>>().len()!=4 {
            return Err(Error::Invalid("militia catalog must have four distinct factions/corporations"));
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "militia_rank_origins")?;
            universe::require_empty_new_universe(&tx)?;
            super::faction_warfare::require_initialized(&tx,&catalog)?;
            for (faction,corporation) in factions {
                let (faction,corporation)=(id(faction)?,id(corporation)?);
                let existing:Option<(i64,Vec<u8>)>=tx.prepare_cached("SELECT corporation_id,catalog_sha256 FROM militia_catalog WHERE faction_id=?1")?.query_row([faction],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((old,digest))=existing {
                    if old!=corporation || digest!=catalog {return Err(Error::Conflict("militia catalog changed"));}
                } else {
                    tx.prepare_cached("INSERT INTO militia_catalog VALUES(?1,?2,?3)")?.execute(params![faction,corporation,catalog.as_slice()])?;
                }
                let affiliation:Option<(Option<i64>,Option<i64>)>=tx.prepare_cached("SELECT alliance_id,war_faction_id FROM corporation_affiliations WHERE corporation_id=?1")?.query_row([corporation],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                match affiliation {
                    None=>{tx.prepare_cached("INSERT INTO corporation_affiliations VALUES(?1,NULL,NULL,?2,1)")?.execute(params![corporation,faction])?;}
                    Some((None,Some(old))) if old==faction=>{}
                    Some((None,None))=>{
                        let occupied:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM current_corporation_memberships WHERE corporation_id=?1)")?.query_row([corporation],|r|r.get(0))?;
                        if occupied {return Err(Error::Conflict("militia membership has unexplained history"));}
                        tx.prepare_cached("UPDATE corporation_affiliations SET war_faction_id=?2 WHERE corporation_id=?1")?.execute(params![corporation,faction])?;
                    }
                    _=>return Err(Error::Integrity("militia corporation affiliation conflict".into())),
                }
            }
            // The target bloodline table supplies the default NPC corporation.
            // Its use on resignation is a documented reconstruction policy.
            tx.prepare_cached("INSERT INTO corporation_affiliations
                SELECT DISTINCT b.corporationID,NULL,NULL,NULL,1 FROM static_cache_3200002 b
                JOIN static_cache_2800006 c ON c.corporationID=b.corporationID
                WHERE c.deleted=0 AND NOT EXISTS(SELECT 1 FROM corporation_affiliations a
                    WHERE a.corporation_id=b.corporationID)")?.execute([])?;
            let unexplained:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c
                LEFT JOIN character_profiles p ON p.character_id=c.id
                LEFT JOIN character_creation_receipts r ON r.character_id=c.id AND r.account_id=c.account_id
                LEFT JOIN current_corporation_memberships m ON m.character_id=c.id
                LEFT JOIN corporation_affiliations a ON a.corporation_id=m.corporation_id
                WHERE NOT EXISTS(SELECT 1 FROM militia_rank_origins o WHERE o.character_id=c.id)
                AND (p.character_id IS NULL OR r.character_id IS NULL OR m.character_id IS NULL
                  OR r.ship_item_id<>p.ship_item_id OR a.war_faction_id IS NOT NULL
                  OR EXISTS(SELECT 1 FROM militia_catalog z WHERE z.corporation_id=m.corporation_id)))")?.query_row([covered_through],|r|r.get(0))?;
            if unexplained {return Err(Error::Conflict("militia rank origin is not established"));}
            tx.prepare_cached("INSERT INTO militia_rank_origins SELECT p.character_id,p.created_filetime,1
                FROM (SELECT * FROM character_profiles WHERE character_id>?1) p JOIN character_creation_receipts r ON r.character_id=p.character_id
                WHERE NOT EXISTS(SELECT 1 FROM militia_rank_origins o WHERE o.character_id=p.character_id)")?.execute([covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "militia_rank_origins")?; tx.commit()?;Ok(())
        })
    }
    pub fn militia_retirement_destination(&self, account:u64, character:u64, revision:u64)
        -> Result<(CharacterStateSnapshot,u64)> {
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,id(account)?,id(character)?)?;
            if profile.context_revision!=revision {return Err(Error::Conflict("retirement context changed"));}
            let destination=retirement_destination(&tx,&profile)?;
            tx.commit()?;Ok((profile,destination))
        })
    }
    pub fn militia_rank_snapshot(&self, account:u64, character:u64, revision:u64,
        subject:u64, catalog:[u8;32]) -> Result<MilitiaRanks> {
        let (account,character,subject)=(id(account)?,id(character)?,id(subject)?);
        self.read(move |conn| {
            let tx=conn.transaction()?;
            super::faction_warfare::require_initialized(&tx,&catalog)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=revision {return Err(Error::Conflict("militia selection changed"));}
            let subject_account:Option<i64>=tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([subject],|r|r.get(0)).optional()?;
            let subject_profile=characters::detail_snapshot_in_transaction(&tx,
                subject_account.ok_or(Error::NotFound)?,subject)?;
            let active_faction=super::character_services::membership_in_transaction(&tx,subject)?
                .affiliation.war_faction_id;
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM militia_rank_origins o
                JOIN character_profiles p ON p.character_id=o.character_id
                WHERE o.character_id=?1 AND o.created_filetime=p.created_filetime AND o.policy_version=1)")?.query_row([subject],|r|r.get(0))?;
            if !initialized {return Err(Error::IncompleteCharacterProfile);}
            let mut q=tx.prepare_cached("SELECT faction_id,current_rank,highest_rank FROM militia_ranks WHERE character_id=?1 ORDER BY faction_id")?;
            let ranks=q.query_map([subject],|r|Ok(MilitiaRank {faction_id:r.get::<_,i64>(0)? as u64,
                current_rank:r.get(1)?,highest_rank:r.get(2)?}))?.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(q);tx.commit()?;Ok(MilitiaRanks{profile,subject:subject_profile,active_faction,ranks})
        })
    }
}
pub(super) fn admit_enlistment(tx:&Transaction<'_>, before:&CharacterStateSnapshot,
    destination:u64, faction:u64, letter:Option<u64>, now:u64) -> Result<Option<ConsumedLetter>> {
    let (character,faction,destination)=(id(before.character_id)?,id(faction)?,id(destination)?);
    let verified:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM militia_catalog m
        JOIN faction_warfare_initialization f ON f.catalog_sha256=m.catalog_sha256
        WHERE m.faction_id=?1 AND m.corporation_id=?2)")?.query_row(params![faction,destination],|r|r.get(0))?;
    if !verified {return Err(MilitiaRejection::UnknownFaction.into());}
    let membership=super::character_services::membership_in_transaction(tx,character)?;
    if membership.affiliation.war_faction_id.is_some() {return Err(MilitiaRejection::AlreadyEnlisted.into());}
    let origin:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM militia_rank_origins o
        JOIN character_standings_initializations s USING(character_id)
        WHERE o.character_id=?1 AND o.created_filetime=?2 AND o.policy_version=1
        AND s.initial_neutral=1 AND s.policy_version=1 AND s.initialized_filetime=?2)")?.query_row(params![character,id(before.created_filetime)?],|r|r.get(0))?;
    if !origin {return Err(Error::IncompleteCharacterProfile);}
    let standing:Option<f64>=tx.prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?.query_row(params![character,faction],|r|r.get(0)).optional()?;
    if standing.unwrap_or(0.0)<0.5 && letter.is_none() {return Err(MilitiaRejection::StandingTooLow.into());}
    let consumed=if let Some(item)=letter {
        let held:Option<i64>=tx.prepare_cached("SELECT i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id
            WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.type_id=30906
            AND m.flag_id=4 AND m.encoded_singleton=0 AND NOT EXISTS(
              SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)")?.query_row(params![id(item)?,character,id(before.docked_station()?)?],|r|r.get(0)).optional()?;
        let held=held.filter(|n|*n>0).ok_or(MilitiaRejection::InvalidLetter)?;
        let updated=if held==1 {
            super::inventory_trash::retire_consumed_stack(tx,before,item,now)?
        } else {
            super::item_moves::set_stack(tx,id(item)?,id(before.docked_station()?)?,held-1,4,0)?;
            super::inventory::InventoryItem{item:super::Item{id:item,type_id:30906,
                owner_id:before.character_id,location_id:before.docked_station()?,quantity:(held-1) as u64},
                flag_id:4,encoded_singleton:0}
        };
        Some(ConsumedLetter{item:updated,previous_quantity:held as u64,
            previous_location:before.docked_station()?,previous_flag:4})
    } else {None};
    let corporation_standing:Option<f64>=tx.prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?.query_row(params![character,destination],|r|r.get(0)).optional()?;
    let rank=corporation_standing.unwrap_or(0.0).trunc().clamp(0.0,9.0) as u8;
    tx.prepare_cached("INSERT INTO militia_ranks VALUES(?1,?2,?3,?3)
        ON CONFLICT(character_id,faction_id) DO UPDATE SET current_rank=excluded.current_rank,
        highest_rank=max(militia_ranks.highest_rank,excluded.current_rank)")?.execute(params![character,faction,rank])?;
    Ok(consumed)
}

/// Target bloodline.corporationID, corroborated only by later CCP rules.
/// Keep this historical-policy boundary explicit; never substitute the school.
fn retirement_destination(tx:&Transaction<'_>, before:&CharacterStateSnapshot) -> Result<u64> {
    let current:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM militia_catalog m
        JOIN current_corporation_memberships c ON c.corporation_id=m.corporation_id
        JOIN militia_ranks r ON r.character_id=c.character_id AND r.faction_id=m.faction_id
        WHERE c.character_id=?1)")?.query_row([id(before.character_id)?],|r|r.get(0))?;
    if !current {return Err(MilitiaRejection::NotEnlisted.into());}
    let destination:Option<i64>=tx.prepare_cached("SELECT b.corporationID FROM static_cache_3200002 b
        JOIN static_cache_2800006 c ON c.corporationID=b.corporationID
        WHERE b.bloodlineID=?1 AND c.deleted=0")?.query_row([id(before.bloodline_id)?],|r|r.get(0)).optional()?;
    destination.filter(|id|*id>0).map(|id|id as u64).ok_or(Error::IncompleteCharacterProfile)
}
pub(super) fn admit_retirement(tx:&Transaction<'_>, before:&CharacterStateSnapshot,
    destination:u64) -> Result<()> {
    if retirement_destination(tx,before)?!=destination {
        return Err(Error::Conflict("retirement corporation changed"));
    }
    Ok(())
}
