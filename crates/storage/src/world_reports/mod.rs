//! Canonical world-report facts. RPC caches are projections, never authorities.
mod mutations;
mod reads;
mod schema;
pub(super) use schema::migrate;

use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

pub const MAX_REPORT_ROWS: usize = 1000;
pub const REPORT_CACHE_SECONDS: u64 = 7200;
#[derive(Debug, Clone, Copy)]
pub struct ReportPolicy {
    lookback_filetime: u64,
    max_rows: usize,
}
impl ReportPolicy {
    /// Lookback is explicit project policy; target labels establish no duration.
    pub fn new(lookback_filetime: u64, max_rows: usize) -> Result<Self> {
        row_bound(max_rows)?;
        if lookback_filetime == 0 || lookback_filetime > 365 * crucysian_domain::clock::FILETIME_DAY {
            return Err(Error::Invalid("holoscreen report lookback"));
        }
        Ok(Self {
            lookback_filetime,
            max_rows,
        })
    }
    pub fn project_default() -> Self {
        Self {
            lookback_filetime: 7 * crucysian_domain::clock::FILETIME_DAY,
            max_rows: 100,
        }
    }
    pub fn lookback_filetime(self) -> u64 {
        self.lookback_filetime
    }
    pub fn max_rows(self) -> usize {
        self.max_rows
    }
}
#[derive(Debug, Clone, Copy)]
pub struct ReportReadRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub now_filetime: u64,
}
#[derive(Debug, Clone)]
pub struct TopBounty {
    pub character_id: u64,
    pub owner_name: String,
    pub minor_units: i64,
}
pub struct TopBountiesSnapshot {
    pub profile: CharacterStateSnapshot,
    pub rows: Vec<TopBounty>,
}
#[derive(Debug, Clone, Copy)]
pub struct SovereigntyReportEntry {
    pub system_id: u32,
    pub old_owner_id: u32,
    pub new_owner_id: u32,
    pub occurred_filetime: u64,
}
#[derive(Debug, Clone, Copy)]
pub struct IncursionReportEntry {
    pub incursion_id: u64,
    pub staging_system_id: u32,
    pub influence: f64,
}
#[derive(Debug, Clone, Copy)]
pub struct EpicArcCompletion {
    pub character_id: u64,
    pub epic_arc_id: u32,
    pub completed_filetime: u64,
}
pub struct HoloscreenReportsSnapshot {
    pub profile: CharacterStateSnapshot,
    pub sovereignty_changes: Vec<SovereigntyReportEntry>,
    pub incursions: Vec<IncursionReportEntry>,
    pub epic_arc_completions: Vec<EpicArcCompletion>,
}
/// Explicit immutable source identity supplied by a validated catalog adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportSource {
    pub generation: u64,
    pub manifest_sha256: [u8; 32],
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedReportEvent {
    pub revision: u64,
    pub replayed: bool,
}
#[derive(Debug, Clone, Copy)]
pub struct SovereigntyTransition {
    pub operation_id: [u8; 16],
    pub source: ReportSource,
    pub system_id: u32,
    pub expected_revision: u64,
    pub previous_owner_id: Option<u32>,
    pub new_owner_id: Option<u32>,
    pub effective_filetime: u64,
}
#[derive(Debug, Clone, Copy)]
pub enum IncursionAction {
    Start {
        staging_system_id: u32,
        influence: f64,
    },
    SetInfluence {
        influence: f64,
    },
    End,
}
#[derive(Debug, Clone, Copy)]
pub struct IncursionTransition {
    pub operation_id: [u8; 16],
    pub source: ReportSource,
    pub incursion_id: u64,
    pub expected_revision: u64,
    pub effective_filetime: u64,
    pub action: IncursionAction,
}
#[derive(Debug, Clone, Copy)]
pub enum EpicArcAction {
    Begin {
        epic_arc_id: u32,
        starting_agent_id: u32,
    },
    Complete,
}
/// Internal agent-journal lifecycle command, never a client RPC. The mission
/// authority must validate actual objectives/terminal completion before Complete.
#[derive(Debug, Clone, Copy)]
pub struct EpicArcTransition {
    pub request: ReportReadRequest,
    pub operation_id: [u8; 16],
    pub source: ReportSource,
    pub run_id: [u8; 16],
    pub expected_revision: u64,
    pub action: EpicArcAction,
}
/// Built only from the server's reviewed, source-bound starting-agent catalog.
pub struct EpicArcRules {
    source: ReportSource,
    starters: BTreeSet<(u32, u32)>,
    identity: [u8; 32],
}
impl EpicArcRules {
    pub fn new(source: ReportSource, starters: Vec<(u32, u32)>) -> Result<Self> {
        if source.generation == 0
            || source.manifest_sha256 == [0; 32]
            || starters.is_empty()
            || starters.len() > 256
            || starters.iter().any(|(arc, agent)| *arc == 0 || *agent == 0)
        {
            return Err(Error::Invalid("epic arc source rules"));
        }
        let count = starters.len();
        let starters = starters.into_iter().collect::<BTreeSet<_>>();
        if starters.len() != count {
            return Err(Error::Invalid("duplicate epic arc starter"));
        }
        let mut hash = digest_header(b"epic_arc_rules", source);
        for (arc, agent) in &starters {
            hash.update(arc.to_le_bytes());
            hash.update(agent.to_le_bytes());
        }
        Ok(Self {
            source,
            starters,
            identity: hash.finalize().into(),
        })
    }
    pub fn source(&self) -> ReportSource {
        self.source
    }
    pub fn allows(&self, arc: u32, agent: u32) -> bool {
        self.starters.contains(&(arc, agent))
    }
    pub fn identity(&self) -> [u8; 32] {
        self.identity
    }
}

