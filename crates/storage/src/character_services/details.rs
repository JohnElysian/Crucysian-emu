use super::super::{
    CharacterStateSnapshot, Error, Result, Storage,
    account_profile::{self, AccountProfile},
    characters, id,
    skills::{self, SkillRequest, SkillSnapshot},
};
use super::{CurrentMembership, membership_in_transaction, sql_optional_u64, sql_u64, text};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;

/// One owned, complete authority view for all 29 selection-detail fields.
/// This is readable during pending deletion; it grants no playable control.
pub struct CharacterDetailSnapshot {
    pub profile: CharacterStateSnapshot,
    pub account: AccountProfile,
    pub membership: CurrentMembership,
    pub skills: SkillSnapshot,
    pub as_of_filetime: u64,
    pub unread_mail_count: u64,
    pub upcoming_event_count: u64,
    pub unprocessed_notifications: u64,
    pub petition_message: String,
    pub world_space_id: Option<u64>,
    pub bounty_minor_units: i64,
    pub ship_custom_name: Option<String>,
    pub security_rating: f64,
    pub aur_minor_units: i64,
    pub isk_minor_units_per_unit: u32,
    pub aur_minor_units_per_unit: u32,
    pub paperdoll_state: u8,
    pub initialization_policy_version: u64,
}
impl CharacterDetailSnapshot {
    /// Shared entitlement policy: an unexpired partial day counts as one day;
    /// an expired entitlement is zero. A real nonexpiring entitlement is None.
    pub fn days_left(&self) -> Option<i64> {
        const FILETIME_DAY: u64 = crucysian_domain::clock::FILETIME_DAY;
        self.account.expires_filetime.map(|expiry| {
            expiry
                .saturating_sub(self.as_of_filetime)
                .div_ceil(FILETIME_DAY) as i64
        })
    }
}

