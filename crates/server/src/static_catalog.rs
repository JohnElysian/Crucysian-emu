//! Compact, publication-bound target type/group classification.
//!
//! Preparation is blocking, verifies the same native sources as the retained
//! baseline and runs before listeners or simulation work. This is immutable
//! static metadata, not item ownership or another gameplay authority.
use crate::bulk_service::BulkBaseline;
use anyhow::{Context, Result, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_storage::Storage;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const TYPE_SOURCE: u64 = 600_004;
const GROUP_SOURCE: u64 = 600_002;
const MAX_TYPES: usize = 250_000;
const MAX_GROUPS: usize = 50_000;
const NATIVE_MEMORY: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InventoryTypeFacts {
    pub type_id: u32,
    pub group_id: u32,
    pub category_id: u32,
}

/// Keep the baseline alive so static replacement cannot invalidate the facts.
pub struct InventoryTypeCatalog {
    baseline: Arc<BulkBaseline>,
    facts: Box<[InventoryTypeFacts]>,
    /// Parallel to `facts`. Floats beside the integer facts keep those `Eq`.
    columns: Box<[TypeColumns]>,
    /// Charge groups whose name ends `Crystal` or `Script`: the client's own rule for
    /// charges that load as real items, one per module (`GetCrystalGroups`,
    /// 00682:581-587), sorted.
    crystal_groups: Box<[u32]>,
}
/// A type row's own physical columns, before any Dogma effect. Dogma reads
/// them as the base of capacity (38), mass (4) and radius (162): the target's
/// dgmTypeAttribs carry no rows for them (its info window falls back to
/// `invType.capacity` and `invType.mass`, 00067:2036-2056).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TypeColumns {
    /// Cubic metres.
    pub capacity: f64,
    /// Kilograms.
    pub mass: f64,
    /// Metres.
    pub radius: f64,
    /// Cubic metres per unit.
    pub volume: f64,
}
impl InventoryTypeCatalog {
    pub(crate) fn facts(&self) -> &[InventoryTypeFacts] {
        &self.facts
    }
    pub(crate) fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }

    pub fn prepare(baseline: Arc<BulkBaseline>) -> Result<Self> {
        let types = integers_i4(&baseline, TYPE_SOURCE, &["typeID", "groupID"], MAX_TYPES)?;
        let groups = integers_i4(
            &baseline,
            GROUP_SOURCE,
            &["groupID", "categoryID"],
            MAX_GROUPS,
        )?;
        let facts = join_index(
            types.into_iter().map(|(id, v)| (id, v[0])),
            groups.into_iter().map(|(id, v)| (id, v[0])),
        )?;
        let columns = type_columns(&baseline, &facts)?;
        let crystal_groups = crystal_groups(&baseline)?;
        Ok(Self {
            baseline,
            facts,
            columns,
            crystal_groups,
        })
    }

    /// The type's own physical columns, before any Dogma effect.
    pub fn columns(&self, type_id: u64) -> Result<TypeColumns> {
        let type_id = u32::try_from(type_id).context("invalid inventory type ID")?;
        let index = self
            .facts
            .binary_search_by_key(&type_id, |fact| fact.type_id)
            .map_err(|_| anyhow::anyhow!("inventory type not present in verified catalog"))?;
        Ok(self.columns[index])
    }
    /// Whether a charge group loads as a real item (a crystal or script).
    pub(crate) fn is_crystal_group(&self, group: u32) -> bool {
        self.crystal_groups.binary_search(&group).is_ok()
    }
    /// The type's own cargo capacity in cubic metres, before any Dogma effect.
    pub fn capacity(&self, type_id: u64) -> Result<f64> {
        Ok(self.columns(type_id)?.capacity)
    }

    pub fn classify(&self, type_id: u64) -> Result<InventoryTypeFacts> {
        let type_id = u32::try_from(type_id).context("invalid inventory type ID")?;
        let index = self
            .facts
            .binary_search_by_key(&type_id, |fact| fact.type_id)
            .map_err(|_| anyhow::anyhow!("inventory type not present in verified catalog"))?;
        Ok(self.facts[index])
    }

    pub fn matches_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
}

