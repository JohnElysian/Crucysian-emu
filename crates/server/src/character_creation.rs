//! Character creation backed by one durable authority transaction.
//! Character selection and entry into the world remain independent services.
use crate::{
    blocking_work::BlockingWork,
    character_creation_policy::CharacterCreationPolicy,
    character_customization::{CharacterCustomizationCatalog, MembershipPolicy},
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::character_names::character_name_policy_error;
use crucysian_domain::skills::StarterSkillManifest;
use crucysian_protocol::{Graph, Limits, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{CreateCharacterCommand, Storage};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone)]
pub struct CharacterCreationService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    policy: Arc<CharacterCreationPolicy>,
    customization: Arc<CharacterCustomizationCatalog>,
    starter_skills: Arc<BTreeMap<u32, Arc<StarterSkillManifest>>>,
}
impl CharacterCreationService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        policy: Arc<CharacterCreationPolicy>,
        customization: Arc<CharacterCustomizationCatalog>,
        starter_skills: Arc<BTreeMap<u32, Arc<StarterSkillManifest>>>,
    ) -> Result<Self> {
        ensure!(strings.len() == 195, "invalid creation string table");
        let expected_manifest = hash_bytes(policy.manifest_sha256())?;
        ensure!(
            starter_skills.len() == 4
                && [1, 2, 4, 8]
                    .iter()
                    .all(
                        |race| starter_skills.get(race).is_some_and(|manifest| manifest
                            .rules()
                            .generation()
                            == policy.generation()
                            && manifest.rules().manifest_sha256() == &expected_manifest)
                    ),
            "incomplete starter skill policies"
        );
        ensure!(
            customization.matches_baseline(policy.baseline())
                && customization.matches_strings(&strings)
                && policy.baseline().proof()?.uses_storage(&storage),
            "creation services must share the exact publication and storage authority"
        );
        Ok(Self {
            storage,
            work,
            strings,
            policy,
            customization,
            starter_skills,
        })
    }
    fn create(&self, account: u64, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            method == b"CreateCharacterWithDoll",
            "unsupported creation method"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "creation takes no keyword arguments"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            anyhow::bail!("invalid creation arguments")
        };
        ensure!(args.len() == 7, "creation requires seven arguments");
        // Names are stored composed, in any script.
        let name = crucysian_domain::text::composed(&crate::wire::client_text(
            graph,
            args[0],
            &self.strings,
        )?);
        let name = name.as_str();
        ensure!(
            character_name_policy_error(name).is_none(),
            "character name violates configured policy"
        );
        let integer = |index: usize| -> Result<i64> {
            if let Some(Value::Int(value)) = graph.nodes.get(args[index]) {
                Ok(*value)
            } else {
                anyhow::bail!("invalid creation choice type")
            }
        };
        let bloodline = integer(1)?;
        let gender = integer(2)?;
        let ancestry = integer(3)?;
        let school = integer(6)?;
        let (choice, location) = self
            .policy
            .validate_selection(bloodline, ancestry, school, gender)?;
        let customization = self.customization.validate(
            graph,
            args[4],
            args[5],
            gender,
            bloodline,
            Limits {
                bytes: 2 * 1024 * 1024,
                nodes: 65_536,
                depth: 32,
                container_items: 16_384,
                shared: 65_536,
            },
            MembershipPolicy::MembershipOnly,
        )?;
        ensure!(
            customization.generation() == self.policy.generation()
                && customization.manifest_sha256() == self.policy.manifest_sha256(),
            "creation catalogs belong to different publications"
        );
        let mut digest = Sha256::new();
        digest.update(b"crucysian-character-request-v1\0");
        digest.update(account.to_le_bytes());
        digest.update((name.len() as u32).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update(self.policy.identity());
        digest.update(customization.canonical_sha256());
        let starter_skills = Arc::clone(
            self.starter_skills
                .get(&(choice.race_id as u32))
                .context("starter skill policy missing for race")?,
        );
        ensure!(
            starter_skills.rules().manifest_sha256() == &hash_bytes(self.policy.manifest_sha256())?,
            "starter skill publication mismatch"
        );
        digest.update(starter_skills.identity());
        digest.update(
            crucysian_storage::character_services::NEW_CHARACTER_POLICY_VERSION.to_le_bytes(),
        );
        digest.update(crucysian_storage::character_services::CURRENCY_POLICY_VERSION.to_le_bytes());
        digest
            .update(crucysian_storage::character_services::ISK_MINOR_UNITS_PER_UNIT.to_le_bytes());
        digest
            .update(crucysian_storage::character_services::AUR_MINOR_UNITS_PER_UNIT.to_le_bytes());
        digest.update(crucysian_storage::character_sheet::NEW_CHARACTER_SHEET_POLICY.to_le_bytes());
        digest.update(crucysian_storage::standings::NEW_STANDINGS_POLICY_VERSION.to_le_bytes());
        digest.update(
            crucysian_storage::agent_journal::NEW_AGENT_JOURNAL_POLICY_VERSION.to_le_bytes(),
        );
        for value in [
            choice.bloodline_id,
            choice.gender_id,
            choice.ancestry_id,
            choice.school_id,
        ] {
            digest.update(value.to_le_bytes());
        }
        let filetime = crate::clock::filetime_now()?;
        let (appearance_v1, portrait_v1) = customization.into_blobs();
        let command = CreateCharacterCommand {
            account_id: account,
            name: name.to_owned(),
            bloodline_id: choice.bloodline_id as u64,
            race_id: choice.race_id as u64,
            gender_id: u8::try_from(choice.gender_id)?,
            ancestry_id: choice.ancestry_id as u64,
            school_id: choice.school_id as u64,
            corporation_id: choice.corporation_id as u64,
            station_id: location.station_id as u64,
            solar_system_id: location.solar_system_id as u64,
            constellation_id: location.constellation_id as u64,
            region_id: location.region_id as u64,
            ship_type_id: choice.ship_type_id as u64,
            appearance_v1,
            portrait_v1,
            request_sha256: digest.finalize().into(),
            created_filetime: filetime,
            catalog_generation: self.policy.generation(),
            catalog_manifest_sha256: hash_bytes(self.policy.manifest_sha256())?,
            policy_version: self.policy.version(),
            starter_skills,
        };
        let created = self.storage.create_character_transaction(command)?;
        Ok(Arc::new(Graph {
            root: 0,
            nodes: vec![Value::Int(i64::try_from(created.character_id)?)],
        }))
    }
}
impl CharacterCreationService {
    /// Every skill the training rules know, at level V, for a new pilot: what
    /// `/allskills` grants (the skill service's resolved manifest), as starter skills.
    pub fn all_skills_manifest(&self) -> Result<Arc<StarterSkillManifest>> {
        let rules = Arc::clone(
            self.starter_skills
                .values()
                .next()
                .context("starter skill policy missing")?
                .rules(),
        );
        let grants = rules
            .type_ids()
            .map(|type_id| crucysian_domain::skills::SkillGrant { type_id, level: 5 })
            .collect();
        Ok(Arc::new(StarterSkillManifest::new(
            1,
            rules,
            grants,
            crucysian_domain::skills::TrainingAttributes::new([19.0, 20.0, 20.0, 20.0, 20.0])?,
        )?))
    }
    /// Create a pilot the way `CreateCharacterWithDoll` does: the same selection
    /// checks, the same kind of request digest and the one creation transaction. The
    /// rush benchmark's pilots differ only in where they start (`place`: station,
    /// system, constellation, region), the hull they start in, their starter skills
    /// and their appearance, which is copied from a created pilot (`template`).
    pub fn seed_pilot(
        &self,
        account: u64,
        name: &str,
        template: &crucysian_storage::CreationTemplate,
        place: (u64, u64, u64, u64),
        ship_type_id: u64,
        starter_skills: &Arc<StarterSkillManifest>,
    ) -> Result<crucysian_storage::CreatedCharacter> {
        ensure!(
            character_name_policy_error(name).is_none(),
            "invalid seeded character name"
        );
        let (choice, _) = self.policy.validate_selection(
            template.bloodline_id as i64,
            template.ancestry_id as i64,
            template.school_id as i64,
            i64::from(template.gender_id),
        )?;
        let mut digest = Sha256::new();
        digest.update(b"crucysian-seeded-character-v1\0");
        digest.update(account.to_le_bytes());
        digest.update((name.len() as u32).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update(self.policy.identity());
        digest.update(&template.appearance_v1);
        digest.update(&template.portrait_v1);
        digest.update(starter_skills.identity());
        digest.update(ship_type_id.to_le_bytes());
        digest.update(place.0.to_le_bytes());
        let command = CreateCharacterCommand {
            account_id: account,
            name: name.to_owned(),
            bloodline_id: choice.bloodline_id as u64,
            race_id: choice.race_id as u64,
            gender_id: u8::try_from(choice.gender_id)?,
            ancestry_id: choice.ancestry_id as u64,
            school_id: choice.school_id as u64,
            corporation_id: choice.corporation_id as u64,
            station_id: place.0,
            solar_system_id: place.1,
            constellation_id: place.2,
            region_id: place.3,
            ship_type_id,
            appearance_v1: template.appearance_v1.clone(),
            portrait_v1: template.portrait_v1.clone(),
            request_sha256: digest.finalize().into(),
            created_filetime: crate::clock::filetime_now()?,
            catalog_generation: self.policy.generation(),
            catalog_manifest_sha256: hash_bytes(self.policy.manifest_sha256())?,
            policy_version: self.policy.version(),
            starter_skills: Arc::clone(starter_skills),
        };
        Ok(self.storage.create_character_transaction(command)?)
    }
}
fn hash_bytes(text: &str) -> Result<[u8; 32]> {
    ensure!(text.len() == 64, "invalid creation manifest identity");
    let mut bytes = [0u8; 32];
    for (out, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *out = u8::from_str_radix(std::str::from_utf8(pair)?, 16)
            .context("invalid creation manifest digest")?;
    }
    Ok(bytes)
}
impl ServiceHandler for CharacterCreationService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "creation session belongs to a different authority"
            );
            let command = request.clone();
            let account = session.account().id;
            let service = self.clone();
            self.work
                .submit(move || service.create(account, &command))?
                .await?
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
