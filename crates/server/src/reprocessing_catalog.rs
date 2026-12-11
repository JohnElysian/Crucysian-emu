//! Prepared target recipes and NPC-station terms. No static I/O on an RPC.
//! Unresolvable source identities are counted and excluded, never replaced.
use crate::{
    bulk_service::BulkBaseline, dogma_static::DogmaStaticCatalog,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::{NativeRowset, NormalizedCell};
use crucysian_domain::skills::SkillRules;
use crucysian_storage::{
    Storage,
    reprocessing::{MaterialRecipe, Recipe, RuleCatalog, StationTerms},
    static_snapshot::SnapshotTable,
};
use rusqlite::types::ValueRef;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Clone, Copy)]
pub enum ReprocessingPolicy {
    ReviewedCrucibleReprocessingV1,
}
#[derive(Debug)]
pub struct ReprocessingCatalogStats {
    pub source_material_rows: usize,
    pub recipes: usize,
    pub zero_material_rows: usize,
    pub excluded_input_ids: Vec<u32>,
    pub excluded_missing_output_ids: Vec<u32>,
    pub excluded_processing_skill_ids: Vec<u32>,
    pub supported_npc_stations: usize,
    pub excluded_station_ids: Vec<u64>,
}
pub struct ReprocessingCatalog {
    pub(crate) rules: Arc<RuleCatalog>,
    pub(crate) skills: Arc<SkillRules>,
    pub(crate) types: Arc<InventoryTypeCatalog>,
    baseline: Arc<BulkBaseline>,
    pub stats: ReprocessingCatalogStats,
}
impl ReprocessingCatalog {
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        types: Arc<InventoryTypeCatalog>,
        dogma: Arc<DogmaStaticCatalog>,
        skills: Arc<SkillRules>,
        policy: ReprocessingPolicy,
    ) -> Result<Self> {
        let ReprocessingPolicy::ReviewedCrucibleReprocessingV1 = policy;
        ensure!(
            types.matches_baseline(&baseline)
                && dogma.generation() == baseline.generation()
                && dogma.manifest_sha256() == baseline.manifest_sha256()
                && skills.generation() == baseline.generation()
                && skills.manifest_hex() == baseline.manifest_sha256(),
            "reprocessing catalog publication mismatch"
        );
        for skill in [3385, 3389, 3357, 3359, 3361, 12196] {
            skills.get(skill)?;
        }
        let refining = percent_basis_points(
            dogma
                .type_override(3385, 379)?
                .context("missing Refining coefficient")?,
        )?;
        let efficiency = percent_basis_points(
            dogma
                .type_override(3389, 379)?
                .context("missing Refinery Efficiency coefficient")?,
        )?;
        ensure!(
            refining == 200 && efficiency == 400,
            "target refining coefficient differs from reviewed formula"
        );
        let rows = source(&baseline, 600_004, 250_000)?;
        let cols = columns(&rows, &["typeID", "portionSize", "description"])?;
        let mut portions = BTreeMap::new();
        let mut descriptions = BTreeMap::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let kind = positive(row.cells[cols[0]])?;
            if kind == 0 {
                continue;
            }
            if let NormalizedCell::Integer(portion) = row.cells[cols[1]] {
                if portion > 0 {
                    portions.insert(kind, u32::try_from(portion)?);
                }
            }
            if let NormalizedCell::Text(text) = row.cells[cols[2]] {
                if types
                    .classify(u64::from(kind))
                    .is_ok_and(|v| v.category_id == 16)
                {
                    descriptions.insert(kind, std::str::from_utf8(text)?.to_owned());
                }
            }
        }
        let rows = source(&baseline, 600_005, 1_000_000)?;
        let cols = columns(&rows, &["typeID", "materialTypeID", "quantity"])?;
        let mut recipes: BTreeMap<u32, Vec<MaterialRecipe>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut zeros = 0;
        let mut count = 0;
        for row in rows.normalized_rows()? {
            let row = row?;
            let kind = nonzero(row.cells[cols[0]])?;
            let material = nonzero(row.cells[cols[1]])?;
            let NormalizedCell::Integer(quantity) = row.cells[cols[2]] else {
                bail!("invalid material quantity")
            };
            ensure!(quantity >= 0, "negative material recipe");
            ensure!(
                seen.insert((kind, material)),
                "duplicate material recipe key"
            );
            count += 1;
            if quantity == 0 {
                zeros += 1;
            }
            let recipe = recipes.entry(kind).or_default();
            ensure!(
                recipe.len() < 24,
                "target material fanout exceeds reviewed bound"
            );
            recipe.push(MaterialRecipe {
                type_id: material,
                quantity: quantity as u64,
            });
        }
        let mut excluded_inputs = vec![];
        let mut missing_outputs = BTreeSet::new();
        let mut missing_skills = BTreeSet::new();
        let mut prepared = vec![];
        for (kind, materials) in recipes {
            let Ok(facts) = types.classify(u64::from(kind)) else {
                excluded_inputs.push(kind);
                continue;
            };
            if [29, 51, 3779].contains(&kind)
                || [237, 18].contains(&facts.group_id)
                || [9, 24].contains(&facts.category_id)
            {
                continue;
            }
            if materials
                .iter()
                .any(|m| types.classify(u64::from(m.type_id)).is_err())
            {
                for material in &materials {
                    if types.classify(u64::from(material.type_id)).is_err() {
                        missing_outputs.insert(material.type_id);
                    }
                }
                excluded_inputs.push(kind);
                continue;
            }
            let Some(&portion_size) = portions.get(&kind) else {
                excluded_inputs.push(kind);
                continue;
            };
            let processing_skill_type = match dogma.type_override(kind, 790)? {
                Some(id) => {
                    ensure!(
                        id.is_finite()
                            && id > 0.0
                            && id <= f64::from(i32::MAX)
                            && id.fract() == 0.0,
                        "invalid processing skill reference"
                    );
                    id as u32
                }
                None if facts.category_id == 25 || facts.group_id == 711 => {
                    excluded_inputs.push(kind);
                    continue;
                }
                None => 12196,
            };
            if skills.get(processing_skill_type).is_err() {
                missing_skills.insert(processing_skill_type);
                excluded_inputs.push(kind);
                continue;
            }
            // The target has no explicit per-specialty 5% dogma override. Its
            // authored descriptions corroborate the period formula coefficient.
            ensure!(
                descriptions
                    .get(&processing_skill_type)
                    .is_some_and(|s| s.contains("5%")),
                "processing skill lacks reviewed target 5% description"
            );
            prepared.push(Recipe {
                type_id: kind,
                portion_size,
                processing_skill_type,
                materials: materials.into_boxed_slice(),
            });
        }
        let corps = source(&baseline, 2_800_006, 100_000)?;
        let cols = columns(&corps, &["corporationID", "factionID"])?;
        let mut affiliations = BTreeMap::new();
        for row in corps.normalized_rows()? {
            let row = row?;
            let corporation = nonzero(row.cells[cols[0]])?;
            let faction = match row.cells[cols[1]] {
                NormalizedCell::Null => None,
                cell => Some(nonzero(cell)?),
            };
            ensure!(
                affiliations.insert(corporation, faction).is_none(),
                "duplicate NPC corporation affiliation"
            );
        }
        let proof = baseline.proof()?;
        let snapshot = proof.open_verified_map_snapshot()?;
        let stations = table(snapshot.tables(), "npcStations")?;
        let operations = table(snapshot.tables(), "cache_2209999")?;
        let cols = map_columns(
            stations,
            &[
                "stationID",
                "ownerID",
                "operationID",
                "reprocessingEfficiency",
                "reprocessingStationsTake",
                "reprocessingHangarFlag",
                "isConquerable",
            ],
        )?;
        let opcols = map_columns(operations, &["operationID", "serviceMask"])?;
        let mut masks = BTreeMap::new();
        snapshot.visit_rows("cache_2209999", |_, row| {
            let key = storage_int(row.cell(opcols[0])?)?;
            let mask = storage_int(row.cell(opcols[1])?)?;
            if masks.insert(key, mask).is_some() {
                return Err(crucysian_storage::Error::Integrity(
                    "duplicate operation source".into(),
                ));
            }
            Ok(())
        })?;
        let mut station_terms = vec![];
        let mut excluded_stations = vec![];
        snapshot.visit_rows("npcStations", |_, row| {
            let values = cols
                .iter()
                .map(|c| row.cell(*c))
                .collect::<crucysian_storage::Result<Vec<_>>>()?;
            let station = storage_int(values[0])?;
            let owner = storage_int(values[1])?;
            let operation = storage_int(values[2])?;
            let conquerable = storage_int(values[6])?;
            if conquerable != 0 || masks.get(&operation).is_none_or(|m| m & 48 == 0) {
                return Ok(());
            }
            let Some(faction) = affiliations.get(&(owner as u32)) else {
                excluded_stations.push(station as u64);
                return Ok(());
            };
            let basis = |cell| {
                rate_basis_points(cell)
                    .map_err(|e| crucysian_storage::Error::Integrity(e.to_string()))
            };
            let equipment = basis(values[3])?;
            let take = basis(values[4])?;
            let flag = storage_int(values[5])?;
            if flag != 4 {
                excluded_stations.push(station as u64);
                return Ok(());
            }
            station_terms.push(StationTerms {
                station_id: station as u64,
                owner_id: u32::try_from(owner).map_err(|_| {
                    crucysian_storage::Error::Integrity("invalid station owner".into())
                })?,
                owner_faction: *faction,
                equipment_basis_points: equipment,
                take_basis_points: take,
                hangar_flag: 4,
            });
            Ok(())
        })?;
        let stats = ReprocessingCatalogStats {
            source_material_rows: count,
            recipes: prepared.len(),
            zero_material_rows: zeros,
            excluded_input_ids: excluded_inputs,
            excluded_missing_output_ids: missing_outputs.into_iter().collect(),
            excluded_processing_skill_ids: missing_skills.into_iter().collect(),
            supported_npc_stations: station_terms.len(),
            excluded_station_ids: excluded_stations,
        };
        let rules = Arc::new(RuleCatalog::new(
            baseline.generation(),
            *skills.manifest_sha256(),
            prepared,
            station_terms,
            [refining, efficiency, 500],
        )?);
        Ok(Self {
            rules,
            skills,
            types,
            baseline,
            stats,
        })
    }
    pub fn uses_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
}
fn source(baseline: &BulkBaseline, id: u64, max: usize) -> Result<NativeRowset> {
    let proof = baseline.proof()?;
    let receipt = proof
        .source_receipts()
        .find(|r| r.id == id)
        .context("missing reprocessing source receipt")?;
    ensure!(
        receipt.rows > 0 && receipt.rows <= max as u64,
        "reprocessing source row budget"
    );
    let rows = proof.load_verified_source(id, 128 * 1024 * 1024)?;
    ensure!(
        rows.source().rows as u64 == receipt.rows,
        "reprocessing source row receipt mismatch"
    );
    Ok(rows)
}
fn columns(rows: &NativeRowset, names: &[&str]) -> Result<Vec<usize>> {
    names
        .iter()
        .map(|name| {
            let matches = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name == *name)
                .collect::<Vec<_>>();
            ensure!(matches.len() == 1, "ambiguous reprocessing source column");
            Ok(matches[0].0)
        })
        .collect()
}
fn positive(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        bail!("invalid reprocessing source integer")
    };
    ensure!(
        (0..=i64::from(i32::MAX)).contains(&value),
        "reprocessing source integer outside I4"
    );
    Ok(value as u32)
}
fn nonzero(cell: NormalizedCell<'_>) -> Result<u32> {
    let value = positive(cell)?;
    ensure!(value > 0, "zero reprocessing source identity");
    Ok(value)
}
fn percent_basis_points(value: f64) -> Result<u32> {
    ensure!(
        value.is_finite() && value > 0.0 && value <= 100.0,
        "invalid percentage"
    );
    let basis = value * 100.0;
    ensure!(basis.fract() == 0.0, "percentage not exact basis points");
    Ok(basis as u32)
}
fn rate_basis_points(cell: ValueRef<'_>) -> Result<u32> {
    let value = match cell {
        ValueRef::Real(v) => v,
        ValueRef::Integer(v) => v as f64,
        _ => bail!("unknown station reprocessing rate"),
    };
    ensure!(
        value.is_finite() && (0.0..=1.0).contains(&value),
        "invalid station rate"
    );
    let b = (value * 10_000.0).round();
    ensure!(
        value == b / 10_000.0,
        "station rate not represented by reviewed exact basis points"
    );
    Ok(b as u32)
}
fn table<'a>(tables: &'a [SnapshotTable], name: &str) -> Result<&'a SnapshotTable> {
    tables
        .iter()
        .find(|t| t.source_name == name)
        .context("verified reprocessing map source missing")
}
fn map_columns(table: &SnapshotTable, names: &[&str]) -> Result<Vec<usize>> {
    names
        .iter()
        .map(|name| {
            table
                .columns
                .iter()
                .position(|c| c.name == *name)
                .context("missing station reprocessing field")
        })
        .collect()
}
fn storage_int(cell: ValueRef<'_>) -> crucysian_storage::Result<i64> {
    match cell {
        ValueRef::Integer(v) if v >= 0 => Ok(v),
        _ => Err(crucysian_storage::Error::Integrity(
            "invalid station reprocessing integer".into(),
        )),
    }
}