fn join_index(
    types: impl IntoIterator<Item = (i64, i64)>,
    groups: impl IntoIterator<Item = (i64, i64)>,
) -> Result<Box<[InventoryTypeFacts]>> {
    let mut by_group = BTreeMap::new();
    for (group, category) in groups {
        ensure!(by_group.len() < MAX_GROUPS, "too many inventory groups");
        let (group, category) = (positive_i4(group)?, positive_i4(category)?);
        ensure!(
            by_group.insert(group, category).is_none(),
            "duplicate inventory group"
        );
    }
    ensure!(!by_group.is_empty(), "empty inventory groups");
    let mut facts = Vec::new();
    for (type_id, group_id) in types {
        ensure!(facts.len() < MAX_TYPES, "too many inventory types");
        let (type_id, group_id) = (positive_i4(type_id)?, positive_i4(group_id)?);
        let category_id = *by_group
            .get(&group_id)
            .context("inventory type group missing")?;
        facts.push(InventoryTypeFacts {
            type_id,
            group_id,
            category_id,
        });
    }
    ensure!(!facts.is_empty(), "empty inventory types");
    facts.sort_unstable_by_key(|fact| fact.type_id);
    ensure!(
        facts
            .windows(2)
            .all(|pair| pair[0].type_id != pair[1].type_id),
        "duplicate inventory type"
    );
    Ok(facts.into_boxed_slice())
}
fn type_columns(baseline: &BulkBaseline, facts: &[InventoryTypeFacts]) -> Result<Box<[TypeColumns]>> {
    let proof = baseline.proof()?;
    let rows = proof.load_verified_source(TYPE_SOURCE, NATIVE_MEMORY)?;
    let column = |name: &str| -> Result<usize> {
        let found = rows
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, column)| column.name == name)
            .collect::<Vec<_>>();
        ensure!(found.len() == 1, "ambiguous inventory type column");
        Ok(found[0].0)
    };
    let identity = column("typeID")?;
    let (capacity, mass, radius) = (column("capacity")?, column("mass")?, column("radius")?);
    let volume = column("volume")?;
    let read = |cell: &NormalizedCell, what: &str| -> Result<f64> {
        Ok(match *cell {
            NormalizedCell::Null => 0.0,
            NormalizedCell::Integer(value) if value >= 0 => value as f64,
            NormalizedCell::Real(value) if value.is_finite() && value >= 0.0 => value,
            _ => anyhow::bail!("invalid inventory type {what}"),
        })
    };
    let mut values = vec![TypeColumns::default(); facts.len()];
    for row in rows.normalized_rows()? {
        let row = row?;
        let NormalizedCell::Integer(type_id) = row.cells[identity] else {
            anyhow::bail!("invalid inventory type identity")
        };
        let Ok(type_id) = u32::try_from(type_id) else {
            continue;
        };
        let Ok(index) = facts.binary_search_by_key(&type_id, |fact| fact.type_id) else {
            continue;
        };
        values[index] = TypeColumns {
            capacity: read(&row.cells[capacity], "capacity")?,
            mass: read(&row.cells[mass], "mass")?,
            radius: read(&row.cells[radius], "radius")?,
            volume: read(&row.cells[volume], "volume")?,
        };
    }
    Ok(values.into_boxed_slice())
}
/// Target `const.categoryCharge` (01750:158-172).
const CATEGORY_CHARGE: i64 = 8;
fn crystal_groups(baseline: &BulkBaseline) -> Result<Box<[u32]>> {
    let proof = baseline.proof()?;
    let rows = proof.load_verified_source(GROUP_SOURCE, NATIVE_MEMORY)?;
    let column = |name: &str| -> Result<usize> {
        let found: Vec<_> = rows.columns().iter().enumerate().filter(|(_, c)| c.name == name).collect();
        ensure!(found.len() == 1, "ambiguous inventory group column");
        Ok(found[0].0)
    };
    let (group, category, name) = (column("groupID")?, column("categoryID")?, column("groupName")?);
    let mut groups = Vec::new();
    for row in rows.normalized_rows()? {
        let row = row?;
        let (NormalizedCell::Integer(id), NormalizedCell::Integer(category)) = (row.cells[group], row.cells[category]) else {
            continue;
        };
        if category != CATEGORY_CHARGE {
            continue;
        }
        if let NormalizedCell::Text(text) = row.cells[name]
            && (text.ends_with(b"Crystal") || text.ends_with(b"Script"))
        {
            groups.push(positive_i4(id)?);
        }
    }
    groups.sort_unstable();
    Ok(groups.into_boxed_slice())
}
fn positive_i4(value: i64) -> Result<u32> {
    ensure!(
        (1..=i32::MAX as i64).contains(&value),
        "invalid positive I4 source value"
    );
    Ok(value as u32)
}

