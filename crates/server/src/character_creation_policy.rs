//! Explicit starting-location policy over verified target data.
//! School corporation home and bloodline rookie ship are project choices;
//! these joins do not recover the historical server's starting rules.
use crate::{
    bulk_service::BulkBaseline,
    character_creation_catalog::{CharacterCreationCatalog, CreationSelection},
    static_catalog::{InventoryTypeCatalog, InventoryTypeFacts, integers},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartingLocation {
    pub station_id: i64,
    pub solar_system_id: i64,
    pub constellation_id: i64,
    pub region_id: i64,
}

/// Callers must explicitly opt into this policy explicitly.
pub enum StartingPolicy {
    SchoolHomeAndBloodlineRookieShip,
    FixedStationAndBloodlineRookieShip { station_id: u64 },
}

pub struct CharacterCreationPolicy {
    catalog: Arc<CharacterCreationCatalog>,
    baseline: Arc<BulkBaseline>,
    schools: BTreeMap<i64, StartingLocation>,
    ships: BTreeSet<i64>,
    identity: [u8; 32],
    generation: u64,
    manifest: String,
}
impl CharacterCreationPolicy {
    /// Blocking preparation, before request handling. Only compact immutable
    /// choices survive preparation; whole source graphs are dropped promptly.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        catalog: Arc<CharacterCreationCatalog>,
        policy: StartingPolicy,
    ) -> Result<Self> {
        ensure!(
            catalog.matches_baseline(&baseline),
            "creation catalog publication mismatch"
        );
        let types = InventoryTypeCatalog::prepare(Arc::clone(&baseline))?;
        Self::prepare_with_types(baseline, catalog, policy, &types)
    }

    /// Reuse a prepared type catalog from this exact retained publication.
    /// Like `prepare`, this runs before request handling on a blocking worker.
    pub fn prepare_with_types(
        baseline: Arc<BulkBaseline>,
        catalog: Arc<CharacterCreationCatalog>,
        policy: StartingPolicy,
        types: &InventoryTypeCatalog,
    ) -> Result<Self> {
        let fixed_station = match policy {
            StartingPolicy::SchoolHomeAndBloodlineRookieShip => None,
            StartingPolicy::FixedStationAndBloodlineRookieShip { station_id } => {
                let station = i64::try_from(station_id)
                    .context("development station ID exceeds target range")?;
                ensure!(station > 0, "development station ID must be positive");
                Some(station)
            }
        };
        ensure!(
            catalog.matches_baseline(&baseline) && types.matches_baseline(&baseline),
            "creation catalog publication mismatch"
        );
        let school_facts = catalog.school_corporations().collect::<BTreeMap<_, _>>();
        ensure!(
            school_facts.len() == 12,
            "school corporations must be distinct"
        );
        let corporation_ids = school_facts.keys().copied().collect();
        let corporations = integers(
            &baseline,
            2_800_006,
            &["corporationID", "stationID", "solarSystemID", "raceID"],
            Some(&corporation_ids),
        )?;
        let mut station_ids: BTreeSet<i64> = corporations.values().map(|v| v[0]).collect();
        station_ids.extend(fixed_station);
        let stations = integers(
            &baseline,
            2_209_987,
            &["stationID", "solarSystemID"],
            Some(&station_ids),
        )?;
        let system_ids = stations.values().map(|v| v[0]).collect();
        let systems = integers(
            &baseline,
            1_400_011,
            &["solarSystemID", "constellationID"],
            Some(&system_ids),
        )?;
        let constellation_ids = systems.values().map(|v| v[0]).collect();
        let constellations = integers(
            &baseline,
            1_400_010,
            &["constellationID", "regionID"],
            Some(&constellation_ids),
        )?;
        let region_ids = constellations.values().map(|v| v[0]).collect();
        let regions = integers(&baseline, 1_400_009, &["regionID"], Some(&region_ids))?;
        let mut schools = BTreeMap::new();
        for (corp, race) in school_facts {
            let corporation = corporations
                .get(&corp)
                .context("school corporation unavailable")?;
            ensure!(corporation[2] == race, "school corporation race mismatch");
            let school_location = locate(
                corporation[0],
                &stations,
                &systems,
                &constellations,
                &regions,
            )?;
            ensure!(
                school_location.solar_system_id == corporation[1],
                "school corporation station/system disagree"
            );
            schools.insert(corp, school_location);
        }
        if let Some(station) = fixed_station {
            let location = locate(station, &stations, &systems, &constellations, &regions)?;
            for prepared_location in schools.values_mut() {
                *prepared_location = location;
            }
        }
        let ships = catalog.rookie_ship_types().collect::<BTreeSet<_>>();
        verify_rookie_ships(&ships, |type_id| types.classify(type_id))?;
        // Canonical identity includes the complete chosen starting facts as well
        // as the publication. It never hashes volatile timestamps or wire IDs.
        let proof = baseline.proof()?;
        let mut digest = Sha256::new();
        digest.update(b"crucysian-creation-location-rookie-v2\0");
        digest.update(fixed_station.unwrap_or(0).to_le_bytes());
        digest.update(proof.generation().to_le_bytes());
        digest.update(proof.manifest_sha256().as_bytes());
        digest.update(catalog.identity());
        for (&corp, location) in &schools {
            for value in [
                corp,
                location.station_id,
                location.solar_system_id,
                location.constellation_id,
                location.region_id,
            ] {
                digest.update(value.to_le_bytes());
            }
        }
        for kind in &ships {
            digest.update(kind.to_le_bytes());
        }
        let generation = proof.generation();
        let manifest = proof.manifest_sha256().to_owned();
        Ok(Self {
            catalog,
            baseline,
            schools,
            ships,
            identity: digest.finalize().into(),
            generation,
            manifest,
        })
    }
    pub fn identity(&self) -> [u8; 32] {
        self.identity
    }
    pub fn version(&self) -> u64 {
        2
    }
    pub(crate) fn baseline(&self) -> &Arc<BulkBaseline> {
        &self.baseline
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest
    }
    pub(crate) fn validate_selection(
        &self,
        bloodline: i64,
        ancestry: i64,
        school: i64,
        gender: i64,
    ) -> Result<(CreationSelection, StartingLocation)> {
        let choice = self
            .catalog
            .selection(bloodline, ancestry, school, gender)?;
        ensure!(
            self.ships.contains(&choice.ship_type_id),
            "starter ship was not prepared"
        );
        let location = *self
            .schools
            .get(&choice.corporation_id)
            .context("school location was not prepared")?;
        Ok((choice, location))
    }
}