impl Storage {
    /// Blocking authority operation; settlement and every detail query share one
    /// IMMEDIATE transaction. Do not call this after taking a publication fence.
    pub fn character_detail_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        now_filetime: u64,
        at_sim_time: i64,
        rules: Arc<SkillRules>,
    ) -> Result<CharacterDetailSnapshot> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        id(now_filetime)?;
        let evaluator = self.dogma_transition_evaluator()?;
        let request=SkillRequest{account_id,character_id,now_filetime,at_sim_time,expected_context_revision:None};
        // A booster that ran out while the pilot was away is settled by the writer:
        // its world is built on this thread first (see skills::rehearsal).
        self.read_settled_skills(request,Arc::clone(&rules),move|tx,on| {
            // Establish account ownership before any lazy settlement writes.
            characters::owned_character(tx,account,character)?;
            let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],|r|r.get(0))?;
            let skills=if pending {skills::current_snapshot_in_transaction(tx,request,&rules,evaluator.as_ref())?}else{
                match skills::settled_snapshot_on(tx,request,&rules,evaluator.clone(),on)? {Some(skills)=>skills,None=>return Ok(None)}};
            let as_of_filetime=now_filetime.max(skills.as_of_filetime);
            let profile=characters::detail_snapshot_in_transaction(&tx,account,character)?;
            characters::customization_in_transaction(&tx,account,character)?;
            let ship_metadata:Option<(i64,i64)>=tx.prepare_cached("SELECT flag_id,encoded_singleton FROM item_metadata WHERE item_id=?1")?.query_row([id(profile.ship_item_id)?],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            // Any place a pilot can sit: docked, the hangar or a capsule put away with no
            // flag (a pilot left in one by an older build); in space, the solar system.
            let boardable=matches!(ship_metadata,Some((flag,1)) if u32::try_from(flag).is_ok_and(|flag|crate::docked_capsule::active_ship_place(&profile,profile.ship_type_id,flag)));
            if !boardable {return Err(Error::Integrity("active ship metadata is invalid".into()));}
            let account_profile=account_profile::read(&tx,account)?;
            let (currency_policy,isk_minor_units_per_unit,aur_minor_units_per_unit):(u64,u32,u32)=tx.prepare_cached("SELECT policy_version,isk_minor_units_per_unit,aur_minor_units_per_unit FROM local_currency_policy WHERE singleton=1")?.query_row([],|r|Ok((sql_u64(r,0)?,r.get(1)?,r.get(2)?)))?;
            if currency_policy!=super::CURRENCY_POLICY_VERSION || isk_minor_units_per_unit==0 || aur_minor_units_per_unit==0 {return Err(Error::Integrity("unknown local currency denomination policy".into()));}
            let membership=membership_in_transaction(&tx,character)?;
            type ServicesRow=(u64,f64,i64,Option<u64>,Option<String>,Option<u8>,i64,u64);
            let row:Option<ServicesRow>=tx.prepare_cached("SELECT s.policy_version,sec.rating,b.minor_units,p.world_space_id,n.custom_name,u.paperdoll_state,a.minor_units,a.policy_version FROM character_service_initializations s JOIN character_security sec ON sec.character_id=s.character_id JOIN character_bounties b ON b.character_id=s.character_id JOIN character_interior_placements p ON p.character_id=s.character_id JOIN item_custom_names n ON n.item_id=?2 JOIN character_customization u ON u.character_id=s.character_id JOIN account_aur_balances a ON a.account_id=?3 WHERE s.character_id=?1")?.query_row(params![character,id(profile.ship_item_id)?,account],|r|Ok((sql_u64(r,0)?,r.get(1)?,r.get(2)?,sql_optional_u64(r,3)?,r.get(4)?,r.get(5)?,r.get(6)?,sql_u64(r,7)?))).optional()?;
            let (policy,security_rating,bounty_minor_units,world_space_id,ship_custom_name,paperdoll_state,aur_minor_units,aur_policy)=row.ok_or(Error::IncompleteCharacterProfile)?;
            let paperdoll_state=paperdoll_state.ok_or(Error::IncompleteCharacterProfile)?;
            if policy!=super::NEW_CHARACTER_POLICY_VERSION || aur_policy!=super::CURRENCY_POLICY_VERSION
                || !security_rating.is_finite() || bounty_minor_units<0 || aur_minor_units<0
                || world_space_id==Some(0) || paperdoll_state>4 {
                return Err(Error::Integrity("invalid initialized character services".into()));
            }
            if let Some(name)=&ship_custom_name {text(name)?;}
            let at=id(as_of_filetime)?;
            let unread_mail_count=tx.prepare_cached("SELECT count(*) FROM mail_deliveries d JOIN mailbox_messages m USING(message_id) WHERE d.character_id=?1 AND d.deleted=0 AND d.status&1=0 AND d.status&8=0 AND m.delivered_filetime<=?2")?.query_row(params![character,at],|r|sql_u64(r,0))?;
            // Explicit v1 policy counts every visible future event; a historical
            // lookahead window has not been established for the target build.
            let upcoming_event_count=tx.prepare_cached("SELECT count(*) FROM calendar_events WHERE character_id=?1 AND starts_filetime>=?2 AND visible=1 AND cancelled=0")?.query_row(params![character,at],|r|sql_u64(r,0))?;
            let unprocessed_notifications=tx.prepare_cached("SELECT count(*) FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND n.created_filetime<=?2 AND (n.processed_filetime IS NULL OR n.processed_filetime>?2) AND coalesce(m.deleted,l.deleted,0)=0")?.query_row(params![character,at],|r|sql_u64(r,0))?;
            // v1 exposes the newest effective waiting petition message. Empty
            // text follows only from this explicitly initialized petition store.
            let petition_message:String=tx.prepare_cached("SELECT body FROM petition_messages WHERE character_id=?1 AND created_filetime<=?2 AND (acknowledged_filetime IS NULL OR acknowledged_filetime>?2) ORDER BY created_filetime DESC,message_id DESC LIMIT 1")?.query_row(params![character,at],|r|r.get(0)).optional()?.unwrap_or_default();
            text(&petition_message)?;
            Ok(Some(CharacterDetailSnapshot{profile,account:account_profile,membership,skills,as_of_filetime,
                unread_mail_count,upcoming_event_count,unprocessed_notifications,petition_message,
                world_space_id,bounty_minor_units,ship_custom_name,security_rating,aur_minor_units,
                paperdoll_state,initialization_policy_version:policy,isk_minor_units_per_unit,aur_minor_units_per_unit}))
        })
    }
}
