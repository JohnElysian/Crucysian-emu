//! Public player profile facts read from the existing character authorities.
//! This adds no second biography, bounty, security or membership store.
use super::{
    CharacterStateSnapshot, Error, Result, Storage,
    character_services::{self, CurrentMembership},
    characters, id,
};
use rusqlite::{OptionalExtension, TransactionBehavior};

pub struct PublicCharacterSnapshot {
    pub profile: CharacterStateSnapshot,
    pub membership: CurrentMembership,
    pub biography: String,
    pub security_rating: f64,
    pub bounty_minor_units: i64,
    pub isk_minor_units_per_unit: u32,
}
impl Storage {
    /// Blocking, consistent public snapshot. Account identity is retained only
    /// inside the server; no private roles, account or location are projected.
    pub fn public_character_snapshot(&self, character_id: u64) -> Result<PublicCharacterSnapshot> {
        let character = id(character_id)?;
        self.read(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let account:Option<i64>=tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([character],|r|r.get(0)).optional()?;
            let account=account.ok_or(Error::Invalid("public character does not exist"))?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let membership=character_services::membership_in_transaction(&tx,character)?;
            type Facts=(i64,f64,i64,String,i64,Vec<u8>,i64,i64,i64);
            let facts:Option<Facts>=tx.prepare_cached("SELECT i.policy_version,s.rating,b.minor_units,d.description,c.isk_minor_units_per_unit,m.title_mask,m.policy_version,m.corporation_id,m.membership_start_filetime
                FROM character_service_initializations i
                JOIN character_security s ON s.character_id=i.character_id
                JOIN character_bounties b ON b.character_id=i.character_id
                JOIN character_biographies d ON d.character_id=i.character_id
                JOIN corporation_member_metadata m ON m.character_id=i.character_id
                JOIN local_currency_policy c ON c.singleton=1 AND c.policy_version=1
                WHERE i.character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?))).optional()?;
            let (policy,security_rating,bounty_minor_units,biography,scale,title_mask,member_policy,corp,start)=facts.ok_or(Error::IncompleteCharacterProfile)?;
            if policy != 1
                || !matches!(member_policy, 1 | 2)
                || !security_rating.is_finite()
                || bounty_minor_units < 0
                || !(1..=u32::MAX as i64).contains(&scale)
                || title_mask.len() != 8
                || corp != id(membership.corporation_id)?
                || start != id(membership.start_filetime)?
                || biography.encode_utf16().count() > 1000
                || biography.contains('\0')
            {
                return Err(Error::Integrity("public character authority is inconsistent".into()));
            }
            tx.commit()?;
            Ok(PublicCharacterSnapshot{profile,membership,biography,security_rating,bounty_minor_units,isk_minor_units_per_unit:scale as u32})
        })
    }
}
