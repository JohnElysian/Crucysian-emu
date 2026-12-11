//! Publication-bound bloodline character types: the client profile's bloodline
//! constants, checked against the published bloodlines. Preparation is blocking.
use crate::{
    bulk_service::BulkBaseline,
    static_catalog::{InventoryTypeCatalog, InventoryTypeFacts},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_tools::client_profile::BloodlineConstants;
use std::{collections::BTreeSet, sync::Arc};

const BLOODLINES: u64 = 3_200_002;
const MAX_BLOODLINES: usize = 4096;
const NATIVE_MEMORY: usize = 16 * 1024 * 1024;

/// Holds the exact baseline lease and the shared type classification catalog.
pub struct CharacterTypeCatalog {
    baseline: Arc<BulkBaseline>,
    types: Arc<InventoryTypeCatalog>,
    constants: BloodlineConstants,
    bloodline_source_sha256: String,
}

impl CharacterTypeCatalog {
    pub fn prepare(baseline: Arc<BulkBaseline>, types: Arc<InventoryTypeCatalog>) -> Result<Self> {
        ensure!(
            types.matches_baseline(&baseline),
            "type catalog belongs to a different baseline"
        );
        let proof = baseline.proof()?;
        ensure!(
            proof.generation() == baseline.generation()
                && proof.manifest_sha256() == baseline.manifest_sha256(),
            "publication identity mismatch"
        );
        let receipt = proof
            .source_receipts()
            .find(|s| s.id == BLOODLINES)
            .context("bloodline source not verified")?;
        ensure!(
            receipt.rows > 0 && receipt.rows <= MAX_BLOODLINES as u64,
            "bloodline row limit exceeded"
        );
        let source_hash = receipt.sha256.to_owned();
        let rows = proof.load_verified_source(BLOODLINES, NATIVE_MEMORY)?;
        ensure!(
            rows.source().bulk_id == BLOODLINES && rows.source().rows as u64 == receipt.rows,
            "bloodline source receipt mismatch"
        );
        let mut columns = rows
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, column)| column.name == "bloodlineID");
        let (column_index, column) = columns.next().context("bloodline ID column missing")?;
        ensure!(
            columns.next().is_none() && column.db_type == 3,
            "invalid bloodline ID descriptor"
        );
        let mut ids = Vec::new();
        ids.try_reserve_exact(rows.source().rows)?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let NormalizedCell::Integer(id) = row.cells[column_index] else {
                bail!("invalid bloodline ID cell");
            };
            ids.push(id);
        }
        ensure!(
            ids.len() as u64 == receipt.rows,
            "bloodline row count mismatch"
        );
        drop(rows);
        let constants = proof.bloodline_constants().clone();
        validate_mapping(&ids, constants.entries(), |id| types.classify(id))?;
        Ok(Self {
            baseline,
            types,
            constants,
            bloodline_source_sha256: source_hash,
        })
    }

    pub fn type_for_bloodline(&self, id: u32) -> Result<u32> {
        let entries = self.constants.entries();
        let index = entries
            .binary_search_by_key(&id, |pair| pair.0)
            .map_err(|_| anyhow::anyhow!("bloodline not present in verified catalog"))?;
        let type_id = entries[index].1;
        let facts = self.types.classify(u64::from(type_id))?;
        ensure!(
            facts.type_id == type_id && facts.group_id == 1,
            "invalid character type classification"
        );
        Ok(type_id)
    }
    pub fn entries(&self) -> &[(u32, u32)] {
        self.constants.entries()
    }
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub fn matches_storage(&self, storage: &crucysian_storage::Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
    pub fn bloodline_source_sha256(&self) -> &str {
        &self.bloodline_source_sha256
    }
    pub fn blue_sha256(&self) -> &str {
        self.constants.blue_sha256()
    }
    pub fn evelib_sha256(&self) -> &str {
        self.constants.evelib_sha256()
    }
    pub fn encrypted_member_sha256(&self) -> &str {
        self.constants.encrypted_member_sha256()
    }
    pub fn decoded_module_sha256(&self) -> &str {
        self.constants.decoded_module_sha256()
    }
    pub fn mapping_sha256(&self) -> &str {
        self.constants.mapping_sha256()
    }
}