fn locate(
    station: i64,
    stations: &BTreeMap<i64, Vec<i64>>,
    systems: &BTreeMap<i64, Vec<i64>>,
    constellations: &BTreeMap<i64, Vec<i64>>,
    regions: &BTreeMap<i64, Vec<i64>>,
) -> Result<StartingLocation> {
    let system = stations
        .get(&station)
        .context("starting station unavailable")?[0];
    let constellation = systems
        .get(&system)
        .context("starting solar system unavailable")?[0];
    let region = constellations
        .get(&constellation)
        .context("starting constellation unavailable")?[0];
    ensure!(regions.contains_key(&region), "starting region unavailable");
    Ok(StartingLocation {
        station_id: station,
        solar_system_id: system,
        constellation_id: constellation,
        region_id: region,
    })
}

fn verify_rookie_ships(
    ships: &BTreeSet<i64>,
    classify: impl Fn(u64) -> Result<InventoryTypeFacts>,
) -> Result<()> {
    for &ship in ships {
        let type_id = u64::try_from(ship).context("invalid starter ship type")?;
        let facts = classify(type_id).context("starter ship absent from verified types")?;
        ensure!(
            u64::from(facts.type_id) == type_id && facts.group_id == 237 && facts.category_id == 6,
            "bloodline starter is not a verified rookie ship"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rookie_choices_require_matching_verified_group_and_category() -> Result<()> {
        let ships = BTreeSet::from([10, 11]);
        let classify = |id| -> Result<InventoryTypeFacts> {
            Ok(InventoryTypeFacts {
                type_id: u32::try_from(id)?,
                group_id: 237,
                category_id: 6,
            })
        };
        verify_rookie_ships(&ships, classify)?;
        assert!(
            verify_rookie_ships(&ships, |id| Ok(InventoryTypeFacts {
                type_id: u32::try_from(id)?,
                group_id: 236,
                category_id: 6
            }))
            .is_err()
        );
        assert!(
            verify_rookie_ships(&ships, |id| Ok(InventoryTypeFacts {
                type_id: u32::try_from(id)?,
                group_id: 237,
                category_id: 5
            }))
            .is_err()
        );
        assert!(verify_rookie_ships(&ships, |_| anyhow::bail!("missing type")).is_err());
        assert!(
            verify_rookie_ships(&ships, |id| Ok(InventoryTypeFacts {
                type_id: u32::try_from(id + 1)?,
                group_id: 237,
                category_id: 6
            }))
            .is_err()
        );
        Ok(())
    }
}
