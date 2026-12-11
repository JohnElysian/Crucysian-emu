//! Source-validated certificate claims and visibility updates.
use super::{
    Error, Result, Storage, characters, id,
    skills::{self, SkillRequest},
};
use crucysian_domain::skills::SkillRules;
use rusqlite::{Transaction, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE certificate_write_permits(character_id INTEGER PRIMARY KEY REFERENCES characters(id));
      CREATE TABLE certificate_visibility_audit(event_id INTEGER PRIMARY KEY AUTOINCREMENT,character_id INTEGER NOT NULL REFERENCES characters(id),certificate_id INTEGER NOT NULL,occurred INTEGER NOT NULL CHECK(occurred>0),old_flags INTEGER NOT NULL CHECK(old_flags IN(0,1)),new_flags INTEGER NOT NULL CHECK(new_flags IN(0,1)),CHECK(old_flags<>new_flags));
      CREATE TRIGGER certificate_grant_authorized BEFORE INSERT ON character_certificate_grants WHEN NOT EXISTS(SELECT 1 FROM certificate_write_permits WHERE character_id=NEW.character_id) OR EXISTS(SELECT 1 FROM character_certificate_grants WHERE character_id=NEW.character_id AND certificate_id=NEW.certificate_id) BEGIN SELECT RAISE(ABORT,'certificate claim requires authorized transaction'); END;
      CREATE TRIGGER certificate_update_authorized BEFORE UPDATE ON character_certificate_grants WHEN NEW.character_id<>OLD.character_id OR NEW.certificate_id<>OLD.certificate_id OR NEW.grant_filetime<>OLD.grant_filetime OR NOT EXISTS(SELECT 1 FROM certificate_write_permits WHERE character_id=OLD.character_id) BEGIN SELECT RAISE(ABORT,'certificate update requires authorized transaction'); END;
      CREATE TRIGGER certificate_grant_revision AFTER INSERT ON character_certificate_grants BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER certificate_update_revision AFTER UPDATE ON character_certificate_grants BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER certificate_visibility_audit_no_update BEFORE UPDATE ON certificate_visibility_audit BEGIN SELECT RAISE(ABORT,'certificate history immutable'); END;
      CREATE TRIGGER certificate_visibility_audit_no_delete BEFORE DELETE ON certificate_visibility_audit BEGIN SELECT RAISE(ABORT,'certificate history immutable'); END;
    "#)?;
    Ok(())
}
#[derive(Debug, Clone, Default)]
pub struct CertificatePrerequisites {
    pub skills: Vec<(u32, u8)>,
    pub certificates: Vec<u32>,
}
#[derive(Debug, Clone)]
pub struct CertificateRules {
    pub generation: u64,
    pub manifest: [u8; 32],
    pub certificates: BTreeMap<u32, CertificatePrerequisites>,
}
pub enum CertificateMutation {
    Grant { ids: Vec<u32>, batch: bool },
    Visibility { updates: Vec<(u32, u8)> },
}
impl Storage {
    /// Requirements come from the independently verified target relationship
    /// catalog. All skill and ownership checks and writes share one transaction.
    pub fn mutate_certificates(
        &self,
        request: SkillRequest,
        skill_rules: Arc<SkillRules>,
        rules: Arc<CertificateRules>,
        mutation: CertificateMutation,
    ) -> Result<Vec<u32>> {
        if rules.generation != skill_rules.generation()
            || rules.manifest != *skill_rules.manifest_sha256()
        {
            return Err(Error::Conflict("certificate skill source differs"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let character=id(request.character_id)?;let profile=characters::snapshot_in_transaction(&tx,id(request.account_id)?,character)?;
            if profile.delete_prepare_time.is_some_and(|v|v>0) || Some(profile.context_revision)!=request.expected_context_revision || profile.catalog_generation!=rules.generation || profile.catalog_manifest_sha256!=rules.manifest {return Err(Error::Conflict("certificate selection changed"));}
            let origin:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_certificate_initializations WHERE character_id=?1 AND policy_version=1 AND created_filetime=?2)")?.query_row(params![character,id(profile.created_filetime)?],|r|r.get(0))?;
            if !origin {return Err(Error::IncompleteCharacterProfile);}
            let snapshot=skills::current_snapshot_in_transaction(&tx,request,&skill_rules,evaluator.as_ref())?;
            let levels=snapshot.skills.iter().map(|s|(s.type_id,s.level)).collect::<BTreeMap<_,_>>();
            let mut owned={let mut q=tx.prepare_cached("SELECT certificate_id FROM character_certificate_grants WHERE character_id=?1 ORDER BY certificate_id LIMIT 4097")?;let out=q.query_map([character],|r|r.get::<_,u32>(0))?.collect::<std::result::Result<BTreeSet<_>,_>>()?;out};
            if owned.len()>4096||owned.iter().any(|v|!rules.certificates.contains_key(v)) {return Err(Error::Integrity("invalid certificate ownership".into()));}
            tx.prepare_cached("INSERT INTO certificate_write_permits VALUES(?1)")?.execute([character])?;
            let mut changed=Vec::new();
            match mutation {
                CertificateMutation::Grant{ids,batch}=>{
                    if ids.is_empty()||ids.len()>4096||ids.iter().copied().collect::<BTreeSet<_>>().len()!=ids.len() {return Err(Error::Invalid("invalid certificate request"));}
                    for certificate in ids {
                        let req=rules.certificates.get(&certificate).ok_or(Error::Invalid("unknown certificate"))?;
                        let rejection=if owned.contains(&certificate) {Some("certificate already owned")} else if !req.skills.iter().all(|(kind,level)|levels.get(kind).copied().unwrap_or(0)>=*level) {Some("certificate skill prerequisites")} else if !req.certificates.iter().all(|p|owned.contains(p)) {Some("certificate parent prerequisites")} else {None};
                        if let Some(reason)=rejection {if batch {continue;}return Err(Error::Conflict(reason));}
                        tx.prepare_cached("INSERT INTO character_certificate_grants VALUES(?1,?2,?3,0)")?.execute(params![character,certificate,id(request.now_filetime)?])?;
                        owned.insert(certificate);changed.push(certificate);
                    }
                }
                CertificateMutation::Visibility{updates}=>{
                    if updates.len()>4096||updates.iter().map(|p|p.0).collect::<BTreeSet<_>>().len()!=updates.len() {return Err(Error::Invalid("invalid certificate visibility request"));}
                    for (certificate,flags) in updates {if flags>1 {return Err(Error::Invalid("invalid certificate visibility"));} if !owned.contains(&certificate) {return Err(Error::Conflict("certificate not owned"));}
                        let old:u8=tx.prepare_cached("SELECT visibility_flags FROM character_certificate_grants WHERE character_id=?1 AND certificate_id=?2")?.query_row(params![character,certificate],|r|r.get(0))?;
                        if old!=flags {tx.prepare_cached("UPDATE character_certificate_grants SET visibility_flags=?3 WHERE character_id=?1 AND certificate_id=?2")?.execute(params![character,certificate,flags])?;tx.prepare_cached("INSERT INTO certificate_visibility_audit(character_id,certificate_id,occurred,old_flags,new_flags) VALUES(?1,?2,?3,?4,?5)")?.execute(params![character,certificate,id(request.now_filetime)?,old,flags])?;changed.push(certificate);}
                    }
                }
            }
            tx.prepare_cached("DELETE FROM certificate_write_permits WHERE character_id=?1")?.execute([character])?;tx.commit()?;Ok(changed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn claims_check_owned_skills_and_certificates_and_visibility_is_durable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("certificates.sqlite");
        let db = fixture(&path)?;
        let creation = command(1, "Certificate Pilot", 95);
        let skills = Arc::clone(creation.starter_skills.rules());
        let made = db.create_character_transaction(creation)?;
        let request = SkillRequest {
            account_id: 1,
            character_id: made.character_id,
            now_filetime: 100,
            at_sim_time: 100,
            expected_context_revision: Some(1),
        };
        let rules = Arc::new(CertificateRules {
            generation: 1,
            manifest: [0xab; 32],
            certificates: BTreeMap::from([
                (
                    1,
                    CertificatePrerequisites {
                        skills: vec![(3300, 1)],
                        certificates: vec![],
                    },
                ),
                (
                    2,
                    CertificatePrerequisites {
                        skills: vec![],
                        certificates: vec![1],
                    },
                ),
                (
                    3,
                    CertificatePrerequisites {
                        skills: vec![(3300, 5)],
                        certificates: vec![],
                    },
                ),
            ]),
        });
        assert!(
            db.mutate_certificates(
                request,
                Arc::clone(&skills),
                Arc::clone(&rules),
                CertificateMutation::Grant {
                    ids: vec![2],
                    batch: false
                }
            )
            .is_err()
        );
        assert_eq!(
            db.mutate_certificates(
                request,
                Arc::clone(&skills),
                Arc::clone(&rules),
                CertificateMutation::Grant {
                    ids: vec![1, 2, 3],
                    batch: true
                }
            )?,
            vec![1, 2]
        );
        db.mutate_certificates(
            request,
            Arc::clone(&skills),
            Arc::clone(&rules),
            CertificateMutation::Visibility {
                updates: vec![(1, 1)],
            },
        )?;
        let owned = db.character_certificates_snapshot(1, made.character_id, 1, None)?;
        assert_eq!(owned.certificates.len(), 2);
        assert_eq!(
            owned
                .certificates
                .iter()
                .map(|v| (v.certificate_id, v.visibility_flags))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 0)]
        );
        let public =
            db.character_certificates_snapshot(1, made.character_id, 1, Some(made.character_id))?;
        assert_eq!(public.certificates.len(), 1);
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        let saved = reopened.character_certificates_snapshot(1, made.character_id, 1, None)?;
        assert_eq!(saved.certificates.len(), 2);
        assert_eq!(saved.certificates[0].visibility_flags, 1);
        reopened.shutdown()?;
        Ok(())
    }
}
