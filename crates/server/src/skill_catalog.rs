//! Immutable source-derived skill definitions, not character training state.
use crate::{
    bulk_service::BulkBaseline, dogma_static::DogmaStaticCatalog,
    static_catalog::InventoryTypeCatalog, type_requirements::TypeRequirements,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::skills::skill_sp_threshold;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

const SKILL_CATEGORY: u32 = 16;
const RANK: u32 = 275;
const PRIMARY: u32 = 180;
const SECONDARY: u32 = 181;
const MAX_SKILLS: usize = 250_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillPrerequisite {
    pub type_id: u32,
    pub level: u8,
}
/// A source definition may have more than one underlying issue. Cycles take
/// precedence over missing training fields and their dependents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    MissingTrainingAttributes,
    CyclicOrDependsOnCycle,
    DependsOnMissingTrainingAttributes,
}
struct Candidate {
    type_id: u32,
    rank: Option<f64>,
    primary: Option<u32>,
    secondary: Option<u32>,
    prerequisites: Box<[SkillPrerequisite]>,
}
#[derive(Debug)]
pub struct SkillDefinition {
    pub type_id: u32,
    pub rank: f64,
    pub primary_attribute: u32,
    pub secondary_attribute: u32,
    prerequisites: Box<[SkillPrerequisite]>,
}
impl SkillDefinition {
    pub fn prerequisites(&self) -> &[SkillPrerequisite] {
        &self.prerequisites
    }
    pub fn sp_threshold(&self, level: u8) -> Result<u64> {
        Ok(skill_sp_threshold(self.rank, level)?)
    }
}
pub struct SkillCatalog {
    baseline: Arc<BulkBaseline>,
    types: Arc<InventoryTypeCatalog>,
    dogma: Arc<DogmaStaticCatalog>,
    requirements: Arc<TypeRequirements>,
    skills: Box<[SkillDefinition]>,
    all_ids: Box<[u32]>,
    unavailable: Box<[(u32, UnavailableReason)]>,
    grant_only: Box<[crucysian_domain::skills::GrantOnlySkillRuleSpec]>,
    administrative: Box<[crucysian_domain::skills::AdministrativeSkillRuleSpec]>,
    unpublished: Box<[u32]>,
}
impl SkillCatalog {
    /// Immutable target rules for storage. No character state or alternative
    /// rank/prerequisite implementation is kept in the server adapter.
    pub fn training_rules(&self) -> Result<Arc<crucysian_domain::skills::SkillRules>> {
        self.training_rules_with_subscription(false)
    }
    /// Apply the project's explicit trial policy using source dogma attribute
    /// 1047; no restriction is inferred from a missing value.
    pub fn training_rules_with_subscription(
        &self,
        enforce: bool,
    ) -> Result<Arc<crucysian_domain::skills::SkillRules>> {
        use crucysian_domain::skills::{
            SkillPrerequisite as Requirement, SkillRuleSpec, SkillRules,
        };
        let mut manifest = [0_u8; 32];
        ensure!(
            self.manifest_sha256().len() == 64,
            "invalid skill source manifest"
        );
        for (at, byte) in manifest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&self.manifest_sha256()[at * 2..at * 2 + 2], 16)?;
        }
        let specs = self
            .skills()
            .iter()
            .map(|s| SkillRuleSpec {
                type_id: s.type_id,
                rank: s.rank,
                primary_attribute: s.primary_attribute,
                secondary_attribute: s.secondary_attribute,
                prerequisites: s
                    .prerequisites()
                    .iter()
                    .map(|p| Requirement {
                        type_id: p.type_id,
                        level: p.level,
                    })
                    .collect(),
            })
            .collect();
        let mut rules = SkillRules::with_grant_only(
            self.generation(),
            manifest,
            specs,
            self.grant_only.to_vec(),
        )?
        .with_administrative_rules(self.administrative.to_vec())?;
        if enforce {
            let default = self
                .dogma
                .attribute(1047)
                .context("trial skill attribute missing")?
                .default_value
                .context("trial skill default missing")?;
            let mut forbidden = BTreeSet::new();
            for ty in rules.type_ids() {
                let value = self.dogma.type_override(ty, 1047)?.unwrap_or(default);
                ensure!(
                    value == 0.0 || value == 1.0,
                    "invalid trial skill attribute value"
                );
                if value == 1.0 {
                    forbidden.insert(ty);
                }
            }
            rules = rules.with_trial_policy(forbidden)?;
        }
        Ok(Arc::new(rules))
    }
    /// Explicit Crucysian rookie policy version 1, not a recovered historical
    /// grant package. All IDs, ranks and prerequisite closure must exist in the
    /// verified target skill catalog. Totals come only from those item grants.
    pub fn starter_manifests(
        &self,
    ) -> Result<BTreeMap<u32, Arc<crucysian_domain::skills::StarterSkillManifest>>> {
        use crucysian_domain::skills::{SkillGrant, StarterSkillManifest, TrainingAttributes};
        let rules = self.training_rules()?;
        let racial_names = [
            "Caldari Frigate",
            "Minmatar Frigate",
            "Amarr Frigate",
            "Gallente Frigate",
        ];
        let rows = self
            .baseline
            .proof()?
            .load_verified_source(600_004, 128 * 1024 * 1024)?;
        let id_column = rows
            .columns()
            .iter()
            .position(|c| c.name == "typeID")
            .context("verified type ID column missing")?;
        let name_column = rows
            .columns()
            .iter()
            .position(|c| c.name == "typeName")
            .context("verified type name column missing")?;
        let mut racial_ids = BTreeMap::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            if let crucysian_cache::native_bulk::NormalizedCell::Text(name) = row.cells[name_column]
            {
                let name = std::str::from_utf8(name)?;
                if racial_names.contains(&name) {
                    let crucysian_cache::native_bulk::NormalizedCell::Integer(id) =
                        row.cells[id_column]
                    else {
                        anyhow::bail!("invalid racial skill ID");
                    };
                    let id = u32::try_from(id)?;
                    self.get(id)?;
                    ensure!(
                        racial_ids.insert(name.to_owned(), id).is_none(),
                        "duplicate racial skill name"
                    );
                }
            }
        }
        ensure!(
            racial_ids.len() == 4,
            "target racial frigate skills missing"
        );
        let mut result = BTreeMap::new();
        // Engineering, Electronics, Science, Mechanic, Mining, Gunnery,
        // Spaceship Command and Navigation, plus racial frigate and turret.
        for (race, frigate_name, turret) in [
            (1, "Caldari Frigate", 3301),
            (2, "Minmatar Frigate", 3302),
            (4, "Amarr Frigate", 3303),
            (8, "Gallente Frigate", 3301),
        ] {
            let frigate = *racial_ids
                .get(frigate_name)
                .context("racial frigate skill missing")?;
            let mut levels: BTreeMap<u32, u8> = [
                (3413, 3),
                (3426, 3),
                (3402, 3),
                (3392, 3),
                (3386, 2),
                (3300, 3),
                (3327, 3),
                (3449, 3),
                (frigate, 2),
                (turret, 3),
            ]
            .into_iter()
            .collect();
            loop {
                let before = levels.clone();
                for id in before.keys() {
                    for p in &rules.get(*id)?.prerequisites {
                        levels
                            .entry(p.type_id)
                            .and_modify(|level| *level = (*level).max(p.level))
                            .or_insert(p.level);
                    }
                }
                if levels == before {
                    break;
                }
            }
            let grants = levels
                .into_iter()
                .map(|(type_id, level)| SkillGrant { type_id, level })
                .collect();
            result.insert(
                race,
                Arc::new(StarterSkillManifest::new(
                    1,
                    Arc::clone(&rules),
                    grants,
                    // Target IDs164..168: charisma19 and the other four20
                    // satisfy the source remap budget of99 (01750:3019).
                    TrainingAttributes::new([19.0, 20.0, 20.0, 20.0, 20.0])?,
                )?),
            );
        }
        Ok(result)
    }
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        types: Arc<InventoryTypeCatalog>,
        dogma: Arc<DogmaStaticCatalog>,
    ) -> Result<Self> {
        ensure!(
            types.matches_baseline(&baseline) && dogma.matches_catalogs(&baseline, &types),
            "skill catalog baseline or type identity mismatch"
        );
        // Publication is read from the same verified type source, not inferred
        // from group 505 or the set of trainable skills.
        let skill_ids = types
            .facts()
            .iter()
            .filter(|fact| fact.category_id == SKILL_CATEGORY)
            .map(|fact| fact.type_id)
            .collect::<BTreeSet<_>>();
        let rows = baseline
            .proof()?
            .load_verified_source(600_004, 128 * 1024 * 1024)?;
        let id_column = rows
            .columns()
            .iter()
            .position(|c| c.name == "typeID")
            .context("skill type ID column missing")?;
        let published_column = rows
            .columns()
            .iter()
            .position(|c| c.name == "published")
            .context("skill publication column missing")?;
        let mut seen = BTreeSet::new();
        let mut unpublished = Vec::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let crucysian_cache::native_bulk::NormalizedCell::Integer(raw_id) =
                row.cells[id_column]
            else {
                anyhow::bail!("invalid source type ID")
            };
            let Ok(type_id) = u32::try_from(raw_id) else {
                continue;
            };
            if !skill_ids.contains(&type_id) {
                continue;
            }
            let crucysian_cache::native_bulk::NormalizedCell::Integer(published) =
                row.cells[published_column]
            else {
                anyhow::bail!("skill publication value missing")
            };
            ensure!(
                matches!(published, 0 | 1) && seen.insert(type_id),
                "invalid or duplicate skill publication fact"
            );
            if published == 0 {
                unpublished.push(type_id);
            }
        }
        ensure!(
            seen == skill_ids,
            "incomplete source skill publication facts"
        );
        unpublished.sort_unstable();
        let requirements = Arc::new(TypeRequirements::prepare(
            &baseline,
            Arc::clone(&dogma),
            Arc::clone(&types),
        )?);
        let mut candidates = Vec::new();
        for facts in types
            .facts()
            .iter()
            .filter(|item| item.category_id == SKILL_CATEGORY)
        {
            ensure!(candidates.len() < MAX_SKILLS, "skill count limit exceeded");
            let type_id = facts.type_id;
            let rank = dogma.type_override(type_id, RANK)?;
            if let Some(value) = rank {
                skill_sp_threshold(value, 5).with_context(|| {
                    format!("skill type {type_id}: invalid rank attribute {RANK}")
                })?;
            }
            let primary = dogma
                .type_override(type_id, PRIMARY)?
                .map(positive_integer)
                .transpose()
                .with_context(|| {
                    format!("skill type {type_id}: invalid primary attribute {PRIMARY}")
                })?;
            let secondary = dogma
                .type_override(type_id, SECONDARY)?
                .map(positive_integer)
                .transpose()
                .with_context(|| {
                    format!("skill type {type_id}: invalid secondary attribute {SECONDARY}")
                })?;
            for id in [primary, secondary].into_iter().flatten() {
                ensure!(
                    dogma.attribute(id).is_some(),
                    "skill type {type_id}: unknown training attribute {id}"
                );
            }
            let prerequisites = requirements
                .direct(type_id)?
                .into_iter()
                .map(|(type_id, level)| SkillPrerequisite { type_id, level })
                .collect::<Vec<_>>();
            candidates.push(Candidate {
                type_id,
                rank,
                primary,
                secondary,
                prerequisites: prerequisites.into_boxed_slice(),
            });
        }
        ensure!(!candidates.is_empty(), "empty skill catalog");
        let reasons = classify_availability(&candidates)?;
        let mut skills = Vec::new();
        let mut all_ids = Vec::with_capacity(candidates.len());
        let mut unavailable = Vec::new();
        let mut grant_only = Vec::new();
        let mut administrative = Vec::new();
        for (candidate, reason) in candidates.into_iter().zip(reasons) {
            all_ids.push(candidate.type_id);
            if let Some(reason) = reason {
                let facts = types.classify(u64::from(candidate.type_id))?;
                if facts.group_id == 505 && reason == UnavailableReason::MissingTrainingAttributes {
                    // groupFakeSkills=505 is target metadata. Assigning an
                    // explicit level with SP0 is our administrative policy,
                    // never an inferred training rank/speed.
                    grant_only.push(crucysian_domain::skills::GrantOnlySkillRuleSpec {
                        type_id: candidate.type_id,
                        prerequisites: candidate
                            .prerequisites
                            .iter()
                            .map(|p| crucysian_domain::skills::SkillPrerequisite {
                                type_id: p.type_id,
                                level: p.level,
                            })
                            .collect(),
                    });
                } else if unpublished.binary_search(&candidate.type_id).is_ok() {
                    administrative.push(crucysian_domain::skills::AdministrativeSkillRuleSpec {
                        type_id: candidate.type_id,
                        rank: candidate.rank,
                        prerequisites: candidate
                            .prerequisites
                            .iter()
                            .map(|p| crucysian_domain::skills::SkillPrerequisite {
                                type_id: p.type_id,
                                level: p.level,
                            })
                            .collect(),
                    });
                }
                unavailable.push((candidate.type_id, reason));
            } else {
                skills.push(SkillDefinition {
                    type_id: candidate.type_id,
                    rank: candidate.rank.context("available skill missing rank")?,
                    primary_attribute: candidate
                        .primary
                        .context("available skill missing primary")?,
                    secondary_attribute: candidate
                        .secondary
                        .context("available skill missing secondary")?,
                    prerequisites: candidate.prerequisites,
                });
            }
        }
        Ok(Self {
            baseline,
            types,
            dogma,
            requirements,
            skills: skills.into_boxed_slice(),
            all_ids: all_ids.into_boxed_slice(),
            unavailable: unavailable.into_boxed_slice(),
            grant_only: grant_only.into_boxed_slice(),
            administrative: administrative.into_boxed_slice(),
            unpublished: unpublished.into_boxed_slice(),
        })
    }
    pub fn unpublished_skill_type_ids(&self) -> &[u32] {
        &self.unpublished
    }
    pub fn type_requirements(&self) -> Arc<TypeRequirements> {
        Arc::clone(&self.requirements)
    }
    pub fn matches_storage(&self, storage: &crucysian_storage::Storage) -> Result<bool> {
        self.types.matches_storage(storage)
    }
    pub fn get(&self, type_id: u32) -> Result<&SkillDefinition> {
        if let Some(reason) = self.unavailable(type_id)? {
            anyhow::bail!("skill type {type_id} unavailable: {reason:?}");
        }
        let index = self
            .skills
            .binary_search_by_key(&type_id, |skill| skill.type_id)
            .map_err(|_| anyhow::anyhow!("skill not present in verified catalog"))?;
        Ok(&self.skills[index])
    }
    pub fn skills(&self) -> &[SkillDefinition] {
        &self.skills
    }
    pub fn all_skill_type_ids(&self) -> &[u32] {
        &self.all_ids
    }
    pub fn unavailable(&self, type_id: u32) -> Result<Option<UnavailableReason>> {
        self.all_ids
            .binary_search(&type_id)
            .map_err(|_| anyhow::anyhow!("skill not present in verified catalog"))?;
        Ok(self
            .unavailable
            .binary_search_by_key(&type_id, |item| item.0)
            .ok()
            .map(|i| self.unavailable[i].1))
    }
    pub fn unavailable_skills(&self) -> &[(u32, UnavailableReason)] {
        &self.unavailable
    }
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub fn matches_sources(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &Arc<DogmaStaticCatalog>,
    ) -> bool {
        Arc::ptr_eq(&self.types, types) && Arc::ptr_eq(&self.dogma, dogma)
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
}
fn positive_integer(value: f64) -> Result<u32> {
    ensure!(
        value.is_finite() && value.fract() == 0.0 && value >= 1.0 && value <= f64::from(i32::MAX),
        "invalid skill integer attribute"
    );
    Ok(value as u32)
}
#[cfg(test)]
fn prerequisite_level(value: f64) -> Result<u8> {
    ensure!(
        value.is_finite() && value.fract() == 0.0 && (0.0..=5.0).contains(&value),
        "invalid prerequisite level"
    );
    Ok(value as u8)
}
fn classify_availability(skills: &[Candidate]) -> Result<Vec<Option<UnavailableReason>>> {
    let mut indexes = BTreeMap::new();
    for (index, skill) in skills.iter().enumerate() {
        ensure!(
            indexes.insert(skill.type_id, index).is_none(),
            "duplicate skill type"
        );
        if index > 0 {
            ensure!(
                skills[index - 1].type_id < skill.type_id,
                "unordered skill types"
            );
        }
    }
    let mut indegree = vec![0usize; skills.len()];
    let mut reverse = vec![Vec::new(); skills.len()];
    for (index, skill) in skills.iter().enumerate() {
        for req in &skill.prerequisites {
            let required = *indexes
                .get(&req.type_id)
                .context("unknown prerequisite skill")?;
            indegree[index] += 1;
            reverse[required].push(index);
        }
    }
    let mut queue: VecDeque<_> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, degree)| (*degree == 0).then_some(index))
        .collect();
    while let Some(index) = queue.pop_front() {
        for &dependent in &reverse[index] {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                queue.push_back(dependent);
            }
        }
    }
    let mut reasons = vec![None; skills.len()];
    let mut missing = VecDeque::new();
    for (index, skill) in skills.iter().enumerate() {
        if indegree[index] != 0 {
            reasons[index] = Some(UnavailableReason::CyclicOrDependsOnCycle);
        } else if skill.rank.is_none() || skill.primary.is_none() || skill.secondary.is_none() {
            reasons[index] = Some(UnavailableReason::MissingTrainingAttributes);
            missing.push_back(index);
        }
    }
    while let Some(index) = missing.pop_front() {
        for &dependent in &reverse[index] {
            if reasons[dependent].is_none() {
                reasons[dependent] = Some(UnavailableReason::DependsOnMissingTrainingAttributes);
                missing.push_back(dependent);
            }
        }
    }
    Ok(reasons)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn skill(id: u32, required: &[u32]) -> Candidate {
        Candidate {
            type_id: id,
            rank: Some(1.0),
            primary: Some(1),
            secondary: Some(2),
            prerequisites: required
                .iter()
                .map(|id| SkillPrerequisite {
                    type_id: *id,
                    level: 1,
                })
                .collect(),
        }
    }
    #[test]
    fn graph_classifies_cycles_and_missing_dependencies() {
        use UnavailableReason::*;
        assert_eq!(
            classify_availability(&[skill(1, &[]), skill(2, &[1])]).unwrap(),
            [None, None]
        );
        assert!(classify_availability(&[skill(1, &[2])]).is_err());
        assert_eq!(
            classify_availability(&[skill(1, &[1]), skill(2, &[1])]).unwrap(),
            [Some(CyclicOrDependsOnCycle), Some(CyclicOrDependsOnCycle)]
        );
        let mut incomplete = skill(1, &[]);
        incomplete.rank = None;
        assert_eq!(
            classify_availability(&[incomplete, skill(2, &[1]), skill(3, &[])]).unwrap(),
            [
                Some(MissingTrainingAttributes),
                Some(DependsOnMissingTrainingAttributes),
                None
            ]
        );
        assert!(classify_availability(&[skill(1, &[]), skill(1, &[])]).is_err());
        assert!(positive_integer(f64::NAN).is_err());
        assert!(positive_integer(1.5).is_err());
        assert_eq!(prerequisite_level(0.0).unwrap(), 0);
        assert!(prerequisite_level(-1.0).is_err());
        assert!(prerequisite_level(6.0).is_err());
    }
    #[test]
    #[ignore = "requires designated private database and target client"]
    fn private_skill_catalog_preflight() -> Result<()> {
        use crate::bulk_publication::{test_client_profile, verify_native_bulk};
        use crucysian_storage::Storage;
        use rusqlite::{Connection, OpenFlags};
        use std::path::PathBuf;
        let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let local = project.join("_local").canonicalize()?;
        let designated = local
            .join("research/customization-private-proof.sqlite")
            .canonicalize()?;
        let requested = PathBuf::from(
            std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
                .context("designated private database required")?,
        )
        .canonicalize()?;
        ensure!(
            requested == designated && requested.starts_with(&local),
            "refusing database other than designated private copy"
        );
        let readonly = Connection::open_with_flags(&requested, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let schema: i64 = readonly.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            schema == crucysian_storage::SCHEMA_VERSION,
            "private authority schema must already be current"
        );
        let journal: String =
            readonly.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        ensure!(
            journal.eq_ignore_ascii_case("wal"),
            "private authority must already use WAL"
        );
        drop(readonly);
        let client = project.join("../Client").canonicalize()?;
        let storage = Storage::open(&requested, 4)?;
        let result = (|| -> Result<()> {
            let profile = test_client_profile(&storage)?;
            let proof = Arc::new(verify_native_bulk(&storage, &client, Arc::clone(&profile))?);
            let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
            let types = Arc::new(InventoryTypeCatalog::prepare(Arc::clone(&baseline))?);
            let dogma = Arc::new(DogmaStaticCatalog::prepare(
                Arc::clone(&baseline),
                Arc::clone(&types),
            )?);
            let catalog = SkillCatalog::prepare(
                Arc::clone(&baseline),
                Arc::clone(&types),
                Arc::clone(&dogma),
            )?;
            ensure!(
                catalog.matches_baseline(&baseline) && catalog.matches_sources(&types, &dogma),
                "catalog identity mismatch"
            );
            let mut edges = 0usize;
            let mut zero_levels = 0usize;
            for skill in catalog.skills() {
                ensure!(
                    catalog.get(skill.type_id)?.type_id == skill.type_id
                        && skill.sp_threshold(5)? > 0,
                    "invalid skill"
                );
                edges += skill.prerequisites().len();
                zero_levels += skill
                    .prerequisites()
                    .iter()
                    .filter(|req| req.level == 0)
                    .count();
            }
            ensure!(
                catalog.skills().len() + catalog.unavailable_skills().len()
                    == catalog.all_skill_type_ids().len(),
                "skill identity accounting mismatch"
            );
            ensure!(
                zero_levels > 0,
                "verified zero-level prerequisite was not preserved"
            );
            for &(id, reason) in catalog.unavailable_skills() {
                ensure!(
                    catalog.unavailable(id)? == Some(reason) && catalog.get(id).is_err(),
                    "unavailable skill became addressable"
                );
            }
            ensure!(
                catalog.get(0).is_err() && catalog.get(u32::MAX).is_err(),
                "unknown skill accepted"
            );
            println!(
                "all_skills={} resolved_skills={} unavailable_skills={} prerequisites={} zero_levels={} manifest_sha256={}",
                catalog.all_skill_type_ids().len(),
                catalog.skills().len(),
                catalog.unavailable_skills().len(),
                edges,
                zero_levels,
                catalog.manifest_sha256()
            );
            Ok(())
        })();
        let shutdown = storage.shutdown();
        result?;
        shutdown?;
        Ok(())
    }
}
