//! Reviewed period epic starters and their shared agent locations.
//! No missions, completions, eligibility or agent interactions are implied.
use crate::{agent_service::AgentCatalog, bulk_service::BulkBaseline};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path, sync::Arc};

pub const EPIC_RECEIPT_SHA256: &str =
    "2d423522e09a0b5b17c1deeaf073d252949ce31f3b0bc9859c2dec0c788b1132";
const ASSOCIATIONS_SHA256: &str =
    "245bf4400781bc13d96b2e9e588301e4ea15b7eb083b2f2ce4eac4cdaf21050b";
const SDE_SHA256: &str = "80c96ded40ced75a4e0d26b20bf22b8e9eaf2e8820f65922301ee44456f13386";
const MAX_RECEIPT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum PeriodEpicPolicy {
    ReviewedCrucibleEpicAgentsV1,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpicAssociation {
    pub agent_id: u32,
    pub epic_arc_id: u32,
    pub solar_system_id: u32,
}
pub struct EpicArcCatalog {
    baseline: Arc<BulkBaseline>,
    associations: Box<[EpicAssociation]>,
    graph: Arc<Graph>,
}
impl EpicArcCatalog {
    /// Review the sealed receipt against the active shared location authority.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        agents: &AgentCatalog,
        path: &Path,
        _: PeriodEpicPolicy,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            agents.matches_baseline(&baseline) && agents.has_period_locations(),
            "epic and agent baselines differ"
        );
        let file = File::open(path).context("open reviewed epic receipt")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_RECEIPT as u64,
            "epic receipt size"
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_RECEIPT + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_RECEIPT
                && sha256_matches_hex(&Sha256::digest(&bytes).into(), EPIC_RECEIPT_SHA256),
            "unreviewed epic receipt"
        );
        let receipt: Json = serde_json::from_slice(&bytes)?;
        ensure!(
            receipt["schema_version"] == 1
                && receipt["policy"] == "ReviewedCrucibleEpicAgentsV1"
                && receipt["target"]["build"] == 360229
                && receipt["sde"]["sha256"] == SDE_SHA256
                && receipt["associations_sha256"] == ASSOCIATIONS_SHA256,
            "epic receipt policy mismatch"
        );
        baseline.ensure_reviewed_sources(&receipt["target"]["sources"], "epic receipt")?;
        let rows = receipt["associations"]
            .as_array()
            .context("epic associations missing")?;
        ensure!(rows.len() == 13, "epic association count");
        let mut associations = Vec::with_capacity(13);
        let mut previous = 0;
        let mut counts = [0u8; 7];
        for row in rows {
            let agent = id(&row["agent_id"])?;
            let arc = id(&row["epic_arc_id"])?;
            let system = id(&row["actual_system_id"])?;
            ensure!(agent > previous, "unordered or duplicate epic agent");
            previous = agent;
            let index = match arc {
                29 => 0,
                40 => 1,
                48 => 2,
                52 => 3,
                53 => 4,
                55 => 5,
                56 => 6,
                _ => bail!("unsupported epic arc"),
            };
            counts[index] += 1;
            let actual = agents
                .assignment(agent)
                .context("epic agent not in target catalog")?;
            ensure!(
                actual.agent_type_id == 10
                    && actual.corporation_id == id(&row["corporation_id"])?
                    && u32::from(actual.level) == id(&row["level"])?
                    && actual.division_id == id(&row["division_id"])?
                    && actual.home_station_id == Some(id(&row["target_home_station_id"])?),
                "epic assignment differs from target catalog"
            );
            let location = id(&row["sde_location_id"])?;
            ensure!(
                actual.location_id == Some(location),
                "epic location differs from shared agent location authority"
            );
            ensure!(
                agents.solar_system_of(agent) == Some(system),
                "epic system differs from shared agent location authority"
            );
            match row["location_resolution"].as_str() {
                Some("cru15-solar-system") => {
                    ensure!(location == system, "invalid in-space agent system")
                }
                Some("cru15-station-parent") => ensure!(
                    Some(location) == actual.station_id
                        && agents.solar_system_of(agent) == Some(system),
                    "invalid station agent system"
                ),
                _ => bail!("unsupported epic location resolution"),
            }
            associations.push(EpicAssociation {
                agent_id: agent,
                epic_arc_id: arc,
                solar_system_id: system,
            });
        }
        ensure!(counts == [1, 1, 1, 1, 1, 4, 4], "epic faction counts");
        let canonical = associations
            .iter()
            .map(|r| [r.agent_id, r.epic_arc_id, r.solar_system_id])
            .collect::<Vec<_>>();
        ensure!(
            sha256_matches_hex(
                &Sha256::digest(serde_json::to_vec(&canonical)?).into(),
                ASSOCIATIONS_SHA256
            ),
            "epic association digest mismatch"
        );
        let graph = Arc::new(project(&associations, limits)?);
        Ok(Self {
            baseline,
            associations: associations.into_boxed_slice(),
            graph,
        })
    }
    pub fn associations(&self) -> &[EpicAssociation] {
        &self.associations
    }
    pub fn holoscreen_agents(&self) -> Arc<Graph> {
        Arc::clone(&self.graph)
    }
    pub fn matches_storage(&self, storage: &crucysian_storage::Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
}
fn id(value: &Json) -> Result<u32> {
    let v = value.as_u64().context("invalid epic integer")?;
    ensure!((1..=i32::MAX as u64).contains(&v), "epic integer bounds");
    Ok(v as u32)
}
use crucysian_protocol::push;
fn project(associations: &[EpicAssociation], limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut list = Vec::with_capacity(associations.len());
    for row in associations {
        let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
        let agent_key = push(&mut g, Value::Bytes(b"agentID".to_vec()));
        let arc_key = push(&mut g, Value::Bytes(b"epicArcID".to_vec()));
        let agent = push(&mut g, Value::Int(i64::from(row.agent_id)));
        let arc = push(&mut g, Value::Int(i64::from(row.epic_arc_id)));
        let state = push(
            &mut g,
            Value::Dict(vec![(agent_key, agent), (arc_key, arc)]),
        );
        list.push(push(&mut g, Value::Instance { class, state }));
    }
    g.root = push(&mut g, Value::List(list));
    encode_legacy(&g, limits)?;
    Ok(g)
}
