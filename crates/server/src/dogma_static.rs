//! Immutable dogma facts projected from the already verified publication.
//!
//! This is not an instance-state authority, effect evaluator or evidence of
//! native interoperability. Preparation is blocking and belongs off I/O.
use crate::{bulk_service::BulkBaseline, static_catalog::InventoryTypeCatalog};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::{NativeRowset, NormalizedCell};
use crucysian_storage::Storage;
use std::sync::Arc;

const ATTRIBUTES: u64 = 800_004;
const EFFECTS: u64 = 800_005;
const TYPE_ATTRIBUTES: u64 = 800_006;
const TYPE_EFFECTS: u64 = 800_007;
const NATIVE_MEMORY: usize = 128 * 1024 * 1024;
const MAX_ATTRIBUTES: usize = 50_000;
const MAX_EFFECTS: usize = 100_000;
const MAX_TYPE_ATTRIBUTES: usize = 1_000_000;
const MAX_TYPE_EFFECTS: usize = 200_000;
const MAX_NAMES: usize = 4 * 1024 * 1024;
const MAX_NAME: usize = 512;

#[derive(Clone, Copy, Debug)]
struct Name {
    start: u32,
    len: u16,
}
#[derive(Clone, Copy, Debug)]
pub struct AttributeDefinition {
    pub id: u32,
    pub default_value: Option<f64>,
    pub category: Option<i16>,
    name: Option<Name>,
}
#[derive(Clone, Copy, Debug)]
pub struct EffectDefinition {
    pub id: u32,
    pub category: Option<i16>,
    pub pre_expression: Option<i32>,
    pub post_expression: Option<i32>,
    name: Option<Name>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeAttribute {
    pub type_id: u32,
    pub attribute_id: u32,
    pub value: f64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeEffect {
    pub type_id: u32,
    pub effect_id: u32,
    pub is_default: bool,
}

/// Retained bytes count this catalog's own structure, arrays and string arena;
/// shared publication/type catalogs, allocator overhead and process RSS are
/// deliberately excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DogmaCatalogStats {
    pub attributes: usize,
    pub effects: usize,
    pub type_attributes: usize,
    pub type_effects: usize,
    pub unavailable_type_attribute_rows: usize,
    pub unavailable_type_ids: usize,
    pub retained_owned_bytes: usize,
}

/// References are definitions, not proof that an effect is active or evaluated.
pub struct DogmaStaticCatalog {
    baseline: Arc<BulkBaseline>,
    types: Arc<InventoryTypeCatalog>,
    attributes: Box<[AttributeDefinition]>,
    effects: Box<[EffectDefinition]>,
    type_attributes: Box<[TypeAttribute]>,
    type_effects: Box<[TypeEffect]>,
    unavailable_types: Box<[u32]>,
    unavailable_type_attribute_rows: usize,
    names: Box<str>,
}

fn source(baseline: &BulkBaseline, id: u64, max: usize) -> Result<NativeRowset> {
    let proof = baseline.proof()?;
    let receipt = proof
        .source_receipts()
        .find(|source| source.id == id)
        .context("dogma source not verified")?;
    ensure!(
        receipt.rows > 0 && receipt.rows <= max as u64,
        "dogma source exceeds row bounds"
    );
    let rows = proof.load_verified_source(id, NATIVE_MEMORY)?;
    ensure!(
        rows.source().bulk_id == id && rows.source().rows as u64 == receipt.rows,
        "dogma source receipt mismatch"
    );
    Ok(rows)
}

fn columns(rows: &NativeRowset, wanted: &[(&str, i64)]) -> Result<Vec<usize>> {
    wanted
        .iter()
        .map(|(name, kind)| {
            let mut matches = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, col)| col.name == *name);
            let (index, column) = matches.next().context("dogma source column missing")?;
            ensure!(
                matches.next().is_none() && column.db_type == *kind,
                "dogma source descriptor mismatch"
            );
            Ok(index)
        })
        .collect()
}
fn positive_i4(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        bail!("invalid dogma identity")
    };
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&value),
        "invalid dogma identity"
    );
    Ok(value as u32)
}
fn optional_i16(cell: NormalizedCell<'_>) -> Result<Option<i16>> {
    match cell {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Integer(value) => Ok(Some(i16::try_from(value)?)),
        _ => bail!("invalid dogma I2 value"),
    }
}
fn optional_i32(cell: NormalizedCell<'_>) -> Result<Option<i32>> {
    match cell {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Integer(value) => Ok(Some(i32::try_from(value)?)),
        _ => bail!("invalid dogma I4 value"),
    }
}
fn optional_f64(cell: NormalizedCell<'_>) -> Result<Option<f64>> {
    match cell {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Real(value) if value.is_finite() => Ok(Some(value)),
        _ => bail!("invalid dogma R8 value"),
    }
}
fn boolean(cell: NormalizedCell<'_>) -> Result<bool> {
    match cell {
        NormalizedCell::Integer(0) => Ok(false),
        NormalizedCell::Integer(1) => Ok(true),
        _ => bail!("invalid dogma boolean"),
    }
}
fn name(cell: NormalizedCell<'_>, arena: &mut String) -> Result<Option<Name>> {
    let bytes = match cell {
        NormalizedCell::Null => return Ok(None),
        NormalizedCell::Text(bytes) => bytes,
        _ => bail!("invalid dogma name"),
    };
    ensure!(
        bytes.len() <= MAX_NAME
            && arena
                .len()
                .checked_add(bytes.len())
                .is_some_and(|n| n <= MAX_NAMES),
        "dogma name budget exceeded"
    );
    let value = std::str::from_utf8(bytes)?;
    let span = Name {
        start: u32::try_from(arena.len())?,
        len: u16::try_from(bytes.len())?,
    };
    arena.try_reserve(bytes.len())?;
    arena.push_str(value);
    Ok(Some(span))
}
fn name_at(arena: &str, name: Option<Name>) -> Option<&str> {
    name.map(|name| &arena[name.start as usize..name.start as usize + name.len as usize])
}