fn validate_mapping(
    ids: &[i64],
    entries: &[(u32, u32)],
    classify: impl Fn(u64) -> Result<InventoryTypeFacts>,
) -> Result<()> {
    ensure!(
        !ids.is_empty() && ids.len() <= MAX_BLOODLINES && entries.len() == ids.len(),
        "bloodline mapping count mismatch"
    );
    let mut known = BTreeSet::new();
    for &id in ids {
        ensure!(
            (1..=i64::from(i32::MAX)).contains(&id) && known.insert(id as u32),
            "invalid or duplicate bloodline ID"
        );
    }
    let mut previous = 0;
    for &(bloodline, type_id) in entries {
        ensure!(
            bloodline > previous && bloodline <= i32::MAX as u32 && known.contains(&bloodline),
            "invalid or unmatched bloodline mapping"
        );
        ensure!(
            type_id > 0 && type_id <= i32::MAX as u32,
            "invalid character type ID"
        );
        let facts = classify(u64::from(type_id))?;
        ensure!(
            facts.type_id == type_id && facts.group_id == 1,
            "mapped type is not a verified character type"
        );
        previous = bloodline;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn character(id: u64) -> Result<InventoryTypeFacts> {
        Ok(InventoryTypeFacts {
            type_id: u32::try_from(id)?,
            group_id: 1,
            category_id: 1,
        })
    }
    #[test]
    fn mapping_requires_exact_positive_unique_ids_and_character_types() {
        let entries = [(1, 101), (2, 102)];
        assert!(validate_mapping(&[2, 1], &entries, character).is_ok());
        for ids in [&[1, 1][..], &[0, 2], &[1, 3], &[]] {
            assert!(validate_mapping(ids, &entries, character).is_err());
        }
        assert!(validate_mapping(&[1, 2], &[(1, 101), (1, 102)], character).is_err());
        assert!(validate_mapping(&[1, 2], &[(2, 102), (1, 101)], character).is_err());
        assert!(validate_mapping(&[1, 2], &[(1, 101), (2, 0)], character).is_err());
        assert!(validate_mapping(&[1, 2], &entries, |_| anyhow::bail!("unknown type")).is_err());
        assert!(
            validate_mapping(&[1, 2], &entries, |id| Ok(InventoryTypeFacts {
                type_id: id as u32,
                group_id: 2,
                category_id: 1
            }))
            .is_err()
        );
        assert!(
            validate_mapping(&[1, 2], &entries, |_| Ok(InventoryTypeFacts {
                type_id: 999,
                group_id: 1,
                category_id: 1
            }))
            .is_err()
        );
    }

    #[test]
    #[ignore = "requires designated private database and target client"]
    fn private_character_type_preflight() -> Result<()> {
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
            let catalog = CharacterTypeCatalog::prepare(Arc::clone(&baseline), Arc::clone(&types))?;
            ensure!(
                catalog.matches_storage(&storage)? && catalog.matches_baseline(&baseline),
                "catalog identity mismatch"
            );
            ensure!(
                !catalog.entries().is_empty(),
                "empty character type catalog"
            );
            for &(bloodline, type_id) in catalog.entries() {
                ensure!(
                    catalog.type_for_bloodline(bloodline)? == type_id
                        && types.classify(u64::from(type_id))?.group_id == 1,
                    "character mapping mismatch"
                );
            }
            ensure!(
                catalog.type_for_bloodline(0).is_err()
                    && catalog.type_for_bloodline(u32::MAX).is_err(),
                "invalid bloodline accepted"
            );
            println!(
                "character_types={} bloodline_sha256={} blue_sha256={} evelib_sha256={} member_sha256={} module_sha256={} mapping_sha256={}",
                catalog.entries().len(),
                catalog.bloodline_source_sha256(),
                catalog.blue_sha256(),
                catalog.evelib_sha256(),
                catalog.encrypted_member_sha256(),
                catalog.decoded_module_sha256(),
                catalog.mapping_sha256()
            );
            Ok(())
        })();
        let shutdown = storage.shutdown();
        result?;
        shutdown?;
        Ok(())
    }
}
