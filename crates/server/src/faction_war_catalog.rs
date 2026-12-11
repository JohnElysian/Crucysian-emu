//! Reviewed period SDE eligibility facts, validated against the target map.
//! The factual receipt and original artifacts remain private.
use crate::{bulk_publication::VerifiedBulkPublication, bulk_service::BulkBaseline};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::{NativeRowset, NormalizedCell};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_storage::{
    Storage,
    faction_warfare::{WARZONE_SYSTEMS, WarzoneCatalog, WarzoneSeed, WarzoneSnapshot},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path, sync::Arc};

pub const WARZONE_RECEIPT_SHA256: &str =
    "ab35d147c4132879a05cd05a99276148f5c6c91a5698f38ce10e32e95d31f176";
const FACTS_SHA256: &str = "a2d05c0f16d8608c7d9c4bfb45badf1268a04dfc33172343f3fd8014425cc0fb";
const SYSTEM_SOURCE_SHA256: &str =
    "56c5898a06d2371fa7c597ceb8f1eeadb5628bf6a93f2b5a3f93fd9651463dde";
const MAX_RECEIPT: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    url: String,
    sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    solar_system_id: u32,
    combat_zone_id: u32,
    original_faction_id: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    policy: String,
    // The publication the receipt was reviewed in: provenance only. The catalog
    // binds to its system source's content (`system_source_sha256`) instead.
    #[serde(rename = "source_generation")]
    _reviewed_generation: u64,
    #[serde(rename = "source_manifest_sha256")]
    _reviewed_manifest_sha256: String,
    system_source_sha256: String,
    facts_sha256: String,
    artifacts: Vec<Artifact>,
    systems: Vec<Record>,
}

