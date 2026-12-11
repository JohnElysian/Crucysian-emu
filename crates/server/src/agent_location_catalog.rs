//! Reviewed Crucible agent locations installed in the shared AgentCatalog.
use crate::{agent_service::AgentCatalog, bulk_service::BulkBaseline};
use anyhow::{Context, Result, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::sha256_matches_hex;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs::File, io::Read, path::Path, sync::Arc};

pub const AGENT_LOCATION_RECEIPT_SHA256: &str =
    "31e78f131ab01b7f1a06ae9ee2e178fbe1db5aca481fd3a08600a7fb948616a9";
const LOCATIONS_SHA256: &str = "c7bf2132695097fbfbc2e12c1b6b9cc34943d95def6d1a95ab68acebd549352d";
const SDE_SHA256: &str = "80c96ded40ced75a4e0d26b20bf22b8e9eaf2e8820f65922301ee44456f13386";
const COUNT: usize = 10_973;
const MAX_RECEIPT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum PeriodAgentLocationPolicy {
    ReviewedCrucibleAgentLocationsV1,
}

/// Blocking startup preparation; performs no database or file work in RPCs.
/// On any verification failure the existing AgentCatalog remains unchanged.
pub fn install_period_agent_locations(
    baseline: &Arc<BulkBaseline>,
    agents: &mut AgentCatalog,
    path: &Path,
    _: PeriodAgentLocationPolicy,
) -> Result<()> {
    ensure!(
        agents.matches_baseline(baseline),
        "agent location baseline mismatch"
    );
    let file = File::open(path).context("open reviewed agent location receipt")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_RECEIPT as u64,
        "agent location receipt size"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_RECEIPT + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_RECEIPT
            && sha256_matches_hex(
                &Sha256::digest(&bytes).into(),
                AGENT_LOCATION_RECEIPT_SHA256
            ),
        "unreviewed agent location receipt"
    );
    let receipt: Json = serde_json::from_slice(&bytes)?;
    ensure!(
        receipt["schema_version"] == 1
            && receipt["policy"] == "ReviewedCrucibleAgentLocationsV1"
            && receipt["target"]["build"] == 360229
            && receipt["sde"]["sha256"] == SDE_SHA256
            && receipt["count"] == COUNT
            && receipt["in_space_count"] == 364
            && receipt["locations_sha256"] == LOCATIONS_SHA256,
        "agent location receipt policy mismatch"
    );
    baseline.ensure_reviewed_sources(&receipt["target"]["sources"], "agent location")?;
    let rows = receipt["locations"]
        .as_array()
        .context("agent locations missing")?;
    ensure!(
        rows.len() == COUNT && agents.len() == COUNT,
        "agent location count mismatch"
    );
    let mut locations = Vec::with_capacity(COUNT);
    let mut systems = BTreeSet::new();
    for row in rows {
        let row = row.as_array().context("invalid agent location row")?;
        ensure!(row.len() == 3, "agent location row width");
        let mut fields = [0u32; 3];
        for (out, value) in fields.iter_mut().zip(row) {
            let value = value.as_u64().context("invalid agent location integer")?;
            ensure!(
                (1..=i32::MAX as u64).contains(&value),
                "agent location integer bounds"
            );
            *out = value as u32;
        }
        systems.insert(fields[2]);
        locations.push(fields);
    }
    ensure!(
        sha256_matches_hex(
            &Sha256::digest(serde_json::to_vec(&locations)?).into(),
            LOCATIONS_SHA256
        ),
        "agent location associations digest mismatch"
    );
    let proof = baseline.proof()?;
    let source = proof.load_verified_source(1_400_011, 64 * 1024 * 1024)?;
    let columns = source
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name.eq_ignore_ascii_case("solarSystemID"))
        .collect::<Vec<_>>();
    ensure!(columns.len() == 1, "agent system source descriptor");
    let mut found = BTreeSet::new();
    for row in source.normalized_rows()? {
        let row = row?;
        if let NormalizedCell::Integer(value) = row.cells[columns[0].0] {
            if let Ok(value) = u32::try_from(value) {
                if systems.contains(&value) {
                    ensure!(found.insert(value), "duplicate target system identity");
                }
            }
        }
    }
    ensure!(found == systems, "agent system missing in target source");
    let locations = locations
        .into_iter()
        .map(|[agent, location, system]| (agent, location, system))
        .collect::<Vec<_>>();
    agents.install_period_locations(&locations)
}
