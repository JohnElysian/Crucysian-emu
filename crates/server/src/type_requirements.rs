//! Verified direct type requirements shared by skills and docked ship boarding.
use crate::{
    bulk_service::BulkBaseline, dogma_static::DogmaStaticCatalog,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// A verified requirement row can refer to a skill absent from this client
/// publication. Keep the ID so ordinary eligibility checks still enforce it.
pub(crate) fn required_skill_type(value: f64) -> Result<u32> {
    ensure!(
        value.is_finite() && value >= 1.0 && value <= f64::from(i32::MAX) && value.fract() == 0.0,
        "invalid required skill type"
    );
    Ok(value as u32)
}

/// Only immutable source facts are retained; character skill levels are checked
/// later under the owning SQLite transaction, never cached here.
pub struct TypeRequirements {
    dogma: Arc<DogmaStaticCatalog>,
    types: Arc<InventoryTypeCatalog>,
    pairs: Box<[(u32, u32)]>,
}
impl TypeRequirements {
    pub fn prepare(
        baseline: &Arc<BulkBaseline>,
        dogma: Arc<DogmaStaticCatalog>,
        types: Arc<InventoryTypeCatalog>,
    ) -> Result<Self> {
        ensure!(
            types.matches_baseline(baseline) && dogma.matches_catalogs(baseline, &types),
            "requirement catalog publication mismatch"
        );
        let mut names = BTreeMap::new();
        let mut required = Vec::new();
        for attr in dogma.attribute_definitions() {
            if let Some(name) = dogma.attribute_name(attr.id)?
                && name.starts_with("requiredSkill")
            {
                ensure!(
                    names.insert(name, attr.id).is_none(),
                    "duplicate requirement attribute"
                );
                if attr.category == Some(11) {
                    let suffix = name
                        .strip_prefix("requiredSkill")
                        .context("invalid requirement name")?;
                    ensure!(
                        !suffix.is_empty()
                            && suffix.bytes().all(|b| b.is_ascii_digit())
                            && !suffix.starts_with('0'),
                        "invalid requirement suffix"
                    );
                    required.push((suffix.parse::<u32>()?, name, attr.id));
                }
            }
        }
        ensure!(
            !required.is_empty() && required.len() <= 64,
            "invalid requirement count"
        );
        required.sort_unstable_by_key(|v| v.0);
        let mut previous = 0;
        let mut pairs = Vec::with_capacity(required.len());
        for (number, name, id) in required {
            ensure!(number > previous, "duplicate requirement suffix");
            let level = *names
                .get(format!("{name}Level").as_str())
                .context("requirement level missing")?;
            pairs.push((id, level));
            previous = number;
        }
        Ok(Self {
            dogma,
            types,
            pairs: pairs.into_boxed_slice(),
        })
    }
    pub fn direct(&self, type_id: u32) -> Result<Vec<(u32, u8)>> {
        self.types.classify(u64::from(type_id))?;
        let mut result = Vec::new();
        let mut seen = BTreeSet::new();
        for &(skill_attr, level_attr) in self.pairs.iter() {
            if let Some(value) = self.dogma.type_override(type_id, skill_attr)? {
                let skill = required_skill_type(value)?;
                ensure!(seen.insert(skill), "duplicate required skill");
                let level = self
                    .dogma
                    .type_base_or_default(type_id, level_attr)?
                    .context("required skill level missing")?;
                ensure!(
                    level.is_finite() && (0.0..=5.0).contains(&level) && level.fract() == 0.0,
                    "invalid required skill level"
                );
                result.push((skill, level as u8));
            }
        }
        Ok(result)
    }
}
