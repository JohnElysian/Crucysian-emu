//! Explicit certificate ownership, distinct from qualifying skill levels.
//! V1 has no claim/visibility mutation; unknown legacy origins are not empty.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const NEW_CERTIFICATE_POLICY: u64 = 1;
const MAX_CERTIFICATES: usize = 4096;
pub struct CertificateGrant {
    pub certificate_id: u32,
    pub grant_filetime: u64,
    pub visibility_flags: u8,
}
pub struct CharacterCertificatesSnapshot {
    pub profile: CharacterStateSnapshot,
    pub target_profile: CharacterStateSnapshot,
    pub certificates: Vec<CertificateGrant>,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE character_certificate_initializations(
      character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
      policy_version INTEGER NOT NULL CHECK(policy_version=1),
      created_filetime INTEGER NOT NULL CHECK(created_filetime>0),
      initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>=created_filetime),
      origin_kind INTEGER NOT NULL CHECK(origin_kind IN(1,2)));
      CREATE TABLE character_certificate_grants(
      character_id INTEGER NOT NULL REFERENCES character_certificate_initializations(character_id),
      certificate_id INTEGER NOT NULL CHECK(certificate_id>0),
      grant_filetime INTEGER NOT NULL CHECK(grant_filetime>0),
      visibility_flags INTEGER NOT NULL CHECK(visibility_flags IN(0,1)),
      PRIMARY KEY(character_id,certificate_id));
      CREATE TRIGGER certificate_origin_no_replace BEFORE INSERT ON character_certificate_initializations
        WHEN EXISTS(SELECT 1 FROM character_certificate_initializations WHERE character_id=NEW.character_id)
        BEGIN SELECT RAISE(ABORT,'certificate origin cannot be replaced'); END;
      CREATE TRIGGER certificate_origin_no_update BEFORE UPDATE ON character_certificate_initializations
        BEGIN SELECT RAISE(ABORT,'certificate origin is immutable'); END;
      CREATE TRIGGER certificate_origin_no_delete BEFORE DELETE ON character_certificate_initializations
        BEGIN SELECT RAISE(ABORT,'certificate origin is immutable'); END;
      CREATE TRIGGER certificate_grants_no_delete BEFORE DELETE ON character_certificate_grants
        BEGIN SELECT RAISE(ABORT,'certificate removal is not implemented'); END;
      CREATE TRIGGER certificate_origin_revision AFTER INSERT ON character_certificate_initializations
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;")?;
    Ok(())
}
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid("certificate creation identity/time"));
    }
    let origin:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s USING(character_id)
         WHERE p.character_id=?1 AND p.created_filetime=?2 AND s.initialized_filetime=?2 AND s.policy_version=1
         AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.character_id=?1))")?.query_row(params![character,created],|r|r.get(0),
    )?;
    if !origin {
        return Err(Error::Invalid("certificate origin is not genuine creation"));
    }
    tx.prepare_cached("INSERT INTO character_certificate_initializations VALUES(?1,1,?2,?2,1)")?.execute(params![character, created],
    )?;
    Ok(())
}
impl Storage {
    /// Explicit controlled-server policy choice. Never invoked by migration or
    /// a read, and never used to classify an imported character as unclaimed.
    pub fn initialize_character_certificates(&self) -> Result<usize> {
        let now = id(crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("certificate initialization clock"))?)?;
        self.call(move|conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "character_certificates")?;
            universe::require_empty_new_universe(&tx)?;
            let records:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM character_certificate_grants WHERE character_id>?1) g LEFT JOIN character_certificate_initializations i ON i.character_id=g.character_id WHERE i.character_id IS NULL)")?.query_row([covered_through],|r|r.get(0))?;
            if records{return Err(Error::Conflict("certificate origin recovery found unexplained grants"));}
            let invalid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?2) c
                 LEFT JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id
                 LEFT JOIN character_profiles p ON p.character_id=c.id
                 LEFT JOIN character_service_initializations s ON s.character_id=c.id
                 WHERE NOT EXISTS(SELECT 1 FROM character_certificate_initializations i WHERE i.character_id=c.id)
                   AND (cr.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL
                   OR cr.ship_item_id<>p.ship_item_id OR cr.name<>c.name COLLATE NOCASE
                   OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1 OR p.created_filetime>?1))")?.query_row(rusqlite::params![now, covered_through],|r|r.get(0),
            )?;
            if invalid{return Err(Error::Conflict("unexplained character certificate origin"));}
            let count=tx.prepare_cached("INSERT INTO character_certificate_initializations
                 SELECT p.character_id,1,p.created_filetime,?1,2 FROM (SELECT * FROM character_profiles WHERE character_id>?2) p
                 WHERE NOT EXISTS(SELECT 1 FROM character_certificate_initializations i WHERE i.character_id=p.character_id)")?.execute(rusqlite::params![now, covered_through],
            )?;
            crate::startup_coverage::cover_characters(&tx, "character_certificates")?; tx.commit()?;Ok(count)
        })
    }
    pub fn character_certificates_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        public_character: Option<u64>,
    ) -> Result<CharacterCertificatesSnapshot> {
        let (account, character, revision) =
            (id(account_id)?, id(character_id)?, id(context_revision)?);
        let target = public_character.map(id).transpose()?.unwrap_or(character);
        self.call(move|conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|t|t>0) {
                return Err(Error::Conflict("certificate selected context changed"));
            }
            let target_profile=if target==character {profile.clone()}else{
                let target_account:i64=tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([target],|r|r.get(0)).optional()?.ok_or(Error::NotFound)?;
                characters::detail_snapshot_in_transaction(&tx,target_account,target)?
            };
            let marker:Option<(i64,i64,i64,i64)>=tx.prepare_cached("SELECT policy_version,created_filetime,initialized_filetime,origin_kind FROM character_certificate_initializations WHERE character_id=?1")?.query_row([target],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
            ).optional()?;
            let (policy,created,initialized,origin)=marker.ok_or(Error::IncompleteCharacterProfile)?;
            if policy!=1 || created!=id(target_profile.created_filetime)? || initialized<created || !matches!(origin,1|2) || (origin==1&&initialized!=created) {
                return Err(Error::Integrity("invalid certificate initialization".into()));
            }
            let mut certificates=Vec::new();
            {
                let mut stmt=tx.prepare_cached("SELECT certificate_id,grant_filetime,visibility_flags FROM character_certificate_grants WHERE character_id=?1 AND (?2=0 OR visibility_flags=1) ORDER BY certificate_id LIMIT 4097")?;
                let rows=stmt.query_map(params![target,public_character.is_some()],|r|Ok((r.get::<_,u32>(0)?,r.get::<_,i64>(1)?,r.get::<_,u8>(2)?)))?;
                for row in rows {
                    let (certificate_id,grant,visibility_flags)=row?;
                    if certificates.len()==MAX_CERTIFICATES || certificate_id==0 || grant<created || visibility_flags>1 {
                        return Err(Error::Integrity("invalid/bounded certificate grant record".into()));
                    }
                    certificates.push(CertificateGrant{certificate_id,grant_filetime:grant as u64,visibility_flags});
                }
            }
            tx.commit()?;Ok(CharacterCertificatesSnapshot{profile,target_profile,certificates})
        })
    }
}
