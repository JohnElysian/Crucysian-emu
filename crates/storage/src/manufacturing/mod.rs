//! Personal station production. The job, ownership of the installed print,
//! each input consumed, the fee and the eventual output live in the same
//! universe transaction. Persistent dates are wall-clock FILETIMEs.
mod catalog;
mod quote;
#[cfg(test)]
mod tests;
mod write;
pub use catalog::*;
pub use quote::*;

use crate::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    item_moves::MoveReceipt,
    skills::{self, SkillRequest},
};
use crucysian_domain::skills::SkillRules;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;
pub const DELIVERED: i64 = 1;
pub const CANCELLED: i64 = 2;
const MAX_MATERIAL_STACKS: usize = 1024;

#[derive(Clone, Copy, Debug)]
pub struct Actor {
    pub account: u64,
    pub character: u64,
    pub revision: u64,
    pub now: u64,
    pub sim: i64,
}
#[derive(Clone, Copy, Debug)]
pub struct Install {
    pub station: i64,
    pub line: i64,
    pub blueprint: i64,
    pub runs: i64,
    pub latest_start: i64,
}
#[derive(Clone, Copy, Debug)]
pub struct Job {
    pub id: i64,
    pub character: i64,
    pub station: i64,
    pub line: i64,
    pub blueprint: i64,
    pub blueprint_type: i64,
    pub product: i64,
    pub runs: i64,
    pub units: i64,
    pub cost_minor: i64,
    pub installed: i64,
    pub starts: i64,
    pub ends: i64,
    pub status: i64,
    pub completed: Option<i64>,
    pub output: Option<i64>,
}
#[derive(Default)]
pub struct Change {
    pub job: i64,
    pub balance: Option<i64>,
    pub moves: MoveReceipt,
}
const JOB_SELECT:&str="SELECT job_id,character_id,station_id,line_id,blueprint_id,blueprint_type,
  product_type,runs,quantity,cost_minor,installed_at,starts_at,ends_at,status,completed_at,output_item FROM manufacturing_jobs";
fn job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: r.get(0)?,
        character: r.get(1)?,
        station: r.get(2)?,
        line: r.get(3)?,
        blueprint: r.get(4)?,
        blueprint_type: r.get(5)?,
        product: r.get(6)?,
        runs: r.get(7)?,
        units: r.get(8)?,
        cost_minor: r.get(9)?,
        installed: r.get(10)?,
        starts: r.get(11)?,
        ends: r.get(12)?,
        status: r.get(13)?,
        completed: r.get(14)?,
        output: r.get(15)?,
    })
}
const BP_SELECT: &str = "SELECT i.id,i.type_id,i.location_id,i.quantity,m.encoded_singleton,
    COALESCE(b.material_level,0),COALESCE(b.productivity_level,0),
    COALESCE(b.licensed_runs,CASE WHEN m.encoded_singleton=2 THEN 0 ELSE -1 END)
    FROM items i JOIN item_metadata m ON m.item_id=i.id
    LEFT JOIN manufacturing_blueprints b ON b.item_id=i.id
    WHERE i.owner_id=?1";
fn print_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Blueprint> {
    Ok(Blueprint {
        item: r.get(0)?,
        ty: r.get(1)?,
        station: r.get(2)?,
        quantity: r.get(3)?,
        singleton: r.get(4)?,
        material_level: r.get(5)?,
        productivity_level: r.get(6)?,
        remaining: r.get(7)?,
    })
}
fn blueprint(db: &Connection, owner: i64, item: i64) -> Result<Blueprint> {
    let mut q = db.prepare_cached(&format!(
        "{BP_SELECT} AND m.flag_id=4 AND i.id=?2 AND NOT EXISTS(SELECT 1 FROM items WHERE location_id=i.id)"
    ))?;
    q.query_row((owner, item), print_row)
        .optional()?
        .ok_or(Error::NotFound)
}

