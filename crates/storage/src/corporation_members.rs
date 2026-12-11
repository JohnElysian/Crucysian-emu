//! Member-only metadata. Roles, title and membership dates remain in the
//! existing current_corporation_memberships authority, never copied here.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, character_services, characters,
    corporation_lookup::{self, CorporationContextSnapshot},
    id, universe,
};
use crucysian_domain::ids::CASH_ACCOUNT_KEYS;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const NEW_CORPORATION_MEMBER_POLICY: u64 = 1;
pub struct CorporationMemberSnapshot {
    pub context: CorporationContextSnapshot,
    pub member_profile: CharacterStateSnapshot,
    pub membership: character_services::CurrentMembership,
    pub division_id: Option<u32>,
    pub squadron_id: Option<u32>,
    pub base_id: Option<u32>,
    pub title_mask: u64,
    pub block_roles: bool,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    let (first, last) = (CASH_ACCOUNT_KEYS.start(), CASH_ACCOUNT_KEYS.end());
    tx.execute_batch(&format!("CREATE TABLE corporation_member_metadata(
        character_id INTEGER PRIMARY KEY REFERENCES current_corporation_memberships(character_id),
        corporation_id INTEGER NOT NULL CHECK(corporation_id>0),
        membership_start_filetime INTEGER NOT NULL CHECK(membership_start_filetime>0),
        division_id INTEGER CHECK(division_id IS NULL OR division_id>0),
        squadron_id INTEGER CHECK(squadron_id IS NULL OR squadron_id>0),
        base_id INTEGER CHECK(base_id IS NULL OR base_id>0),
        title_mask BLOB NOT NULL CHECK(typeof(title_mask)='blob' AND length(title_mask)=8),
        block_roles INTEGER NOT NULL CHECK(block_roles IN (0,1)),
        policy_version INTEGER NOT NULL CHECK(policy_version IN (1,2)),
        account_key INTEGER NOT NULL DEFAULT {first} CHECK(account_key BETWEEN {first} AND {last}));
      CREATE TRIGGER corporation_member_metadata_no_replace BEFORE INSERT ON corporation_member_metadata
        WHEN EXISTS(SELECT 1 FROM corporation_member_metadata WHERE character_id=NEW.character_id)
        BEGIN SELECT RAISE(ABORT,'member metadata cannot be replaced'); END;
      CREATE TRIGGER corporation_member_metadata_no_delete BEFORE DELETE ON corporation_member_metadata
        BEGIN SELECT RAISE(ABORT,'member metadata cannot be deleted'); END;
      CREATE TRIGGER corporation_member_metadata_insert_valid BEFORE INSERT ON corporation_member_metadata
        WHEN NOT EXISTS(SELECT 1 FROM current_corporation_memberships m WHERE m.character_id=NEW.character_id
          AND m.corporation_id=NEW.corporation_id AND m.start_filetime=NEW.membership_start_filetime)
        BEGIN SELECT RAISE(ABORT,'member metadata does not match membership'); END;
      CREATE TRIGGER corporation_member_metadata_update_valid BEFORE UPDATE ON corporation_member_metadata
        WHEN NEW.character_id<>OLD.character_id OR NOT EXISTS(
          SELECT 1 FROM current_corporation_memberships m WHERE m.character_id=NEW.character_id
          AND m.corporation_id=NEW.corporation_id AND m.start_filetime=NEW.membership_start_filetime)
        BEGIN SELECT RAISE(ABORT,'member metadata does not match membership'); END;
      CREATE TRIGGER corporation_member_metadata_revision AFTER INSERT ON corporation_member_metadata
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER corporation_member_metadata_update_revision AFTER UPDATE ON corporation_member_metadata
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;"))?;
    Ok(())
}
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid("member creation identity/time"));
    }
    let membership = character_services::membership_in_transaction(tx, character)?;
    let creation: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s USING(character_id)
         WHERE p.character_id=?1 AND p.created_filetime=?2 AND s.initialized_filetime=?2 AND s.policy_version=1
         AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.character_id=?1))")?.query_row(params![character,created], |r|r.get(0),
    )?;
    if !creation || membership.start_filetime != created as u64 {
        return Err(Error::Invalid("member metadata is not genuine creation"));
    }
    insert(tx, character, id(membership.corporation_id)?, created)
}
fn insert(tx: &Transaction<'_>, character: i64, corporation: i64, created: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO corporation_member_metadata(character_id,corporation_id,membership_start_filetime,division_id,squadron_id,base_id,title_mask,block_roles,policy_version) VALUES(?1,?2,?3,NULL,NULL,NULL,?4,0,1)")?.execute(params![character, corporation, created, [0u8; 8].as_slice()],
    )?;
    Ok(())
}
impl Storage {
    /// Explicit controlled-world origin recovery, never a migration/read fallback.
    pub fn initialize_corporation_members(&self) -> Result<usize> {
        self.call(|conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "corporation_members")?;
            universe::require_empty_new_universe(&tx)?;
            let invalid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c
                 LEFT JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id
                 LEFT JOIN character_profiles p ON p.character_id=c.id
                 LEFT JOIN character_service_initializations s ON s.character_id=c.id
                 LEFT JOIN current_corporation_memberships m ON m.character_id=c.id
                 WHERE NOT EXISTS(SELECT 1 FROM corporation_member_metadata d WHERE d.character_id=c.id)
                   AND (cr.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL OR m.character_id IS NULL
                   OR cr.ship_item_id<>p.ship_item_id OR cr.name<>c.name COLLATE NOCASE
                   OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1
                   OR m.start_filetime<>p.created_filetime OR m.corporation_id<>p.corporation_id))")?.query_row([covered_through], |r|r.get(0),
            )?;
            if invalid {return Err(Error::Conflict("unexplained member origin in this universe"));}
            let count=tx.prepare_cached("INSERT INTO corporation_member_metadata(character_id,corporation_id,membership_start_filetime,division_id,squadron_id,base_id,title_mask,block_roles,policy_version)
                 SELECT m.character_id,m.corporation_id,m.start_filetime,NULL,NULL,NULL,X'0000000000000000',0,1
                 FROM (SELECT * FROM current_corporation_memberships WHERE character_id>?1) m
                 WHERE NOT EXISTS(SELECT 1 FROM corporation_member_metadata d WHERE d.character_id=m.character_id)")?.execute([covered_through],
            )?;
            crate::startup_coverage::cover_characters(&tx, "corporation_members")?; tx.commit()?;Ok(count)
        })
    }
    pub fn corporation_member_snapshot(
        &self,
        account_id: u64,
        selected_character: u64,
        context_revision: u64,
        member_character: u64,
    ) -> Result<CorporationMemberSnapshot> {
        let (account, selected, revision, member) = (
            id(account_id)?,
            id(selected_character)?,
            id(context_revision)?,
            id(member_character)?,
        );
        self.read(move|conn| {
            let tx=conn.transaction()?;
            let context=corporation_lookup::context_in_transaction(&tx,account,selected,revision)?;
            let member_account:Option<i64>=tx.prepare_cached("SELECT c.account_id FROM characters c JOIN current_corporation_memberships m ON m.character_id=c.id
                 WHERE c.id=?1 AND m.corporation_id=?2")?.query_row(params![member,id(context.membership.corporation_id)?], |r|r.get(0),
            ).optional()?;
            let member_account=member_account.ok_or(Error::NotFound)?;
            let member_profile=characters::detail_snapshot_in_transaction(&tx,member_account,member)?;
            let membership=character_services::membership_in_transaction(&tx,member)?;
            type Metadata=(i64,i64,Option<u32>,Option<u32>,Option<u32>,Vec<u8>,bool,i64);
            let metadata:Option<Metadata>=tx.prepare_cached("SELECT corporation_id,membership_start_filetime,division_id,squadron_id,base_id,title_mask,block_roles,policy_version
                 FROM corporation_member_metadata WHERE character_id=?1")?.query_row([member], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)),
            ).optional()?;
            let (corp,start,division_id,squadron_id,base_id,mask,block_roles,policy)=metadata.ok_or(Error::IncompleteCharacterProfile)?;
            if corp!=id(membership.corporation_id)? || start!=id(membership.start_filetime)? || !(1..=2).contains(&policy)
                || mask.len()!=8
                || (policy==1 && (mask.as_slice()!=[0u8;8] || block_roles || division_id.is_some() || squadron_id.is_some() || base_id.is_some())) {
                return Err(Error::Integrity("unsupported or stale member metadata".into()));
            }
            let title_mask=u64::from_le_bytes(mask.as_slice().try_into().map_err(|_|Error::Integrity("member title mask width".into()))?);
            tx.commit()?;
            Ok(CorporationMemberSnapshot{context,member_profile,membership,division_id,squadron_id,base_id,title_mask,block_roles})
        })
    }
}
