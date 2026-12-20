//! Source-shaped skill thresholds, immutable training facts and explicit policies.
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

pub const MAX_CHARACTER_SKILLS: usize = 4096;
pub const FILETIME_MINUTE: u64 = 600_000_000;
pub const QUEUE_WINDOW: u64 = crate::clock::FILETIME_DAY;
pub const MAX_QUEUE: usize = 50;
pub const MAX_EXACT_SP: u64 = (1_u64 << 53) - 1;
pub const REMAP_INTERVAL: u64 = 365 * QUEUE_WINDOW;
pub const INITIAL_FREE_REMAPS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid skill policy: {0}")]
pub struct SkillPolicyError(pub &'static str);

/// Expected gameplay rejections. Services map these typed facts to fixed
/// target messages; internal integrity/authority failures remain separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SkillRejection {
    #[error("skills changed before the action")]
    StaleSnapshot,
    #[error("skill notifications require delivery before more changes")]
    EventBackpressure,
    #[error("queue starts beyond one day")]
    QueueTooLong,
    #[error("queue exceeds {max} entries")]
    QueueTooManySkills { max: u32 },
    #[error("skill level is already queued")]
    QueueSkillAlreadyPresent,
    #[error("skill is not injected")]
    QueueSkillNotUploaded,
    #[error("skill level is already trained")]
    QueuePreviouslyTrained,
    #[error("skill cannot train beyond level five")]
    QueuePastMaximum { type_id: u32 },
    #[error("skill queue levels are out of order")]
    QueueLevelsOutOfOrder,
    #[error("required skill {skill} level {level} is missing")]
    QueuePrerequisites { skill: u32, level: u8 },
    #[error("account already has a skill in training")]
    AccountAlreadyTraining,
    #[error("account entitlement has expired")]
    SubscriptionExpired,
    #[error("skill cannot be trained by a trial account")]
    TrialRestricted,
    #[error("remap is unavailable until {next_time}")]
    RespecTooSoon { next_time: u64 },
    #[error("remap attribute is below seventeen")]
    RespecAttributesTooLow,
    #[error("remap attribute exceeds twenty-seven")]
    RespecAttributesTooHigh,
    #[error("remap attributes must total ninety-nine")]
    RespecAttributesMisallocated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillPrerequisite {
    pub type_id: u32,
    pub level: u8,
}
#[derive(Debug, Clone)]
pub struct SkillRuleSpec {
    pub type_id: u32,
    pub rank: f64,
    pub primary_attribute: u32,
    pub secondary_attribute: u32,
    pub prerequisites: Vec<SkillPrerequisite>,
}
/// Explicit administrative-only policy for verified fake-skill group505.
/// No training rank, speed or fabricated SP threshold is attached to this kind.
#[derive(Debug, Clone)]
pub struct GrantOnlySkillRuleSpec {
    pub type_id: u32,
    pub prerequisites: Vec<SkillPrerequisite>,
}
/// Source-backed administrative grant for a skill that cannot enter the
/// ordinary acyclic training graph. Rank is never fabricated; None uses the
/// existing explicit zero-SP grant policy.
#[derive(Debug, Clone)]
pub struct AdministrativeSkillRuleSpec {
    pub type_id: u32,
    pub rank: Option<f64>,
    pub prerequisites: Vec<SkillPrerequisite>,
}
#[derive(Debug)]
struct Rule {
    spec: SkillRuleSpec,
    thresholds: [u64; 6],
}
/// Construct once from the verified target catalog. Stored source identity is
/// checked again by the authority; this type does not read or invent static data.
#[derive(Debug)]
pub struct SkillRules {
    generation: u64,
    manifest: [u8; 32],
    manifest_hex: String,
    identity: [u8; 32],
    rules: BTreeMap<u32, Rule>,
    grant_only: BTreeMap<u32, GrantOnlySkillRuleSpec>,
    administrative: BTreeMap<u32, AdministrativeSkillRuleSpec>,
    trial_forbidden: BTreeSet<u32>,
    enforce_subscription: bool,
}
impl SkillRules {
    pub fn new(
        generation: u64,
        manifest: [u8; 32],
        specs: Vec<SkillRuleSpec>,
    ) -> Result<Self, SkillPolicyError> {
        Self::with_grant_only(generation, manifest, specs, Vec::new())
    }
    pub fn with_grant_only(
        generation: u64,
        manifest: [u8; 32],
        specs: Vec<SkillRuleSpec>,
        grant_only_specs: Vec<GrantOnlySkillRuleSpec>,
    ) -> Result<Self, SkillPolicyError> {
        if generation == 0
            || generation > i64::MAX as u64
            || specs.is_empty()
            || specs.len().saturating_add(grant_only_specs.len()) > MAX_CHARACTER_SKILLS
        {
            return Err(SkillPolicyError("invalid source or catalog size"));
        }
        let mut rules = BTreeMap::new();
        for mut spec in specs {
            if spec.type_id == 0
                || spec.type_id > i32::MAX as u32
                || !(164..=168).contains(&spec.primary_attribute)
                || !(164..=168).contains(&spec.secondary_attribute)
                || spec.prerequisites.len() > 64
            {
                return Err(SkillPolicyError("invalid training definition"));
            }
            spec.prerequisites.sort_unstable_by_key(|p| p.type_id);
            if spec
                .prerequisites
                .windows(2)
                .any(|p| p[0].type_id == p[1].type_id)
                || spec
                    .prerequisites
                    .iter()
                    .any(|p| p.type_id == 0 || p.level > 5)
            {
                return Err(SkillPolicyError("invalid prerequisites"));
            }
            let mut thresholds = [0; 6];
            for level in 0..=5 {
                thresholds[level as usize] = skill_sp_threshold(spec.rank, level)
                    .map_err(|_| SkillPolicyError("invalid rank"))?;
            }
            if thresholds[5] > MAX_EXACT_SP
                || thresholds.windows(2).any(|p| p[0] >= p[1])
                || rules
                    .insert(spec.type_id, Rule { spec, thresholds })
                    .is_some()
            {
                return Err(SkillPolicyError("duplicate or unrepresentable skill"));
            }
        }
        let mut grant_only = BTreeMap::new();
        for mut spec in grant_only_specs {
            if spec.type_id == 0
                || spec.type_id > i32::MAX as u32
                || rules.contains_key(&spec.type_id)
                || spec.prerequisites.len() > 64
            {
                return Err(SkillPolicyError("invalid grant-only definition"));
            }
            spec.prerequisites.sort_unstable_by_key(|p| p.type_id);
            if spec
                .prerequisites
                .windows(2)
                .any(|p| p[0].type_id == p[1].type_id)
                || spec
                    .prerequisites
                    .iter()
                    .any(|p| p.type_id == 0 || p.level > 5)
                || grant_only.insert(spec.type_id, spec).is_some()
            {
                return Err(SkillPolicyError(
                    "duplicate or invalid grant-only definition",
                ));
            }
        }
        let mut degrees = BTreeMap::new();
        let mut dependents: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (id, requirements) in rules
            .iter()
            .map(|(&id, r)| (id, &r.spec.prerequisites))
            .chain(grant_only.iter().map(|(&id, r)| (id, &r.prerequisites)))
        {
            degrees.insert(id, requirements.len());
            for requirement in requirements {
                if !rules.contains_key(&requirement.type_id)
                    && !grant_only.contains_key(&requirement.type_id)
                {
                    return Err(SkillPolicyError("unknown prerequisite"));
                }
                dependents.entry(requirement.type_id).or_default().push(id);
            }
        }
        let mut ready: VecDeque<_> = degrees
            .iter()
            .filter_map(|(&id, &n)| (n == 0).then_some(id))
            .collect();
        let mut visited = 0;
        while let Some(id) = ready.pop_front() {
            visited += 1;
            for dependent in dependents.get(&id).into_iter().flatten() {
                let degree = degrees.get_mut(dependent).expect("known dependent");
                *degree -= 1;
                if *degree == 0 {
                    ready.push_back(*dependent);
                }
            }
        }
        if visited != rules.len() + grant_only.len() {
            return Err(SkillPolicyError("cyclic prerequisites"));
        }
        let mut hash = Sha256::new();
        hash.update(b"crucysian-skill-rules-v1\0");
        hash.update(generation.to_le_bytes());
        hash.update(manifest);
        for (&id, rule) in &rules {
            hash.update(id.to_le_bytes());
            hash.update(rule.spec.rank.to_bits().to_le_bytes());
            hash.update(rule.spec.primary_attribute.to_le_bytes());
            hash.update(rule.spec.secondary_attribute.to_le_bytes());
            hash.update((rule.spec.prerequisites.len() as u32).to_le_bytes());
            for p in &rule.spec.prerequisites {
                hash.update(p.type_id.to_le_bytes());
                hash.update([p.level]);
            }
        }
        if !grant_only.is_empty() {
            hash.update(b"grant-only-level-sp0-policy-v1\0");
            hash.update((grant_only.len() as u32).to_le_bytes());
            for (&id, rule) in &grant_only {
                hash.update(id.to_le_bytes());
                hash.update((rule.prerequisites.len() as u32).to_le_bytes());
                for p in &rule.prerequisites {
                    hash.update(p.type_id.to_le_bytes());
                    hash.update([p.level]);
                }
            }
        }
        let mut manifest_hex = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in manifest {
            manifest_hex.push(char::from(HEX[(byte >> 4) as usize]));
            manifest_hex.push(char::from(HEX[(byte & 15) as usize]));
        }
        Ok(Self {
            generation,
            manifest,
            manifest_hex,
            identity: hash.finalize().into(),
            rules,
            grant_only,
            administrative: BTreeMap::new(),
            trial_forbidden: BTreeSet::new(),
            enforce_subscription: false,
        })
    }
    /// Attach verified administrative-only facts without changing historical
    /// training-rule identity. The immutable source publication still binds the
    /// rank and cyclic prerequisites; administrative grants never train them.
    pub fn with_administrative_rules(
        mut self,
        specs: Vec<AdministrativeSkillRuleSpec>,
    ) -> Result<Self, SkillPolicyError> {
        if self
            .rules
            .len()
            .saturating_add(self.grant_only.len())
            .saturating_add(specs.len())
            > MAX_CHARACTER_SKILLS
        {
            return Err(SkillPolicyError("administrative skill catalog too large"));
        }
        for mut spec in specs {
            if spec.type_id == 0
                || spec.type_id > i32::MAX as u32
                || self.rules.contains_key(&spec.type_id)
                || self.grant_only.contains_key(&spec.type_id)
                || spec.prerequisites.len() > 64
            {
                return Err(SkillPolicyError("invalid administrative skill"));
            }
            if let Some(rank) = spec.rank {
                if skill_sp_threshold(rank, 5)
                    .map_err(|_| SkillPolicyError("invalid administrative skill rank"))?
                    > MAX_EXACT_SP
                {
                    return Err(SkillPolicyError("administrative skill points overflow"));
                }
            }
            spec.prerequisites.sort_unstable_by_key(|p| p.type_id);
            if spec
                .prerequisites
                .windows(2)
                .any(|p| p[0].type_id == p[1].type_id)
                || spec
                    .prerequisites
                    .iter()
                    .any(|p| p.type_id == 0 || p.level > 5)
                || self.administrative.insert(spec.type_id, spec).is_some()
            {
                return Err(SkillPolicyError("invalid administrative prerequisites"));
            }
        }
        Ok(self)
    }
    pub fn has_explicit_granted_level(&self, type_id: u32) -> bool {
        self.grant_only.contains_key(&type_id)
            || self
                .administrative
                .get(&type_id)
                .is_some_and(|rule| rule.rank.is_none())
    }
    /// Set the runtime policy from the same verified static publication. It is
    /// deliberately separate from the persisted skill-training definition hash:
    /// changing a server access policy does not rewrite character skill origin.
    pub fn with_trial_policy(mut self, forbidden: BTreeSet<u32>) -> Result<Self, SkillPolicyError> {
        if forbidden.iter().any(|id| !self.rules.contains_key(id)) {
            return Err(SkillPolicyError("unknown trial-restricted skill"));
        }
        self.trial_forbidden = forbidden;
        self.enforce_subscription = true;
        Ok(self)
    }
    pub fn enforces_subscription(&self) -> bool {
        self.enforce_subscription
    }
    pub fn forbidden_on_trial(&self, type_id: u32) -> bool {
        self.trial_forbidden.contains(&type_id)
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn manifest_sha256(&self) -> &[u8; 32] {
        &self.manifest
    }
    pub fn manifest_hex(&self) -> &str {
        &self.manifest_hex
    }
    pub fn identity(&self) -> &[u8; 32] {
        &self.identity
    }
    pub fn get(&self, type_id: u32) -> Result<&SkillRuleSpec, SkillPolicyError> {
        self.rules
            .get(&type_id)
            .map(|r| &r.spec)
            .ok_or(SkillPolicyError("unknown skill"))
    }
    pub fn type_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.rules.keys().copied()
    }
    pub fn grant_only(&self, type_id: u32) -> Option<&GrantOnlySkillRuleSpec> {
        self.grant_only.get(&type_id)
    }
    pub fn grant_only_type_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.grant_only.keys().copied()
    }
    pub fn all_grant_type_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.type_ids()
            .chain(self.grant_only_type_ids())
            .chain(self.administrative.keys().copied())
    }
    pub fn prerequisites(&self, type_id: u32) -> Result<&[SkillPrerequisite], SkillPolicyError> {
        if let Some(rule) = self.administrative.get(&type_id) {
            return Ok(&rule.prerequisites);
        }
        if let Some(rule) = self.grant_only(type_id) {
            return Ok(&rule.prerequisites);
        }
        Ok(&self.get(type_id)?.prerequisites)
    }
    pub fn grant_points(&self, type_id: u32, level: u8) -> Result<u64, SkillPolicyError> {
        if let Some(rule) = self.administrative.get(&type_id) {
            if level > 5 {
                return Err(SkillPolicyError("invalid administrative skill level"));
            }
            return match rule.rank {
                Some(rank) => skill_sp_threshold(rank, level)
                    .map_err(|_| SkillPolicyError("invalid administrative skill threshold")),
                None => Ok(0),
            };
        }
        if self.grant_only.contains_key(&type_id) {
            if level > 5 {
                return Err(SkillPolicyError("invalid grant-only level"));
            }
            return Ok(0);
        }
        self.threshold(type_id, level)
    }
    /// A persisted grant-only level is never inferred from its zero SP. Normal
    /// skills retain exactly the rank-derived rule and reject an override.
    pub fn granted_level(
        &self,
        type_id: u32,
        sp: f64,
        stored: Option<u8>,
    ) -> Result<u8, SkillPolicyError> {
        if let Some(rule) = self.administrative.get(&type_id) {
            if rule.rank.is_none() {
                let level = stored
                    .filter(|level| *level <= 5)
                    .ok_or(SkillPolicyError("administrative skill level missing"))?;
                if sp != 0.0 {
                    return Err(SkillPolicyError("invalid unranked administrative points"));
                }
                return Ok(level);
            }
            if stored.is_some()
                || !sp.is_finite()
                || sp < 0.0
                || sp > self.grant_points(type_id, 5)? as f64
            {
                return Err(SkillPolicyError("invalid ranked administrative points"));
            }
            let mut level = 0;
            for candidate in 1..=5 {
                if sp >= self.grant_points(type_id, candidate)? as f64 {
                    level = candidate;
                } else {
                    break;
                }
            }
            return Ok(level);
        }
        if self.grant_only.contains_key(&type_id) {
            if sp != 0.0 || stored.is_none_or(|v| v > 5) {
                return Err(SkillPolicyError("invalid grant-only progress"));
            }
            return Ok(stored.expect("validated explicit grant-only level"));
        }
        if stored.is_some() {
            return Err(SkillPolicyError("normal skill has explicit level override"));
        }
        self.level(type_id, sp)
    }
    pub fn threshold(&self, type_id: u32, level: u8) -> Result<u64, SkillPolicyError> {
        self.rules
            .get(&type_id)
            .and_then(|r| r.thresholds.get(level as usize))
            .copied()
            .ok_or(SkillPolicyError("unknown skill or level"))
    }
    pub fn level(&self, type_id: u32, sp: f64) -> Result<u8, SkillPolicyError> {
        if !sp.is_finite() || sp < 0.0 || sp > self.threshold(type_id, 5)? as f64 {
            return Err(SkillPolicyError("invalid skill points"));
        }
        Ok((0..=5)
            .rev()
            .find(|&level| sp >= self.threshold(type_id, level).expect("known skill") as f64)
            .expect("level zero"))
    }
}