fn profile(tx: &Transaction<'_>, actor: Actor) -> Result<CharacterStateSnapshot> {
    let p = characters::snapshot_in_transaction(tx, id(actor.account)?, id(actor.character)?)?;
    if p.context_revision != actor.revision || p.delete_prepare_time.is_some_and(|t| t > 0) {
        return Err(Error::Conflict("Your character or location changed."));
    }
    Ok(p)
}
fn docked(tx: &Transaction<'_>, actor: Actor, station: i64) -> Result<CharacterStateSnapshot> {
    let p = profile(tx, actor)?;
    if p.station_id != Some(station as u64) || station <= 0 {
        return Err(Error::Invalid("Dock at this factory to manage the job."));
    }
    crate::reprocessing::require_no_incomplete_reprocessing(tx, id(actor.character)?)?;
    Ok(p)
}
impl Actor {
    fn request(self) -> SkillRequest {
        SkillRequest {
            account_id: self.account,
            character_id: self.character,
            now_filetime: self.now,
            at_sim_time: self.sim,
            expected_context_revision: Some(self.revision),
        }
    }
}
fn levels(snapshot: skills::SkillSnapshot) -> Levels {
    Levels(
        snapshot
            .skills
            .into_iter()
            .map(|s| (i64::from(s.type_id), i64::from(s.level)))
            .collect(),
    )
}

/// Early builds could assemble an output without giving it a hull condition.
/// Recover only a single, empty hull still in its original owner's factory
/// hangar. Existing damage, charge receipts and all other ships stay untouched.
fn recover_assembled_outputs(tx: &Transaction<'_>) -> Result<usize> {
    if tx.execute(
        "INSERT INTO manufacturing_upgrades(name) VALUES('assembled hulls')
         ON CONFLICT(name) DO NOTHING",
        [],
    )? == 0
    {
        return Ok(0);
    }
    Ok(tx.execute(
        "INSERT INTO docked_ship_initializations
         SELECT i.id,j.character_id,1,NULL,1,1,1,0.0,0.0,0,0
         FROM manufacturing_jobs j
         JOIN items i ON i.id=j.output_item AND i.type_id=j.product_type
              AND i.owner_id=j.character_id AND i.location_id=j.station_id
         JOIN item_metadata m ON m.item_id=i.id
         JOIN static_cache_600004 t ON t.typeID=i.type_id
         JOIN static_cache_600002 g ON g.groupID=t.groupID
         WHERE j.status=?1 AND j.quantity=1 AND i.quantity=1 AND g.categoryID=6
           AND m.flag_id=4 AND m.encoded_singleton=1
           AND NOT EXISTS(SELECT 1 FROM docked_ship_initializations d WHERE d.ship_id=i.id)
           AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.active_ship_id=i.id)
           AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)
           AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)",
        [DELIVERED],
    )?)
}

/// A market fill creates a new stack ID, so the original factory receipt
/// cannot identify every affected ship. Use the assembled ship and owner
/// instead. This also covers ships already in use or parked away from port.
fn recover_assembled_names(tx: &Transaction<'_>) -> Result<usize> {
    if tx.execute(
        "INSERT INTO manufacturing_upgrades(name) VALUES('assembled ship names')
         ON CONFLICT(name) DO NOTHING",
        [],
    )? == 0
    {
        return Ok(0);
    }
    Ok(tx.execute(
        "INSERT INTO item_custom_names(item_id,custom_name)
         SELECT i.id,NULL FROM docked_ship_initializations d
         JOIN items i ON i.id=d.ship_id AND i.owner_id=d.character_id
         JOIN character_profiles p ON p.character_id=d.character_id
         JOIN item_metadata m ON m.item_id=i.id
         JOIN static_cache_600004 t ON t.typeID=i.type_id
         JOIN static_cache_600002 g ON g.groupID=t.groupID
         WHERE d.source_kind=1 AND p.ship_item_id<>i.id AND i.quantity=1
           AND m.encoded_singleton=1 AND g.categoryID=6
           AND NOT EXISTS(SELECT 1 FROM item_custom_names n WHERE n.item_id=i.id)
           AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)
           AND NOT EXISTS(SELECT 1 FROM item_destructions x WHERE x.item_id=i.id)",
        [],
    )?)
}