fn owned(tx: &Transaction<'_>, request: ReportReadRequest) -> Result<CharacterStateSnapshot> {
    owned_with_epoch(tx, request).map(|(profile, _)| profile)
}
fn owned_with_epoch(
    tx: &Transaction<'_>,
    request: ReportReadRequest,
) -> Result<(CharacterStateSnapshot, u64)> {
    id(request.now_filetime)?;
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.expected_context_revision {
        return Err(Error::Conflict("world report selected context changed"));
    }
    let epoch = universe::new_universe_epoch(tx)?;
    Ok((profile, epoch))
}
fn row_bound(max_rows: usize) -> Result<i64> {
    if !(1..=MAX_REPORT_ROWS).contains(&max_rows) {
        return Err(Error::Invalid("world report row bound"));
    }
    Ok(max_rows as i64)
}
fn source(tx: &Transaction<'_>, expected: ReportSource) -> Result<()> {
    if expected.manifest_sha256 == [0; 32] {
        return Err(Error::Invalid("missing world report source digest"));
    }
    let manifest = expected
        .manifest_sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let matches:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_publication p JOIN static_generation g ON g.singleton=p.singleton AND g.generation=p.generation WHERE p.singleton=1 AND p.generation=?1 AND p.manifest_sha256=?2)")?.query_row(params![id(expected.generation)?,manifest],|r|r.get(0))?;
    if !matches {
        return Err(Error::Conflict("world report source publication changed"));
    }
    Ok(())
}
fn registered_table(tx: &Transaction<'_>, source_id: u64) -> Result<String> {
    let name = format!("cache_{source_id}");
    let table: Option<(String, i64)> = tx
        .prepare_cached("SELECT table_name,row_count FROM static_table_registry WHERE source_name=?1")?.query_row([&name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (table, rows) = table.ok_or(Error::NotFound)?;
    if !crate::static_import::valid_table(&name) || table != format!("static_{name}") || rows <= 0 {
        return Err(Error::Integrity(
            "invalid world report static registry".into(),
        ));
    }
    crate::static_import::quote(&table)
}
fn system(tx: &Transaction<'_>, system_id: u32) -> Result<()> {
    let table = registered_table(tx, 1_400_011)?;
    let present: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE solarSystemID=?1)"),
        [system_id],
        |r| r.get(0),
    )?;
    if !present {
        return Err(Error::NotFound);
    }
    Ok(())
}
fn claimable_system(tx: &Transaction<'_>, system_id: u32) -> Result<()> {
    let systems = registered_table(tx, 1_400_011)?;
    let constellations = registered_table(tx, 1_400_010)?;
    let regions = registered_table(tx, 1_400_009)?;
    let row:Option<(Option<f64>,u32,u32,Option<u32>)>=tx.query_row(&format!("SELECT security,constellationID,regionID,factionID FROM {systems} WHERE solarSystemID=?1"),[system_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (security, constellation, region, system_faction) = row.ok_or(Error::NotFound)?;
    let security = security
        .filter(|v| v.is_finite() && (-1.0..=1.0).contains(v))
        .ok_or(Error::Integrity(
            "unknown system security for sovereignty".into(),
        ))?;
    if security > 0.0
        || (31_000_000..31_999_999).contains(&system_id)
        || (11_000_000..11_999_999).contains(&region)
    {
        return Err(Error::Invalid(
            "sovereignty requires ordinary-space zero security",
        ));
    }
    let parent: Option<(u32, Option<u32>)> = tx
        .query_row(
            &format!("SELECT regionID,factionID FROM {constellations} WHERE constellationID=?1"),
            [constellation],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (parent_region, constellation_faction) = parent.ok_or(Error::NotFound)?;
    if parent_region != region {
        return Err(Error::Integrity(
            "sovereignty system ancestry differs".into(),
        ));
    }
    let region_faction: Option<Option<u32>> = tx
        .query_row(
            &format!("SELECT factionID FROM {regions} WHERE regionID=?1"),
            [region],
            |r| r.get(0),
        )
        .optional()?;
    let region_faction = region_faction.ok_or(Error::NotFound)?;
    // Regional influence is not by itself proof of NPC sovereign ownership.
    // This write policy supports only the fully evidenced faction-free subset;
    // other nullsec ancestry is UNKNOWN here, never silently deemed claimable.
    if system_faction.is_some() || constellation_faction.is_some() || region_faction.is_some() {
        return Err(Error::Conflict(
            "nullsec claimability is not established by this policy",
        ));
    }
    Ok(())
}
fn begin_operation(
    tx: &Transaction<'_>,
    operation: [u8; 16],
    kind: &str,
    payload: [u8; 32],
    revision: u64,
) -> Result<Option<AppliedReportEvent>> {
    if operation == [0; 16] {
        return Err(Error::Invalid("zero world report operation identity"));
    }
    let prior:Option<(String,Vec<u8>,i64)>=tx.prepare_cached("SELECT kind,payload_sha256,applied_revision FROM world_report_operations WHERE operation_id=?1")?.query_row([operation.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if let Some((old_kind, old_payload, old_revision)) = prior {
        if old_kind != kind || old_payload.as_slice() != payload || old_revision <= 0 {
            return Err(Error::Conflict("world report operation identity reused"));
        }
        return Ok(Some(AppliedReportEvent {
            revision: old_revision as u64,
            replayed: true,
        }));
    }
    tx.prepare_cached("INSERT INTO world_report_operations VALUES(?1,?2,?3,?4)")?.execute(params![
            operation.as_slice(),
            kind,
            payload.as_slice(),
            id(revision)?
        ],
    )?;
    Ok(None)
}
fn digest_header(kind: &[u8], source: ReportSource) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"crucysian-world-report-v1\0");
    hash.update(kind);
    hash.update(source.generation.to_le_bytes());
    hash.update(source.manifest_sha256);
    hash
}
fn owner_digest(hash: &mut Sha256, owner: Option<u32>) {
    hash.update([u8::from(owner.is_some())]);
    hash.update(owner.unwrap_or(0).to_le_bytes());
}