/// Shared integer projection for creation and inventory. Source identity,
/// schema and typed row order are verified by `load_verified_source`.
pub(crate) fn integers(
    baseline: &BulkBaseline,
    source: u64,
    names: &[&str],
    wanted: Option<&BTreeSet<i64>>,
) -> Result<BTreeMap<i64, Vec<i64>>> {
    project_integers(baseline, source, names, wanted, None, 2_000_000)
}

fn integers_i4(
    baseline: &BulkBaseline,
    source: u64,
    names: &[&str],
    max_rows: usize,
) -> Result<BTreeMap<i64, Vec<i64>>> {
    project_integers(baseline, source, names, None, Some(3), max_rows)
}

// Both verified target caches contain one non-addressable (0, 0) row. Keep
// positive IDs strict and never treat a zero reference as a valid category.
fn skip_zero_sentinel(id: i64, reference: NormalizedCell<'_>, seen: &mut bool) -> Result<bool> {
    if id != 0 {
        return Ok(false);
    }
    ensure!(
        !*seen && matches!(reference, NormalizedCell::Integer(0)),
        "invalid or duplicate zero sentinel"
    );
    *seen = true;
    Ok(true)
}

fn project_integers(
    baseline: &BulkBaseline,
    source: u64,
    names: &[&str],
    wanted: Option<&BTreeSet<i64>>,
    required_db_type: Option<i64>,
    max_rows: usize,
) -> Result<BTreeMap<i64, Vec<i64>>> {
    ensure!(
        !names.is_empty() && names.len() <= 8 && max_rows > 0,
        "invalid static projection"
    );
    let proof = baseline.proof()?;
    let receipt = proof
        .source_receipts()
        .find(|s| s.id == source)
        .context("verified source missing")?;
    ensure!(
        receipt.rows <= max_rows as u64,
        "static source exceeds row limit"
    );
    let rows = proof.load_verified_source(source, NATIVE_MEMORY)?;
    ensure!(
        rows.source().rows <= max_rows,
        "static source exceeds row limit"
    );
    let indices = names
        .iter()
        .map(|name| {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, col)| col.name == *name)
                .collect::<Vec<_>>();
            ensure!(
                found.len() == 1 && required_db_type.is_none_or(|kind| found[0].1.db_type == kind),
                "ambiguous or invalid static source column"
            );
            Ok(found[0].0)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut output = BTreeMap::new();
    let mut sentinel_seen = false;
    for row in rows.normalized_rows()? {
        let row = row?;
        let NormalizedCell::Integer(id) = row.cells[indices[0]] else {
            anyhow::bail!("invalid static source identity")
        };
        if required_db_type == Some(3)
            && names.len() == 2
            && skip_zero_sentinel(id, row.cells[indices[1]], &mut sentinel_seen)?
        {
            continue;
        }
        if wanted.is_some_and(|wanted| !wanted.contains(&id)) {
            continue;
        }
        ensure!(id > 0, "invalid static source ID {id} in source {source}");
        let values = indices
            .iter()
            .skip(1)
            .map(|&index| {
                let NormalizedCell::Integer(value) = row.cells[index] else {
                    anyhow::bail!("missing static reference")
                };
                ensure!(value > 0, "invalid static reference");
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            output.insert(id, values).is_none(),
            "duplicate static source identity"
        );
    }
    if let Some(wanted) = wanted {
        ensure!(
            output.len() == wanted.len(),
            "static source references are incomplete"
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn join_is_sorted_and_rejects_unknown_or_duplicate_facts() -> Result<()> {
        let facts = join_index([(3, 5), (1, 7)], [(7, 8), (5, 6)])?;
        assert_eq!(
            &*facts,
            &[
                InventoryTypeFacts {
                    type_id: 1,
                    group_id: 7,
                    category_id: 8
                },
                InventoryTypeFacts {
                    type_id: 3,
                    group_id: 5,
                    category_id: 6
                }
            ]
        );
        assert!(join_index([(1, 99)], [(5, 6)]).is_err());
        assert!(join_index([(1, 5), (1, 5)], [(5, 6)]).is_err());
        assert!(join_index([(1, 5)], [(5, 6), (5, 7)]).is_err());
        assert!(join_index([(1, 5)], [(5, 0)]).is_err());
        assert!(join_index([(i64::from(i32::MAX) + 1, 5)], [(5, 6)]).is_err());
        let mut seen = false;
        assert!(skip_zero_sentinel(
            0,
            NormalizedCell::Integer(0),
            &mut seen
        )?);
        assert!(skip_zero_sentinel(0, NormalizedCell::Integer(0), &mut seen).is_err());
        assert!(skip_zero_sentinel(0, NormalizedCell::Integer(1), &mut false).is_err());
        assert!(!skip_zero_sentinel(
            1,
            NormalizedCell::Integer(0),
            &mut false
        )?);
        Ok(())
    }

    #[test]
    #[ignore = "requires a private authority copy and the installed target client"]
    fn private_catalog_preflight() -> Result<()> {
        use crate::bulk_publication::{test_client_profile, verify_native_bulk};
        use std::path::PathBuf;
        let local =
            std::fs::canonicalize(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../_local"))?;
        let db = std::fs::canonicalize(PathBuf::from(
            std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
                .context("private database path required")?,
        ))?;
        ensure!(
            db.starts_with(&local),
            "catalog preflight requires a database inside _local"
        );
        let client = PathBuf::from(
            std::env::var_os("CRUCYSIAN_TEST_CLIENT").context("target client path required")?,
        );
        let storage = Storage::open(db, 4)?;
        let profile = test_client_profile(&storage)?;
        let proof = Arc::new(verify_native_bulk(&storage, &client, Arc::clone(&profile))?);
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::clone(&proof))?);
        let catalog = InventoryTypeCatalog::prepare(baseline)?;
        assert!(catalog.matches_storage(&storage)?);
        assert!(catalog.facts.len() > 1 && catalog.facts.len() <= MAX_TYPES);
        let groups = catalog
            .facts
            .iter()
            .map(|fact| fact.group_id)
            .collect::<BTreeSet<_>>()
            .len();
        println!(
            "verified inventory types={}, referenced groups={}, compact fact bytes={}",
            catalog.facts.len(),
            groups,
            std::mem::size_of_val(catalog.facts.as_ref())
        );
        assert_eq!(
            catalog.classify(catalog.facts[0].type_id as u64)?,
            catalog.facts[0]
        );
        assert!(catalog.classify(0).is_err());
        drop(catalog);
        drop(proof);
        storage.shutdown()?;
        Ok(())
    }
}