fn validate_definitions(
    attributes: &[AttributeDefinition],
    effects: &[EffectDefinition],
) -> Result<()> {
    ensure!(
        !attributes.is_empty() && attributes.windows(2).all(|w| w[0].id < w[1].id),
        "invalid or duplicate dogma attribute"
    );
    ensure!(
        !effects.is_empty() && effects.windows(2).all(|w| w[0].id < w[1].id),
        "invalid or duplicate dogma effect"
    );
    Ok(())
}

impl DogmaStaticCatalog {
    pub(crate) fn matches_catalogs(
        &self,
        baseline: &Arc<BulkBaseline>,
        types: &Arc<InventoryTypeCatalog>,
    ) -> bool {
        Arc::ptr_eq(&self.baseline, baseline) && Arc::ptr_eq(&self.types, types)
    }

    pub(crate) fn attribute_definitions(&self) -> &[AttributeDefinition] {
        &self.attributes
    }
    /// Verify and project each source one at a time; retain the exact baseline
    /// and publication lease shared with the inventory type catalog.
    pub fn prepare(baseline: Arc<BulkBaseline>, types: Arc<InventoryTypeCatalog>) -> Result<Self> {
        ensure!(
            types.matches_baseline(&baseline),
            "dogma and inventory catalog baseline mismatch"
        );
        let mut names = String::new();
        let rows = source(&baseline, ATTRIBUTES, MAX_ATTRIBUTES)?;
        let c = columns(
            &rows,
            &[
                ("attributeID", 3),
                ("attributeName", 129),
                ("attributeCategory", 2),
                ("defaultValue", 5),
            ],
        )?;
        let mut attributes = Vec::new();
        attributes.try_reserve_exact(rows.source().rows)?;
        for row in rows.normalized_rows()? {
            let row = row?;
            attributes.push(AttributeDefinition {
                id: positive_i4(row.cells[c[0]])?,
                name: name(row.cells[c[1]], &mut names)?,
                category: optional_i16(row.cells[c[2]])?,
                default_value: optional_f64(row.cells[c[3]])?,
            });
        }
        drop(rows);
        attributes.sort_unstable_by_key(|value| value.id);

        let rows = source(&baseline, EFFECTS, MAX_EFFECTS)?;
        let c = columns(
            &rows,
            &[
                ("effectID", 3),
                ("effectName", 129),
                ("effectCategory", 2),
                ("preExpression", 3),
                ("postExpression", 3),
            ],
        )?;
        let mut effects = Vec::new();
        effects.try_reserve_exact(rows.source().rows)?;
        for row in rows.normalized_rows()? {
            let row = row?;
            effects.push(EffectDefinition {
                id: positive_i4(row.cells[c[0]])?,
                name: name(row.cells[c[1]], &mut names)?,
                category: optional_i16(row.cells[c[2]])?,
                pre_expression: optional_i32(row.cells[c[3]])?,
                post_expression: optional_i32(row.cells[c[4]])?,
            });
        }
        drop(rows);
        effects.sort_unstable_by_key(|value| value.id);
        validate_definitions(&attributes, &effects)?;

        let rows = source(&baseline, TYPE_ATTRIBUTES, MAX_TYPE_ATTRIBUTES)?;
        let c = columns(&rows, &[("typeID", 3), ("attributeID", 3), ("value", 5)])?;
        let mut type_attributes = Vec::new();
        type_attributes.try_reserve_exact(rows.source().rows)?;
        for row in rows.normalized_rows()? {
            let row = row?;
            type_attributes.push(TypeAttribute {
                type_id: positive_i4(row.cells[c[0]])?,
                attribute_id: positive_i4(row.cells[c[1]])?,
                value: optional_f64(row.cells[c[2]])?.context("null dogma type attribute")?,
            });
        }
        drop(rows);
        type_attributes.sort_unstable_by_key(|v| (v.type_id, v.attribute_id));

        let rows = source(&baseline, TYPE_EFFECTS, MAX_TYPE_EFFECTS)?;
        let c = columns(&rows, &[("typeID", 3), ("effectID", 3), ("isDefault", 11)])?;
        let mut type_effects = Vec::new();
        type_effects.try_reserve_exact(rows.source().rows)?;
        for row in rows.normalized_rows()? {
            let row = row?;
            type_effects.push(TypeEffect {
                type_id: positive_i4(row.cells[c[0]])?,
                effect_id: positive_i4(row.cells[c[1]])?,
                is_default: boolean(row.cells[c[2]])?,
            });
        }
        drop(rows);
        type_effects.sort_unstable_by_key(|v| (v.type_id, v.effect_id));
        let audit = validate_relationships(
            &attributes,
            &effects,
            &type_attributes,
            &type_effects,
            |id| types.classify(u64::from(id)).is_ok(),
        )?;
        Ok(Self {
            baseline,
            types,
            attributes: attributes.into_boxed_slice(),
            effects: effects.into_boxed_slice(),
            type_attributes: type_attributes.into_boxed_slice(),
            type_effects: type_effects.into_boxed_slice(),
            unavailable_types: audit.unavailable_types,
            unavailable_type_attribute_rows: audit.unavailable_rows,
            names: names.into_boxed_str(),
        })
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn stats(&self) -> DogmaCatalogStats {
        DogmaCatalogStats {
            attributes: self.attributes.len(),
            effects: self.effects.len(),
            type_attributes: self.type_attributes.len(),
            type_effects: self.type_effects.len(),
            unavailable_type_attribute_rows: self.unavailable_type_attribute_rows,
            unavailable_type_ids: self.unavailable_types.len(),
            retained_owned_bytes: std::mem::size_of::<Self>()
                + std::mem::size_of_val(self.attributes.as_ref())
                + std::mem::size_of_val(self.effects.as_ref())
                + std::mem::size_of_val(self.type_attributes.as_ref())
                + std::mem::size_of_val(self.type_effects.as_ref())
                + std::mem::size_of_val(self.unavailable_types.as_ref())
                + self.names.len(),
        }
    }
    /// Sorted source type IDs with type-attribute rows but no addressable
    /// inventory type. Rows remain retained, and normal lookups reject them.
    pub fn unavailable_type_ids(&self) -> &[u32] {
        &self.unavailable_types
    }
    /// Source audit only: the returned rows do not make this an addressable
    /// type. Normal gameplay lookups still require inventory classification.
    pub fn unavailable_type_attribute_rows(&self, type_id: u32) -> Result<&[TypeAttribute]> {
        ensure!(
            self.unavailable_types.binary_search(&type_id).is_ok(),
            "type is not an unavailable source reference"
        );
        let start = self
            .type_attributes
            .partition_point(|row| row.type_id < type_id);
        let end = self
            .type_attributes
            .partition_point(|row| row.type_id <= type_id);
        Ok(&self.type_attributes[start..end])
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
    pub fn matches_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub fn attribute(&self, id: u32) -> Option<&AttributeDefinition> {
        self.attributes
            .binary_search_by_key(&id, |v| v.id)
            .ok()
            .map(|i| &self.attributes[i])
    }
    pub fn effect(&self, id: u32) -> Option<&EffectDefinition> {
        self.effects
            .binary_search_by_key(&id, |v| v.id)
            .ok()
            .map(|i| &self.effects[i])
    }
    pub fn attribute_name(&self, id: u32) -> Result<Option<&str>> {
        Ok(name_at(
            &self.names,
            self.attribute(id).context("unknown dogma attribute")?.name,
        ))
    }
    pub fn effect_name(&self, id: u32) -> Result<Option<&str>> {
        Ok(name_at(
            &self.names,
            self.effect(id).context("unknown dogma effect")?.name,
        ))
    }
    /// Missing definition/type is an error; no explicit override is None.
    pub fn type_override(&self, type_id: u32, attribute_id: u32) -> Result<Option<f64>> {
        self.types.classify(u64::from(type_id))?;
        self.attribute(attribute_id)
            .context("unknown dogma attribute")?;
        Ok(self
            .type_attributes
            .binary_search_by_key(&(type_id, attribute_id), |v| (v.type_id, v.attribute_id))
            .ok()
            .map(|i| self.type_attributes[i].value))
    }
    /// All verified explicit type values, preserving the source order by ID.
    /// These are base facts, not evaluated instance attributes.
    pub fn type_attributes(&self, type_id: u32) -> Result<&[TypeAttribute]> {
        let partition = self.type_attribute_partition(type_id)?;
        Ok(&self.type_attributes[partition])
    }
    /// Private, owned offsets into this catalog's verified immutable partition.
    /// A world derives these offsets from the exact catalog Arc that it retains.
    pub(crate) fn type_attribute_partition(&self, type_id: u32) -> Result<std::ops::Range<usize>> {
        self.types.classify(u64::from(type_id))?;
        let start = self
            .type_attributes
            .partition_point(|v| v.type_id < type_id);
        let end = self
            .type_attributes
            .partition_point(|v| v.type_id <= type_id);
        Ok(start..end)
    }
    pub(crate) fn partition_override(
        &self,
        partition: std::ops::Range<usize>,
        attribute_id: u32,
    ) -> Result<Option<f64>> {
        let rows = self
            .type_attributes
            .get(partition)
            .context("invalid Dogma type partition")?;
        Ok(rows
            .binary_search_by_key(&attribute_id, |v| v.attribute_id)
            .ok()
            .map(|i| rows[i].value))
    }
    /// Returns None only for a known attribute with a null source default and
    /// no override. It does not apply instance modifiers, stacking or effects.
    pub fn type_base_or_default(&self, type_id: u32, attribute_id: u32) -> Result<Option<f64>> {
        let override_value = self.type_override(type_id, attribute_id)?;
        Ok(override_value.or(self
            .attribute(attribute_id)
            .context("unknown dogma attribute")?
            .default_value))
    }
    pub fn effects_for_type(&self, type_id: u32) -> Result<&[TypeEffect]> {
        self.types.classify(u64::from(type_id))?;
        let start = self.type_effects.partition_point(|v| v.type_id < type_id);
        let end = self.type_effects.partition_point(|v| v.type_id <= type_id);
        Ok(&self.type_effects[start..end])
    }
}

struct RelationshipAudit {
    unavailable_types: Box<[u32]>,
    unavailable_rows: usize,
}

fn validate_relationships(
    attributes: &[AttributeDefinition],
    effects: &[EffectDefinition],
    type_attributes: &[TypeAttribute],
    type_effects: &[TypeEffect],
    has_type: impl Fn(u32) -> bool,
) -> Result<RelationshipAudit> {
    ensure!(
        type_attributes
            .windows(2)
            .all(|w| (w[0].type_id, w[0].attribute_id) < (w[1].type_id, w[1].attribute_id)),
        "duplicate type attribute"
    );
    ensure!(
        type_effects
            .windows(2)
            .all(|w| (w[0].type_id, w[0].effect_id) < (w[1].type_id, w[1].effect_id)),
        "duplicate type effect"
    );
    let mut unavailable_types = Vec::new();
    let mut unavailable_rows = 0usize;
    for entry in type_attributes {
        ensure!(
            attributes
                .binary_search_by_key(&entry.attribute_id, |v| v.id)
                .is_ok(),
            "type attribute has unknown attribute"
        );
        if !has_type(entry.type_id) {
            unavailable_rows = unavailable_rows
                .checked_add(1)
                .context("unavailable row count overflow")?;
            if unavailable_types.last() != Some(&entry.type_id) {
                unavailable_types.try_reserve(1)?;
                unavailable_types.push(entry.type_id);
            }
        }
    }
    for entry in type_effects {
        ensure!(
            has_type(entry.type_id)
                && effects
                    .binary_search_by_key(&entry.effect_id, |v| v.id)
                    .is_ok(),
            "type effect has unknown reference"
        );
    }
    Ok(RelationshipAudit {
        unavailable_types: unavailable_types.into_boxed_slice(),
        unavailable_rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_values_preserve_null_and_f64_and_reject_invalid_inputs() -> Result<()> {
        assert_eq!(optional_f64(NormalizedCell::Null)?, None);
        assert_eq!(
            optional_f64(NormalizedCell::Real(-0.0))?.unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        assert!(optional_f64(NormalizedCell::Real(f64::NAN)).is_err());
        assert!(optional_f64(NormalizedCell::Integer(1)).is_err());
        assert!(positive_i4(NormalizedCell::Integer(0)).is_err());
        assert!(positive_i4(NormalizedCell::Integer(i64::from(i32::MAX) + 1)).is_err());
        assert!(boolean(NormalizedCell::Integer(2)).is_err());
        let mut arena = String::new();
        let span = name(NormalizedCell::Text(b"capability"), &mut arena)?;
        assert_eq!(name_at(&arena, span), Some("capability"));
        assert!(name(NormalizedCell::Text(&[0xff]), &mut arena).is_err());
        assert!(name(NormalizedCell::Text(&[b'x'; MAX_NAME + 1]), &mut arena).is_err());
        Ok(())
    }

    #[test]
    fn relationship_validation_rejects_duplicates_and_missing_references() -> Result<()> {
        let attrs = [AttributeDefinition {
            id: 7,
            default_value: None,
            category: None,
            name: None,
        }];
        let effects = [EffectDefinition {
            id: 9,
            category: None,
            pre_expression: None,
            post_expression: None,
            name: None,
        }];
        let ta = [TypeAttribute {
            type_id: 3,
            attribute_id: 7,
            value: 1.5,
        }];
        let te = [TypeEffect {
            type_id: 3,
            effect_id: 9,
            is_default: false,
        }];
        validate_definitions(&attrs, &effects)?;
        assert!(validate_definitions(&[attrs[0], attrs[0]], &effects).is_err());
        assert!(validate_definitions(&attrs, &[effects[0], effects[0]]).is_err());
        validate_relationships(&attrs, &effects, &ta, &te, |id| id == 3)?;
        assert!(validate_relationships(&attrs, &effects, &[ta[0], ta[0]], &te, |_| true).is_err());
        assert!(validate_relationships(&attrs, &effects, &ta, &[te[0], te[0]], |_| true).is_err());
        // A missing type is retained and reported for type attributes, but
        // remains an error for type effects.
        let audit = validate_relationships(&attrs, &effects, &ta, &[], |_| false)?;
        assert_eq!(&*audit.unavailable_types, &[3]);
        assert_eq!(audit.unavailable_rows, 1);
        let attrs_with_second = [
            attrs[0],
            AttributeDefinition {
                id: 8,
                default_value: None,
                category: None,
                name: None,
            },
        ];
        let same_missing_type = [
            ta[0],
            TypeAttribute {
                type_id: 3,
                attribute_id: 8,
                value: 2.5,
            },
        ];
        let audit = validate_relationships(
            &attrs_with_second,
            &effects,
            &same_missing_type,
            &[],
            |_| false,
        )?;
        assert_eq!(&*audit.unavailable_types, &[3]);
        assert_eq!(audit.unavailable_rows, 2);
        assert!(validate_relationships(&attrs, &effects, &ta, &te, |_| false).is_err());
        assert!(validate_relationships(&[], &effects, &ta, &te, |_| true).is_err());
        assert!(validate_relationships(&attrs, &[], &ta, &te, |_| true).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the designated schema-current private authority copy and installed client"]
    fn private_dogma_catalog_preflight() -> Result<()> {
        use crate::bulk_publication::{test_client_profile, verify_native_bulk};
        use rusqlite::{Connection, OpenFlags};
        use std::{path::PathBuf, time::Instant};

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
        let started = Instant::now();
        let storage = Storage::open(&requested, 4)?;
        let result = (|| -> Result<DogmaCatalogStats> {
            let profile = test_client_profile(&storage)?;
            let proof = Arc::new(verify_native_bulk(&storage, &client, Arc::clone(&profile))?);
            let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
            let types = Arc::new(InventoryTypeCatalog::prepare(Arc::clone(&baseline))?);
            let dogma = DogmaStaticCatalog::prepare(baseline, types)?;
            ensure!(dogma.matches_storage(&storage)?, "dogma authority mismatch");
            let stats = dogma.stats();
            ensure!(
                dogma.unavailable_type_ids().len() == stats.unavailable_type_ids,
                "dogma audit count mismatch"
            );
            let mut audited_rows = 0usize;
            for &type_id in dogma.unavailable_type_ids() {
                let rows = dogma.unavailable_type_attribute_rows(type_id)?;
                ensure!(
                    !rows.is_empty() && rows.iter().all(|row| row.type_id == type_id),
                    "invalid unavailable source audit"
                );
                audited_rows += rows.len();
                ensure!(
                    dogma
                        .type_override(type_id, dogma.attributes[0].id)
                        .is_err()
                        && dogma
                            .type_base_or_default(type_id, dogma.attributes[0].id)
                            .is_err(),
                    "unavailable type unexpectedly addressable"
                );
            }
            ensure!(
                audited_rows == stats.unavailable_type_attribute_rows,
                "dogma unavailable row count mismatch"
            );
            println!(
                "dogma_preflight attributes={} effects={} type_attributes={} type_effects={} unavailable_type_attribute_rows={} unavailable_type_ids={} retained_owned_bytes={} elapsed_ms={}",
                stats.attributes,
                stats.effects,
                stats.type_attributes,
                stats.type_effects,
                stats.unavailable_type_attribute_rows,
                stats.unavailable_type_ids,
                stats.retained_owned_bytes,
                started.elapsed().as_millis()
            );
            Ok(stats)
        })();
        // The closure's proof, baseline, types and catalog are all dropped
        // before shutdown, even on a constructor error.
        let shutdown = storage.shutdown();
        let stats = result?;
        shutdown?;
        ensure!(stats.retained_owned_bytes > 0, "empty dogma catalog");
        Ok(())
    }
}