impl Storage {
    /// Installed once when the station service opens. These are additional
    /// feature tables, independent of whether the optional market is enabled.
    pub fn prepare_manufacturing(&self) -> Result<Arc<Catalog>> {
        let catalog = self.read(|db| Catalog::load(db))?;
        self.call(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("schema.sql"))?;
            let recovered = recover_assembled_outputs(&tx)?;
            let names = recover_assembled_names(&tx)?;
            tx.commit()?;
            if recovered != 0 {
                eprintln!("Restored condition records for {recovered} assembled factory hulls");
            }
            if names != 0 {
                eprintln!("Restored name records for {names} assembled ships");
            }
            Ok(())
        })?;
        Ok(Arc::new(catalog))
    }
    pub fn industrial_skills(&self, actor: Actor, rules: Arc<SkillRules>) -> Result<Levels> {
        self.skills_snapshot(actor.request(), rules).map(levels)
    }
    pub fn industrial_print(&self, actor: Actor, item: i64) -> Result<Blueprint> {
        self.read(|db| {
            let tx = db.transaction()?;
            profile(&tx, actor)?;
            // Show Info is also available on the owner's copy in cargo
            // and on a print in the custody of an active production line.
            tx.prepare_cached(&format!(
                "{BP_SELECT} AND i.id=?2 AND m.flag_id IN (4,5,100)"
            ))?
            .query_row((id(actor.character)?, item), print_row)
            .optional()?
            .ok_or(Error::NotFound)
        })
    }
    /// The global-inventory service is already bound to this character.
    /// Never accept an owner supplied by a caller as the authority.
    pub fn station_prints(
        &self,
        actor: Actor,
        station: Option<i64>,
        catalog: &Catalog,
    ) -> Result<Vec<Blueprint>> {
        self.read(|db| {
            let tx = db.transaction()?;
            profile(&tx, actor)?;
            let mut out = Vec::new();
            let mut q = tx.prepare_cached(&format!(
                "{BP_SELECT}
                AND m.flag_id=4 AND i.location_id BETWEEN 60000000 AND 60999999 AND (?2 IS NULL OR i.location_id=?2)
                AND i.type_id IN (SELECT blueprintTypeID FROM static_cache_1200001)
                ORDER BY i.location_id,i.id LIMIT 16385"
            ))?;
            for r in q.query_map(params![id(actor.character)?, station], print_row)? {
                let print = r?;
                if catalog.recipes.contains_key(&print.ty) {
                    out.push(print);
                }
            }
            if out.len() > 16384 {
                return Err(Error::Invalid("Too many blueprints in a single listing."));
            }
            Ok(out)
        })
    }
    pub fn manufacturing_jobs(&self, actor: Actor, completed: bool) -> Result<Vec<Job>> {
        self.read(|db| {
            let tx = db.transaction()?;
            profile(&tx, actor)?;
            let condition = if completed { "status<>0" } else { "status=0" };
            let mut q = tx.prepare_cached(&format!(
                "{JOB_SELECT} WHERE character_id=?1 AND {condition} ORDER BY job_id DESC LIMIT 1000"
            ))?;
            Ok(q.query_map([id(actor.character)?], job_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
    pub fn manufacturing_lines(&self, station: i64, now: i64) -> Result<Counts> {
        self.read(|db| {
            let mut q = db.prepare_cached(
                "SELECT line_id,max(ends_at) FROM manufacturing_jobs
                WHERE station_id=?1 AND ends_at>?2 GROUP BY line_id",
            )?;
            Ok(q.query_map((station, now), |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Counts>>()?)
        })
    }
    pub fn manufacturing_quote(
        &self,
        actor: Actor,
        install: Install,
        catalog: &Catalog,
        rules: Arc<SkillRules>,
    ) -> Result<Quote> {
        let trained = self.industrial_skills(actor, rules)?;
        self.read(|db| {
            let tx = db.transaction()?;
            docked(&tx, actor, install.station)?;
            let plan = write::prepare(&tx, actor, install, catalog, &trained)?;
            Ok(plan.quote)
        })
    }
}
