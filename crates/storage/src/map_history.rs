//! ReviewedLocalHistoryV1: local-world event history; never historical CCP activity.
//! Initialize only by the explicitly reviewed docked-new-world startup path.
use crate::{Error, Result, Storage, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;

const HOUR: u64 = crucysian_domain::clock::FILETIME_HOUR;
const MAX_BUCKET_ROWS: usize = 200_000;
const MAX_BOUNDARY_EVENTS: usize = 65_536;
const MAX_SYSTEMS: usize = 20_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HistorySource {
    pub generation: u64,
    pub manifest: [u8; 32],
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum HistoryEventKind {
    Jump = 1,
    PlayerShip = 2,
    NpcShip = 3,
    Pod = 4,
    MilitiaPlayerShip = 5,
    MilitiaNpcShip = 6,
}
#[derive(Clone, Copy, Debug)]
pub struct HistoryEvent {
    pub id: [u8; 16],
    pub source: HistorySource,
    pub system_id: u32,
    pub effective_filetime: u64,
    pub kind: HistoryEventKind,
}
#[derive(Clone, Debug)]
pub struct HistoryRow {
    pub system_id: u32,
    pub value1: i64,
    pub value2: i64,
    pub value3: i64,
}
#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    pub revision: u64,
    pub rows: Vec<HistoryRow>,
}

/// Schema only: this deliberately creates no world completeness marker.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE map_history_initialization(singleton INTEGER PRIMARY KEY CHECK(singleton=1), policy INTEGER NOT NULL CHECK(policy=1), epoch INTEGER NOT NULL CHECK(epoch>0), origin BLOB NOT NULL CHECK(length(origin)=32), generation INTEGER NOT NULL CHECK(generation>0), manifest BLOB NOT NULL CHECK(length(manifest)=32), revision INTEGER NOT NULL DEFAULT 0 CHECK(revision>=0));
      CREATE TABLE map_history_events(event_id BLOB PRIMARY KEY CHECK(length(event_id)=16), system_id INTEGER NOT NULL CHECK(system_id>0), effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0), kind INTEGER NOT NULL CHECK(kind BETWEEN 1 AND 6));
      CREATE INDEX map_history_events_time ON map_history_events(effective_filetime,system_id,kind);
      CREATE TABLE map_history_hourly(hour INTEGER NOT NULL CHECK(hour>=0), system_id INTEGER NOT NULL CHECK(system_id>0), kind INTEGER NOT NULL CHECK(kind BETWEEN 1 AND 6), amount INTEGER NOT NULL CHECK(typeof(amount)='integer' AND amount>0), PRIMARY KEY(hour,system_id,kind));
      CREATE TRIGGER map_history_init_immutable BEFORE UPDATE ON map_history_initialization WHEN NEW.singleton<>OLD.singleton OR NEW.policy<>OLD.policy OR NEW.epoch<>OLD.epoch OR NEW.origin<>OLD.origin OR NEW.generation<>OLD.generation OR NEW.manifest<>OLD.manifest OR NEW.revision<>OLD.revision+1 BEGIN SELECT RAISE(ABORT,'invalid map history initialization change'); END;
      CREATE TRIGGER map_history_init_no_delete BEFORE DELETE ON map_history_initialization BEGIN SELECT RAISE(ABORT,'map history origin immutable'); END;
      CREATE TRIGGER map_history_event_no_update BEFORE UPDATE ON map_history_events BEGIN SELECT RAISE(ABORT,'map history event immutable'); END;
      CREATE TRIGGER map_history_event_no_delete BEFORE DELETE ON map_history_events BEGIN SELECT RAISE(ABORT,'map history event immutable'); END;
    "#)?;
    Ok(())
}
fn publication(tx: &Transaction<'_>, source: HistorySource) -> Result<()> {
    if source.manifest == [0; 32] {
        return Err(Error::Invalid("map history source manifest"));
    }
    let manifest = source
        .manifest
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let valid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_publication p JOIN static_generation g ON g.singleton=p.singleton AND g.generation=p.generation WHERE p.singleton=1 AND p.generation=?1 AND p.manifest_sha256=?2)")?.query_row(params![id(source.generation)?,manifest], |r| r.get(0))?;
    if !valid {
        return Err(Error::Conflict("map history publication changed"));
    }
    Ok(())
}
pub(super) fn authority(tx: &Transaction<'_>, source: HistorySource) -> Result<(u64, u64)> {
    let epoch = universe::new_universe_epoch(tx)?;
    publication(tx, source)?;
    let origin: Vec<u8> = tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],
        |r| r.get(0),
    )?;
    let init: Option<(i64,Vec<u8>,i64,Vec<u8>,i64)> = tx.prepare_cached("SELECT epoch,origin,generation,manifest,revision FROM map_history_initialization WHERE singleton=1 AND policy=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let (stored_epoch, stored_origin, generation, manifest, revision) =
        init.ok_or(Error::NotFound)?;
    if stored_epoch != id(epoch)?
        || stored_origin != origin
        || generation != id(source.generation)?
        || manifest != source.manifest
        || revision < 0
    {
        return Err(Error::Integrity("map history provenance changed".into()));
    }
    Ok((epoch, revision as u64))
}
#[cfg_attr(not(test), expect(dead_code, reason = "used only by record_event"))]
fn known_system(tx: &Transaction<'_>, system: u32) -> Result<()> {
    let registry: Option<(String,i64)> = tx.prepare_cached("SELECT table_name,row_count FROM static_table_registry WHERE source_name='cache_1400011'")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if !registry
        .as_ref()
        .is_some_and(|(table, rows)| table == "static_cache_1400011" && *rows > 0)
    {
        return Err(Error::Integrity("map history system source missing".into()));
    }
    let present: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_1400011 WHERE solarSystemID=?1)")?.query_row([system],
        |r| r.get(0),
    )?;
    if !present {
        return Err(Error::NotFound);
    }
    Ok(())
}
impl Storage {
    /// Explicit reviewed startup action only. The caller attests that since the
    /// verified new-world origin no jump/combat authority has been enabled.
    /// Never call as a migration, missing-marker recovery, or RPC fallback.
    pub fn initialize_reviewed_docked_map_history(&self, source: HistorySource) -> Result<bool> {
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let epoch=universe::new_universe_epoch(&tx)?; publication(&tx,source)?;
            let existing: bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM map_history_initialization)")?.query_row([],|r|r.get(0))?;
            if existing { authority(&tx,source)?; tx.commit()?; return Ok(false); }
            let any: bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM map_history_events) OR EXISTS(SELECT 1 FROM map_history_hourly)")?.query_row([],|r|r.get(0))?;
            if any { return Err(Error::Integrity("uninitialized map history contains events".into())); }
            let origin: Vec<u8>=tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],|r|r.get(0))?;
            tx.prepare_cached("INSERT INTO map_history_initialization VALUES(1,1,?1,?2,?3,?4,0)")?.execute(params![id(epoch)?,origin,id(source.generation)?,source.manifest.as_slice()])?;
            tx.commit()?; Ok(true)
        })
    }
    pub fn map_history_snapshot(
        &self,
        source: HistorySource,
        kind: u8,
        hours: u8,
        now: u64,
    ) -> Result<HistorySnapshot> {
        if ![1, 3, 5].contains(&kind) || ![1, 24].contains(&hours) {
            return Err(Error::Invalid("unsupported map history window"));
        }
        id(now)?;
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let (epoch,revision)=authority(&tx,source)?;
            if now < epoch { return Err(Error::Conflict("map history time predates origin")); }
            let start=now.saturating_sub(u64::from(hours)*HOUR).max(epoch);
            let first=start/HOUR; let last=now/HOUR;
            let mut totals: BTreeMap<u32,[i64;6]>=BTreeMap::new();
            {
                let mut stmt=tx.prepare_cached("SELECT system_id,kind,amount FROM map_history_hourly WHERE hour>?1 AND hour<?2 ORDER BY hour,system_id,kind LIMIT ?3")?;
                let mut rows=stmt.query(params![id_or_zero(first)?,id_or_zero(last)?,(MAX_BUCKET_ROWS+1) as i64])?;
                let mut n=0;
                while let Some(row)=rows.next()? { n+=1; if n>MAX_BUCKET_ROWS {return Err(Error::Invalid("map history bucket budget exceeded"));} add(&mut totals,row.get(0)?,row.get(1)?,row.get(2)?)?; }
            }
            {
                let mut stmt=tx.prepare_cached("SELECT system_id,kind FROM map_history_events WHERE (effective_filetime>=?1 AND effective_filetime<?2) OR (effective_filetime>=?3 AND effective_filetime<=?4) LIMIT ?5")?;
                let first_end=if first==last { now.checked_add(1).ok_or(Error::Invalid("map history time overflow"))? } else { (first+1).checked_mul(HOUR).ok_or(Error::Invalid("map history time overflow"))? };
                let last_start=if first==last { now.checked_add(1).ok_or(Error::Invalid("map history time overflow"))? } else { last*HOUR };
                let mut rows=stmt.query(params![id(start)?,id(first_end)?,id(last_start)?,id(now)?,(MAX_BOUNDARY_EVENTS+1) as i64])?;
                let mut n=0;
                while let Some(row)=rows.next()? { n+=1; if n>MAX_BOUNDARY_EVENTS { return Err(Error::Invalid("map history boundary budget exceeded")); } add(&mut totals,row.get(0)?,row.get(1)?,1)?; }
            }
            let mut output=Vec::with_capacity(totals.len());
            for (system_id,v) in totals { let sum=|a:i64,b:i64|a.checked_add(b).ok_or(Error::Invalid("map history counter overflow"));
                let (value1,value2,value3)=match kind { 1=>(v[0],0,0), 3=>(sum(sum(v[1],v[2])?,sum(v[4],v[5])?)?,sum(v[2],v[5])?,v[3]), 5=>(sum(v[4],v[5])?,v[5],0), _=>unreachable!() };
                if value1!=0 || value2!=0 || value3!=0 { output.push(HistoryRow{system_id,value1,value2,value3}); }
            }
            tx.commit()?; Ok(HistorySnapshot{revision,rows:output})
        })
    }
}
fn id_or_zero(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| Error::Invalid("map history integer overflow"))
}
fn add(totals: &mut BTreeMap<u32, [i64; 6]>, system: u32, kind: u32, amount: i64) -> Result<()> {
    if system == 0 || !(1..=6).contains(&kind) || amount <= 0 {
        return Err(Error::Integrity("invalid map history aggregate".into()));
    }
    let entry = totals.entry(system).or_insert([0; 6]);
    let index =
        usize::try_from(kind - 1).map_err(|_| Error::Invalid("map history kind overflow"))?;
    entry[index] = entry[index]
        .checked_add(amount)
        .ok_or(Error::Invalid("map history count overflow"))?;
    if totals.len() > MAX_SYSTEMS {
        return Err(Error::Invalid("map history system budget exceeded"));
    }
    Ok(())
}
/// Called only inside the transaction that commits the actual gameplay event.
/// Stable event identity is globally unique across producers. No RPC exposes it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "space's jump and kill commits are its first callers")
)]
pub(crate) fn record_event(tx: &Transaction<'_>, event: HistoryEvent) -> Result<bool> {
    if event.id == [0; 16] || event.system_id == 0 {
        return Err(Error::Invalid("invalid map history event"));
    }
    let (epoch, _) = authority(tx, event.source)?;
    if event.effective_filetime < epoch {
        return Err(Error::Invalid("map history event predates origin"));
    }
    known_system(tx, event.system_id)?;
    let old: Option<(u32, i64, i64)> = tx
        .prepare_cached("SELECT system_id,effective_filetime,kind FROM map_history_events WHERE event_id=?1")?.query_row([event.id.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some(old) = old {
        if old
            != (
                event.system_id,
                id(event.effective_filetime)?,
                event.kind as i64,
            )
        {
            return Err(Error::Conflict("map history event replay differs"));
        }
        return Ok(false);
    }
    tx.prepare_cached("INSERT INTO map_history_events VALUES(?1,?2,?3,?4)")?.execute(params![
            event.id.as_slice(),
            event.system_id,
            id(event.effective_filetime)?,
            event.kind as i64
        ],
    )?;
    tx.prepare_cached("INSERT INTO map_history_hourly(hour,system_id,kind,amount) VALUES(?1,?2,?3,1) ON CONFLICT(hour,system_id,kind) DO UPDATE SET amount=amount+1")?.execute(params![id_or_zero(event.effective_filetime/HOUR)?,event.system_id,event.kind as i64])?;
    tx.prepare_cached("UPDATE map_history_initialization SET revision=revision+1 WHERE singleton=1")?.execute([],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::fixture;

    #[test]
    fn origin_window_buckets_and_replay_conserve_events() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.sqlite");
        let storage = fixture(&path)?;
        storage.call(|conn| { conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); CREATE TABLE static_cache_1400011(solarSystemID INTEGER); INSERT INTO static_cache_1400011 VALUES(30000142); INSERT INTO static_table_registry VALUES('cache_1400011','static_cache_1400011',1);")?; Ok(()) })?;
        let source = HistorySource {
            generation: 1,
            manifest: [0xab; 32],
        };
        assert!(
            storage
                .map_history_snapshot(source, 3, 24, 28 * HOUR)
                .is_err()
        );
        storage.initialize_new_universe(123)?;
        assert!(storage.initialize_reviewed_docked_map_history(source)?);
        let now = 28 * HOUR + 100;
        let make = |id, time, kind| HistoryEvent {
            id: [id; 16],
            source,
            system_id: 30000142,
            effective_filetime: time,
            kind,
        };
        let events = [
            make(1, 4 * HOUR + 99, HistoryEventKind::PlayerShip),
            make(2, 4 * HOUR + 100, HistoryEventKind::NpcShip),
            make(3, 5 * HOUR + 7, HistoryEventKind::MilitiaPlayerShip),
            make(4, now, HistoryEventKind::Pod),
            make(5, now + 1, HistoryEventKind::PlayerShip),
        ];
        storage.call(move |conn| {
            let tx = conn.transaction()?;
            for event in events {
                assert!(record_event(&tx, event)?);
            }
            assert!(!record_event(&tx, events[2])?);
            let mut changed = events[2];
            changed.kind = HistoryEventKind::NpcShip;
            assert!(record_event(&tx, changed).is_err());
            tx.commit()?;
            Ok(())
        })?;
        let current = storage.map_history_snapshot(source, 3, 24, now)?;
        assert_eq!(current.revision, 5);
        assert_eq!(current.rows.len(), 1);
        assert_eq!(
            (
                current.rows[0].value1,
                current.rows[0].value2,
                current.rows[0].value3
            ),
            (2, 1, 1)
        );
        let militia = storage.map_history_snapshot(source, 5, 24, now)?;
        assert_eq!((militia.rows[0].value1, militia.rows[0].value2), (1, 0));
        storage.shutdown()?;
        Ok(())
    }
}