/// Attribute IDs 164..168: charisma, intelligence, memory, perception, willpower.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrainingAttributes([f64; 5]);
impl TrainingAttributes {
    pub fn new(values: [f64; 5]) -> Result<Self, SkillPolicyError> {
        if values
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0 || *v > 1_000_000.0)
        {
            return Err(SkillPolicyError("invalid training attributes"));
        }
        Ok(Self(values))
    }
    pub fn values(&self) -> &[f64; 5] {
        &self.0
    }
    pub fn rate(&self, rule: &SkillRuleSpec) -> Result<f64, SkillPolicyError> {
        if !(164..=168).contains(&rule.primary_attribute)
            || !(164..=168).contains(&rule.secondary_attribute)
        {
            return Err(SkillPolicyError("unsupported training attribute"));
        }
        Ok(self.0[(rule.primary_attribute - 164) as usize]
            + self.0[(rule.secondary_attribute - 164) as usize] / 2.0)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillGrant {
    pub type_id: u32,
    pub level: u8,
}
#[derive(Debug)]
pub struct StarterSkillManifest {
    version: u32,
    identity: [u8; 32],
    rules: Arc<SkillRules>,
    grants: Vec<SkillGrant>,
    attributes: TrainingAttributes,
}
impl StarterSkillManifest {
    pub fn new(
        version: u32,
        rules: Arc<SkillRules>,
        mut grants: Vec<SkillGrant>,
        attributes: TrainingAttributes,
    ) -> Result<Self, SkillPolicyError> {
        if version == 0 || grants.is_empty() || grants.len() > MAX_CHARACTER_SKILLS {
            return Err(SkillPolicyError("invalid starter grants"));
        }
        grants.sort_unstable_by_key(|g| g.type_id);
        if grants.windows(2).any(|g| g[0].type_id == g[1].type_id) {
            return Err(SkillPolicyError("duplicate starter grant"));
        }
        let levels: BTreeMap<_, _> = grants.iter().map(|g| (g.type_id, g.level)).collect();
        for grant in &grants {
            rules.grant_points(grant.type_id, grant.level)?;
            for p in rules.prerequisites(grant.type_id)? {
                if !levels
                    .get(&p.type_id)
                    .is_some_and(|&level| level >= p.level)
                {
                    return Err(SkillPolicyError("starter prerequisites missing"));
                }
            }
        }
        let mut hash = Sha256::new();
        hash.update(b"crucysian-starter-skills-v1\0");
        hash.update(version.to_le_bytes());
        hash.update(rules.identity());
        hash.update(b"remap-policy-v1\0");
        hash.update(INITIAL_FREE_REMAPS.to_le_bytes());
        hash.update(REMAP_INTERVAL.to_le_bytes());
        for grant in &grants {
            hash.update(grant.type_id.to_le_bytes());
            hash.update([grant.level]);
        }
        for value in attributes.values() {
            hash.update(value.to_bits().to_le_bytes());
        }
        Ok(Self {
            version,
            identity: hash.finalize().into(),
            rules,
            grants,
            attributes,
        })
    }
    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn identity(&self) -> &[u8; 32] {
        &self.identity
    }
    pub fn rules(&self) -> &Arc<SkillRules> {
        &self.rules
    }
    pub fn grants(&self) -> &[SkillGrant] {
        &self.grants
    }
    pub fn attributes(&self) -> TrainingAttributes {
        self.attributes
    }
}

pub fn validate_remap(attributes: TrainingAttributes) -> Result<(), SkillRejection> {
    if attributes.values().iter().any(|value| *value < 17.0) {
        return Err(SkillRejection::RespecAttributesTooLow);
    }
    if attributes.values().iter().any(|value| *value > 27.0) {
        return Err(SkillRejection::RespecAttributesTooHigh);
    }
    if attributes.values().iter().any(|value| value.fract() != 0.0)
        || attributes.values().iter().sum::<f64>() != 99.0
    {
        return Err(SkillRejection::RespecAttributesMisallocated);
    }
    Ok(())
}

/// Unrounded duration for the queue's start window. Only actual completion
/// timestamps are rounded up to the next representable FILETIME tick.
pub fn training_ticks(from_sp: f64, target_sp: u64, spm: f64) -> Result<f64, SkillPolicyError> {
    if !from_sp.is_finite()
        || from_sp < 0.0
        || from_sp >= target_sp as f64
        || target_sp > MAX_EXACT_SP
        || !spm.is_finite()
        || spm <= 0.0
    {
        return Err(SkillPolicyError("invalid training interval"));
    }
    // Preserve the operation order of persisted training intervals. Their
    // rounded completion times are verified against this calculation on load.
    let ticks = (target_sp as f64 - from_sp) / spm * FILETIME_MINUTE as f64;
    if !ticks.is_finite() || ticks <= 0.0 || ticks >= i64::MAX as f64 {
        return Err(SkillPolicyError("training interval overflow"));
    }
    Ok(ticks)
}

pub fn training_end(
    start: u64,
    from_sp: f64,
    target_sp: u64,
    spm: f64,
) -> Result<u64, SkillPolicyError> {
    if start == 0 || start > i64::MAX as u64 {
        return Err(SkillPolicyError("invalid training interval"));
    }
    let ticks = training_ticks(from_sp, target_sp, spm)?.ceil();
    start
        .checked_add(ticks as u64)
        .filter(|end| *end <= i64::MAX as u64)
        .ok_or(SkillPolicyError("training end overflow"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SkillThresholdError {
    #[error("skill rank must be finite and positive")]
    InvalidRank,
    #[error("skill level must be between zero and five")]
    InvalidLevel,
    #[error("skill-point threshold exceeds the unsigned 64-bit range")]
    Overflow,
}

/// Compute the target client's ceiling threshold for a positive rank and level 0 through 5.
/// Invalid levels are rejected instead of silently clamping caller mistakes.
pub fn skill_sp_threshold(rank: f64, level: u8) -> Result<u64, SkillThresholdError> {
    if !rank.is_finite() || rank <= 0.0 {
        return Err(SkillThresholdError::InvalidRank);
    }
    if level > 5 {
        return Err(SkillThresholdError::InvalidLevel);
    }
    if level == 0 {
        return Ok(0);
    }
    let threshold = ((rank * 250.0) * 2f64.powf(2.5 * f64::from(level - 1))).ceil();
    // u64::MAX rounds to 2^64 as f64; equality is already out of range.
    if !threshold.is_finite() || threshold >= u64::MAX as f64 {
        return Err(SkillThresholdError::Overflow);
    }
    Ok(threshold as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thresholds_use_target_ceiling() {
        assert_eq!(skill_sp_threshold(1.0, 0), Ok(0));
        assert_eq!(skill_sp_threshold(1.0, 1), Ok(250));
        assert_eq!(skill_sp_threshold(1.0, 2), Ok(1415));
        assert_eq!(skill_sp_threshold(2.0, 2), Ok(2829));
        assert_eq!(skill_sp_threshold(1.0, 5), Ok(256000));
    }
    #[test]
    fn immutable_policy_and_absolute_training_interval() {
        let rule = SkillRuleSpec {
            type_id: 3300,
            rank: 1.0,
            primary_attribute: 167,
            secondary_attribute: 168,
            prerequisites: vec![],
        };
        let rules = Arc::new(SkillRules::new(1, [0xab; 32], vec![rule]).unwrap());
        let attributes = TrainingAttributes::new([20.0; 5]).unwrap();
        assert_eq!(attributes.rate(rules.get(3300).unwrap()).unwrap(), 30.0);
        assert_eq!(
            training_end(1, 250.0, 1415, 30.0).unwrap(),
            1 + 23_300_000_000
        );
        assert_eq!(rules.level(3300, 1414.999).unwrap(), 1);
        assert_eq!(rules.level(3300, 1415.0).unwrap(), 2);
        assert!(
            StarterSkillManifest::new(
                1,
                Arc::clone(&rules),
                vec![SkillGrant {
                    type_id: 99,
                    level: 1
                }],
                attributes
            )
            .is_err()
        );
        assert!(training_end(i64::MAX as u64, 250.0, 1415, 30.0).is_err());
        assert!(TrainingAttributes::new([f64::INFINITY; 5]).is_err());
    }
    #[test]
    fn grant_only_is_explicit_zero_sp_level_and_never_a_training_definition() {
        let training = SkillRuleSpec {
            type_id: 3300,
            rank: 1.0,
            primary_attribute: 167,
            secondary_attribute: 168,
            prerequisites: vec![],
        };
        let rules = Arc::new(
            SkillRules::with_grant_only(
                1,
                [0xab; 32],
                vec![training.clone()],
                vec![GrantOnlySkillRuleSpec {
                    type_id: 999,
                    prerequisites: vec![SkillPrerequisite {
                        type_id: 3300,
                        level: 1,
                    }],
                }],
            )
            .unwrap(),
        );
        assert_eq!(rules.grant_points(999, 5).unwrap(), 0);
        assert_eq!(rules.granted_level(999, 0.0, Some(5)).unwrap(), 5);
        assert!(rules.get(999).is_err());
        assert!(rules.threshold(999, 5).is_err());
        assert!(rules.granted_level(999, 1.0, Some(5)).is_err());
        assert!(rules.granted_level(999, 0.0, None).is_err());
        assert!(rules.granted_level(3300, 250.0, Some(1)).is_err());
        assert_eq!(rules.type_ids().collect::<Vec<_>>(), vec![3300]);
        assert_ne!(
            rules.identity(),
            SkillRules::new(1, [0xab; 32], vec![training])
                .unwrap()
                .identity()
        );
        let grants = vec![
            SkillGrant {
                type_id: 3300,
                level: 1,
            },
            SkillGrant {
                type_id: 999,
                level: 5,
            },
        ];
        assert!(
            StarterSkillManifest::new(
                1,
                Arc::clone(&rules),
                grants,
                TrainingAttributes::new([20.0; 5]).unwrap()
            )
            .is_ok()
        );
    }
    #[test]
    fn cyclic_administrative_skill_uses_real_rank_without_becoming_trainable() {
        let spec = SkillRuleSpec {
            type_id: 3300,
            rank: 1.0,
            primary_attribute: 167,
            secondary_attribute: 168,
            prerequisites: vec![],
        };
        let original = SkillRules::new(1, [0xab; 32], vec![spec.clone()]).unwrap();
        let rules = Arc::new(
            SkillRules::new(1, [0xab; 32], vec![spec])
                .unwrap()
                .with_administrative_rules(vec![AdministrativeSkillRuleSpec {
                    type_id: 9955,
                    rank: Some(0.5),
                    prerequisites: vec![SkillPrerequisite {
                        type_id: 9955,
                        level: 5,
                    }],
                }])
                .unwrap(),
        );
        assert_eq!(rules.identity(), original.identity());
        assert_eq!(rules.grant_points(9955, 5).unwrap(), 128_000);
        assert_eq!(rules.granted_level(9955, 128_000.0, None).unwrap(), 5);
        assert!(rules.granted_level(9955, 128_000.0, Some(5)).is_err());
        assert!(rules.get(9955).is_err());
        assert!(
            StarterSkillManifest::new(
                1,
                Arc::clone(&rules),
                vec![SkillGrant {
                    type_id: 9955,
                    level: 5
                }],
                TrainingAttributes::new([20.0; 5]).unwrap()
            )
            .is_ok()
        );
    }
    #[test]
    fn invalid_values_and_overflow_are_rejected() {
        for rank in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                skill_sp_threshold(rank, 1),
                Err(SkillThresholdError::InvalidRank)
            );
        }
        assert_eq!(
            skill_sp_threshold(1.0, 6),
            Err(SkillThresholdError::InvalidLevel)
        );
        assert_eq!(
            skill_sp_threshold(f64::MAX, 5),
            Err(SkillThresholdError::Overflow)
        );
    }
}
