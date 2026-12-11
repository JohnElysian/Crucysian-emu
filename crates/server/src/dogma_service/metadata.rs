//! Source attribute semantics needed for modifier evaluation.
use super::DogmaAttributeFacts;
use crate::{
    bulk_service::BulkBaseline,
    dogma_static::DogmaStaticCatalog,
    static_catalog::{InventoryTypeCatalog, InventoryTypeFacts},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, OnceLock, PoisonError, RwLock},
};
const ATTRIBUTES: u64 = 800_004;
const MAX_ROWS: usize = 50_000;

#[derive(Clone, Copy)]
struct Row {
    id: u32,
    stackable: Option<bool>,
    high_is_good: Option<bool>,
    category: Option<i16>,
    maximum: Option<u32>,
    recharge: Option<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RechargeDefinition {
    pub charge_attribute: u32,
    pub capacity_attribute: u32,
    pub recharge_attribute: u32,
}
pub struct DogmaAttributeMetadata {
    baseline: Arc<BulkBaseline>,
    rows: Box<[Row]>,
    world_table: OnceLock<Arc<WorldAttributeTable>>,
    type_facts: RwLock<HashMap<u32, Arc<WorldTypeFacts>>>,
}
/// Only publication-static facts belong here. Levels, instance attributes,
/// ownership, location, active effects and time stay in the pilot's snapshot.
pub(crate) struct WorldTypeFacts {
    pub kind: InventoryTypeFacts,
    pub required_skills: BTreeSet<u32>,
}
/// What every dogma world needs from the attribute definitions: each one's
/// evaluation policy, and the `requiredSkillN` attribute IDs. Built once.
pub struct WorldAttributeTable {
    pub policies: Arc<BTreeMap<u32, DogmaAttributeFacts>>,
    pub requirements: Box<[u32]>,
}
fn optional_bool(value: NormalizedCell<'_>) -> Result<Option<bool>> {
    match value {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Integer(0) => Ok(Some(false)),
        NormalizedCell::Integer(1) => Ok(Some(true)),
        _ => bail!("invalid dogma attribute boolean"),
    }
}
fn optional_i16(value: NormalizedCell<'_>) -> Result<Option<i16>> {
    match value {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Integer(v) => Ok(Some(i16::try_from(v)?)),
        _ => bail!("invalid dogma attribute category"),
    }
}
fn optional_id(value: NormalizedCell<'_>) -> Result<Option<u32>> {
    match value {
        NormalizedCell::Null | NormalizedCell::Integer(0) => Ok(None),
        NormalizedCell::Integer(v) if (1..=i64::from(i32::MAX)).contains(&v) => Ok(Some(v as u32)),
        _ => bail!("invalid dogma attribute identity"),
    }
}
impl DogmaAttributeMetadata {
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub fn prepare(baseline: Arc<BulkBaseline>) -> Result<Self> {
        let proof = baseline.proof()?;
        let receipt = proof
            .source_receipts()
            .find(|r| r.id == ATTRIBUTES)
            .context("verified dogma attribute source missing")?;
        ensure!(
            receipt.rows > 0 && receipt.rows <= MAX_ROWS as u64,
            "dogma metadata row budget"
        );
        let source = proof.load_verified_source(ATTRIBUTES, 128 * 1024 * 1024)?;
        ensure!(
            source.source().bulk_id == ATTRIBUTES && source.source().rows as u64 == receipt.rows,
            "dogma metadata receipt mismatch"
        );
        let wanted = [
            ("attributeID", 3),
            ("stackable", 11),
            ("highIsGood", 11),
            ("attributeCategory", 2),
            ("maxAttributeID", 2),
            ("chargeRechargeTimeID", 2),
        ];
        let indices = wanted
            .map(|(name, kind)| {
                let mut iter = source
                    .columns()
                    .iter()
                    .enumerate()
                    .filter(|(_, col)| col.name == name);
                let (index, col) = iter.next().context("dogma metadata column missing")?;
                ensure!(
                    iter.next().is_none() && col.db_type == kind,
                    "dogma metadata descriptor mismatch"
                );
                Ok(index)
            })
            .into_iter()
            .collect::<Result<Vec<usize>>>()?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(source.source().rows)?;
        for row in source.normalized_rows()? {
            let row = row?;
            rows.push(Row {
                id: optional_id(row.cells[indices[0]])?.context("dogma attribute ID missing")?,
                stackable: optional_bool(row.cells[indices[1]])?,
                high_is_good: optional_bool(row.cells[indices[2]])?,
                category: optional_i16(row.cells[indices[3]])?,
                maximum: optional_id(row.cells[indices[4]])?,
                recharge: optional_id(row.cells[indices[5]])?,
            });
        }
        rows.sort_unstable_by_key(|row| row.id);
        ensure!(
            rows.windows(2).all(|v| v[0].id < v[1].id),
            "duplicate dogma metadata"
        );
        Ok(Self {
            baseline,
            rows: rows.into_boxed_slice(),
            world_table: OnceLock::new(),
            type_facts: RwLock::new(HashMap::new()),
        })
    }
    /// The caller has checked that `dogma` is bound to this same baseline.
    pub fn world_table(&self, dogma: &DogmaStaticCatalog) -> Result<Arc<WorldAttributeTable>> {
        if let Some(table) = self.world_table.get() {
            return Ok(Arc::clone(table));
        }
        let mut policies = BTreeMap::new();
        let mut requirements = Vec::new();
        for def in dogma.attribute_definitions() {
            policies.insert(def.id, self.get(def.id)?);
            if let Some(value) = def.default_value {
                ensure!(value.is_finite(), "non-finite dogma default");
            }
            if let Some(name) = dogma.attribute_name(def.id)?
                && let Some(suffix) = name.strip_prefix("requiredSkill")
                && !suffix.is_empty()
                && suffix.bytes().all(|c| c.is_ascii_digit())
            {
                requirements.push(def.id);
            }
        }
        ensure!(
            !requirements.is_empty() && requirements.len() <= 64,
            "dogma requirement definitions missing"
        );
        let table = Arc::new(WorldAttributeTable {
            policies: Arc::new(policies),
            requirements: requirements.into_boxed_slice(),
        });
        Ok(Arc::clone(self.world_table.get_or_init(|| table)))
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub(crate) fn world_type(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &DogmaStaticCatalog,
        type_id: u32,
    ) -> Result<Arc<WorldTypeFacts>> {
        ensure!(
            dogma.matches_catalogs(&self.baseline, types),
            "dogma type publication mismatch"
        );
        if let Some(facts) = self.type_facts.read()
            .unwrap_or_else(PoisonError::into_inner).get(&type_id)
        {
            return Ok(Arc::clone(facts));
        }
        let kind = types.classify(u64::from(type_id))?;
        let table = self.world_table(dogma)?;
        let partition = dogma.type_attribute_partition(type_id)?;
        let mut required_skills = BTreeSet::new();
        for attribute in table.requirements.iter() {
            if let Some(value) = dogma.partition_override(partition.clone(), *attribute)? {
                required_skills.insert(crate::type_requirements::required_skill_type(value)?);
            }
        }
        let facts = Arc::new(WorldTypeFacts { kind, required_skills });
        // All inserted keys have been classified by this finite, pinned catalog.
        Ok(Arc::clone(
            self.type_facts.write().unwrap_or_else(PoisonError::into_inner)
                .entry(type_id).or_insert(facts),
        ))
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
    pub fn get(&self, id: u32) -> Result<DogmaAttributeFacts> {
        let row = self
            .rows
            .binary_search_by_key(&id, |r| r.id)
            .ok()
            .map(|i| self.rows[i])
            .context("dogma attribute metadata unavailable")?;
        Ok(DogmaAttributeFacts {
            stackable: row.stackable.context("dogma stacking policy unknown")?,
            high_is_good: row
                .high_is_good
                .context("dogma beneficial direction unknown")?,
            category: row.category,
            max_attribute: row.maximum,
        })
    }
    /// Target Godma excludes category 8 while discovering recharge fields.
    pub fn recharge_definitions(&self) -> Result<Vec<RechargeDefinition>> {
        self.rows
            .iter()
            .filter(|row| row.category != Some(8))
            .filter_map(|row| {
                row.recharge.map(|recharge_attribute| {
                    Ok(RechargeDefinition {
                        charge_attribute: row.id,
                        capacity_attribute: row.maximum.context("recharge maximum missing")?,
                        recharge_attribute,
                    })
                })
            })
            .collect()
    }
}