pub struct FactionWarCatalog {
    baseline: Arc<BulkBaseline>,
    seed: WarzoneCatalog,
}
fn digest(text: &str) -> Result<[u8; 32]> {
    ensure!(
        text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid warzone digest"
    );
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}
fn columns(rows: &NativeRowset, names: &[&str]) -> Result<Vec<usize>> {
    names
        .iter()
        .map(|name| {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, column)| column.name == *name)
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            ensure!(
                found.len() == 1,
                "warzone source column missing or ambiguous"
            );
            Ok(found[0])
        })
        .collect()
}
fn positive(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        bail!("invalid warzone source identity")
    };
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&value),
        "warzone source identity outside I4"
    );
    Ok(value as u32)
}
fn nullable(cell: NormalizedCell<'_>) -> Result<Option<u32>> {
    if matches!(cell, NormalizedCell::Null) {
        Ok(None)
    } else {
        Ok(Some(positive(cell)?))
    }
}
fn parent_owners(
    proof: &VerifiedBulkPublication,
    source: u64,
    id_name: &str,
    parent_name: Option<&str>,
) -> Result<BTreeMap<u32, (Option<u32>, Option<u32>)>> {
    let rows = proof.load_verified_source(source, 64 * 1024 * 1024)?;
    ensure!(
        rows.source().rows > 0 && rows.source().rows <= 100_000,
        "warzone parent source bounds"
    );
    let mut names = vec![id_name, "factionID"];
    if let Some(name) = parent_name {
        names.push(name);
    }
    let cols = columns(&rows, &names)?;
    let mut result = BTreeMap::new();
    for row in rows.normalized_rows()? {
        let row = row?;
        let id = positive(row.cells[cols[0]])?;
        let owner = nullable(row.cells[cols[1]])?;
        let parent = if parent_name.is_some() {
            Some(positive(row.cells[cols[2]])?)
        } else {
            None
        };
        ensure!(
            result.insert(id, (parent, owner)).is_none(),
            "duplicate warzone parent identity"
        );
    }
    Ok(result)
}
impl FactionWarCatalog {
    /// Blocking, bounded preparation. The file is inert JSON, never SQL or a
    /// Python/object deserializer. Every imported system is accounted for.
    pub fn load(path: &Path, baseline: &Arc<BulkBaseline>) -> Result<Self> {
        ensure!(
            std::fs::symlink_metadata(path)?.file_type().is_file(),
            "warzone receipt must be a regular file"
        );
        let mut file = File::open(path)?;
        ensure!(
            file.metadata()?.len() <= MAX_RECEIPT,
            "warzone receipt size limit"
        );
        let mut raw = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(MAX_RECEIPT + 1)
            .read_to_end(&mut raw)?;
        ensure!(
            raw.len() as u64 <= MAX_RECEIPT,
            "warzone receipt grew beyond limit"
        );
        let receipt_digest: [u8; 32] = Sha256::digest(&raw).into();
        ensure!(
            sha256_matches_hex(&receipt_digest, WARZONE_RECEIPT_SHA256),
            "unreviewed warzone factual receipt"
        );
        let receipt: Receipt = serde_json::from_slice(&raw)?;
        ensure!(
            receipt.policy == "ReviewedCrucibleWarzoneCatalogV1"
                && receipt.system_source_sha256 == SYSTEM_SOURCE_SHA256
                && receipt.facts_sha256 == FACTS_SHA256
                && receipt.systems.len() == WARZONE_SYSTEMS,
            "warzone receipt policy mismatch"
        );
        // Hashing the entire reviewed receipt pins every provenance URL/hash;
        // retain strict field validation instead of accepting opaque extras.
        ensure!(
            receipt.artifacts.len() == 5
                && receipt.artifacts.iter().all(|artifact| artifact
                    .url
                    .starts_with("https://www.fuzzwork.co.uk/dump/old/Crucible/")
                    && digest(&artifact.sha256).is_ok()),
            "invalid warzone artifact provenance"
        );
        let systems = receipt
            .systems
            .into_iter()
            .map(|record| WarzoneSeed {
                solar_system_id: record.solar_system_id,
                combat_zone_id: record.combat_zone_id,
                original_faction_id: record.original_faction_id,
            })
            .collect::<Vec<_>>();
        ensure!(
            systems
                .windows(2)
                .all(|p| p[0].solar_system_id < p[1].solar_system_id),
            "warzone identities are not strictly ordered"
        );
        let pairs = systems
            .iter()
            .map(|r| (r.solar_system_id, r.combat_zone_id))
            .collect::<Vec<_>>();
        let factual_digest: [u8; 32] = Sha256::digest(serde_json::to_vec(&pairs)?).into();
        ensure!(
            sha256_matches_hex(&factual_digest, FACTS_SHA256),
            "warzone numeric association mismatch"
        );
        let proof = baseline.proof()?;
        ensure!(
            proof
                .source_receipts()
                .any(|source| source.id == 1_400_011 && source.sha256 == SYSTEM_SOURCE_SHA256),
            "target warzone system source not verified"
        );
        let regions = parent_owners(&proof, 1_400_009, "regionID", None)?;
        let constellations = parent_owners(&proof, 1_400_010, "constellationID", Some("regionID"))?;
        let rows = proof.load_verified_source(1_400_011, 64 * 1024 * 1024)?;
        let cols = columns(
            &rows,
            &["solarSystemID", "constellationID", "factionID", "security"],
        )?;
        let mut remaining = systems
            .iter()
            .map(|row| (row.solar_system_id, row))
            .collect::<BTreeMap<_, _>>();
        for row in rows.normalized_rows()? {
            let row = row?;
            let system = positive(row.cells[cols[0]])?;
            let Some(expected) = remaining.remove(&system) else {
                continue;
            };
            let constellation = positive(row.cells[cols[1]])?;
            let (region, constellation_owner) = constellations
                .get(&constellation)
                .context("warzone constellation missing")?;
            let (_, region_owner) = regions
                .get(&region.context("warzone region missing")?)
                .context("warzone region source missing")?;
            let owner = nullable(row.cells[cols[2]])?
                .or(*constellation_owner)
                .or(*region_owner);
            ensure!(
                owner == Some(expected.original_faction_id),
                "warzone original owner contradicts target hierarchy"
            );
            let NormalizedCell::Real(security) = row.cells[cols[3]] else {
                bail!("warzone security missing")
            };
            ensure!(
                security.is_finite() && security > 0.0 && security < 0.45,
                "warzone is outside target low-security territory"
            );
            let faction = match expected.combat_zone_id {
                3 => 500_003,
                4 => 500_001,
                5 => 500_004,
                6 => 500_002,
                _ => bail!("unknown period combat zone"),
            };
            ensure!(
                faction == expected.original_faction_id,
                "warzone zone-to-faction association changed"
            );
        }
        ensure!(
            remaining.is_empty(),
            "warzone systems absent from verified target source"
        );
        Ok(Self {
            baseline: Arc::clone(baseline),
            seed: WarzoneCatalog {
                catalog_sha256: receipt_digest,
                // Verified above against this universe's own system source, so
                // the seed belongs to this universe's publication.
                source_generation: baseline.generation(),
                source_manifest_sha256: digest(baseline.manifest_sha256())?,
                systems,
            },
        })
    }
    pub fn seed(&self) -> WarzoneCatalog {
        self.seed.clone()
    }
    pub fn catalog_sha256(&self) -> [u8; 32] {
        self.seed.catalog_sha256
    }
    pub fn matches_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub(crate) fn validate_snapshot(&self, snapshot: &WarzoneSnapshot) -> Result<()> {
        ensure!(
            snapshot.systems.len() == self.seed.systems.len()
                && snapshot.systems.iter().map(|state| state.seed).eq(self
                    .seed
                    .systems
                    .iter()
                    .copied()),
            "warzone durable eligibility differs from reviewed catalog"
        );
        Ok(())
    }
}
