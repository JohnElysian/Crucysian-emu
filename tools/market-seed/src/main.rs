//! Continuum Market Seeder V1 on the Crucible static publication.
//! Seed stock, demand and regional summaries retain V1's SQL and price model.
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use crucysian_tools::{Config, MarketSeed};
use market_common::{
    crucible::{MarketFacts, SEED_SCHEMA, record_seed, seed_is_current}, *,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::json;
use std::{path::{Path, PathBuf}, time::Duration};

const BULK_STATIONS: usize = 24;
const SELL_QUANTITY: u32 = 5_000;
const BUY_QUANTITY: u32 = 500;
const MARKUP: f64 = 8.0;
const DISCOUNT: f64 = 8.0;
const STATION_JITTER: f64 = 1.5;
const REGION_JITTER: f64 = 2.0;
const FALLBACK_PRICE: f64 = 10_000.0;
const FALLBACK_MODULUS: u32 = 250;
const FALLBACK_STEP: f64 = 250.0;
const CURRENCY_SCALE: f64 = 10_000.0;

#[derive(Parser)]
#[command(about = "Prepare the Crucysian market")]
struct Args {
    #[arg(long, default_value = "config/default.toml")]
    config: PathBuf,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    Seed {
        #[arg(long)]
        progress: bool,
    },
    Check,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let config = Config::load(args.config)?;
    let profile = config.market.seed;
    let path = Path::new(&config.runtime.database);
    let flags = match args.action {
        Action::Check => OpenFlags::SQLITE_OPEN_READ_ONLY,
        Action::Seed { .. } => OpenFlags::SQLITE_OPEN_READ_WRITE,
    };
    let mut db = Connection::open_with_flags(path, flags).context("Open Setup.bat to build your universe")?;
    db.busy_timeout(Duration::from_secs(15))?;
    match args.action {
        Action::Check => {
            let current = seed_is_current(&db, profile.as_str())?;
            println!("{}", json!({"ready": current, "seed": profile.as_str()}));
        }
        Action::Seed { progress } => {
            let catalog = config.catalogs.market.as_deref().context("The market catalog path is missing")?;
            let facts = MarketFacts::load(Path::new(catalog))?;
            seed(&mut db, path, profile, &facts, progress)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_preserve_orders_and_only_replenish_when_requested() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE static_publication(singleton INTEGER PRIMARY KEY,sqlite_sha256 TEXT);
             INSERT INTO static_publication VALUES(1,'fixture');
             CREATE TABLE static_cache_1400009(regionID INTEGER,regionName TEXT);
             INSERT INTO static_cache_1400009 VALUES(1,'Region');
             CREATE TABLE static_cache_1400010(constellationID INTEGER,regionID INTEGER);
             INSERT INTO static_cache_1400010 VALUES(2,1);
             CREATE TABLE static_cache_1400011(solarSystemID INTEGER,constellationID INTEGER,solarSystemName TEXT,security REAL);
             INSERT INTO static_cache_1400011 VALUES(3,2,'System',0.9);
             CREATE TABLE static_npcStations(stationID INTEGER,solarSystemID INTEGER,operationID INTEGER,ownerID INTEGER,isConquerable INTEGER);
             INSERT INTO static_npcStations VALUES(60000001,3,1,1000010,0),(60000002,3,1,1000020,0),(60000003,3,2,1000010,0);
             CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER,groupName TEXT);
             INSERT INTO static_cache_600002 VALUES(4,8,'Charges');
             CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER,marketGroupID INTEGER,typeName TEXT,basePrice INTEGER,volume REAL,portionSize INTEGER,published INTEGER);
             INSERT INTO static_cache_600004 VALUES(5,4,8,'Charge',200000,1.0,1,1),
              (6,4,8,'Market item',300000,1.0,1,1),(7,4,8,'Unpublished',300000,1.0,1,0);",
        )?;
        let facts = MarketFacts { build: 360229,groups: Vec::new(),station_operations: vec![1],npc_trades: vec![(1000010,5)] };
        let database = Path::new(":memory:");
        seed(&mut db,database,MarketSeed::Npc,&facts,false)?;
        let count = |db: &Connection| -> rusqlite::Result<_> {
            db.query_row("SELECT count(*),(SELECT count(*) FROM seed_buy_orders) FROM seed_stock",[],|r|
                Ok((r.get::<_,u64>(0)?,r.get::<_,u64>(1)?)))
        };
        assert_eq!(count(&db)?, (1,1));
        db.execute("UPDATE seed_stock SET quantity=0",[])?;
        seed(&mut db,database,MarketSeed::Npc,&facts,false)?;
        assert_eq!(db.query_row("SELECT quantity FROM seed_stock",[],|r|r.get::<_,u32>(0))?,0);
        market_common::crucible::restore_quantities(&mut db)?;
        assert_eq!(db.query_row("SELECT quantity FROM seed_stock",[],|r|r.get::<_,u32>(0))?,SELL_QUANTITY);
        db.execute_batch(
            "INSERT INTO market_orders(owner_id,station_id,solar_system_id,constellation_id,region_id,type_id,
             price,vol_entered,vol_remaining,bid,issued_at,updated_at)
             VALUES(90000000,60000001,3,2,1,5,4.50,10,10,0,'date','date');",
        )?;
        seed(&mut db,database,MarketSeed::EveryItem,&facts,false)?;
        assert_eq!(count(&db)?, (4,4));
        assert_eq!(db.query_row("SELECT owner_id FROM market_orders",[],|r|r.get::<_,u64>(0))?,90000000);
        Ok(())
    }
}

fn seed(db: &mut Connection, path: &Path, profile: MarketSeed, facts: &MarketFacts, progress: bool) -> Result<()> {
    // Use the game database's journal settings and preserve player orders and history.
    // A failed or interrupted run rolls back the whole seed, including its profile.
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA cache_size=-131072; PRAGMA temp_store=FILE;")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if seed_is_current(&tx, profile.as_str())? {
        println!("{}", json!({"type":"result","ready":true,"seed":profile.as_str(),"existing":true}));
        return Ok(());
    }
    tx.execute_batch(SCHEMA_SQL)?;
    tx.execute_batch(SEED_SCHEMA)?;
    tx.execute_batch(
        "DELETE FROM seed_stock;
         DELETE FROM seed_buy_orders;
         DELETE FROM region_summaries;
         DELETE FROM system_seed_summaries;
         DELETE FROM market_types;
         DELETE FROM stations;
         DELETE FROM solar_systems;
         DELETE FROM regions;
         CREATE TEMP TABLE market_station_operations(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE market_corp_trades(
            corporation_id INTEGER NOT NULL, type_id INTEGER NOT NULL,
            PRIMARY KEY(corporation_id,type_id)
         ) WITHOUT ROWID;",
    )?;
    {
        let mut station_rule = tx.prepare("INSERT INTO market_station_operations VALUES(?1)")?;
        for operation in &facts.station_operations {
            station_rule.execute([operation])?;
        }
        let mut corp_trade = tx.prepare("INSERT INTO market_corp_trades VALUES(?1,?2)")?;
        for trade in &facts.npc_trades {
            corp_trade.execute(*trade)?;
        }
    }
    tx.execute_batch(
        "INSERT INTO regions SELECT regionID,coalesce(regionName,CAST(regionID AS TEXT))
           FROM static_cache_1400009;
         INSERT INTO solar_systems
           SELECT s.solarSystemID,c.regionID,c.constellationID,
                  coalesce(s.solarSystemName,CAST(s.solarSystemID AS TEXT)),coalesce(s.security,0)
           FROM static_cache_1400011 s JOIN static_cache_1400010 c USING(constellationID);
         INSERT INTO stations
           SELECT n.stationID,s.solar_system_id,s.constellation_id,s.region_id,
                  s.solar_system_name,s.security
           FROM static_npcStations n JOIN market_station_operations o ON o.id=n.operationID
           JOIN solar_systems s ON s.solar_system_id=n.solarSystemID WHERE n.isConquerable=0;",
    )?;
    tx.execute(
        "INSERT INTO market_types
           SELECT t.typeID,t.groupID,g.categoryID,t.marketGroupID,
                  coalesce(t.typeName,CAST(t.typeID AS TEXT)),coalesce(g.groupName,''),
                  t.basePrice / ?1 / MAX(1,coalesce(t.portionSize,1)),t.volume,
                  MAX(1,coalesce(t.portionSize,1)),1
           FROM static_cache_600004 t JOIN static_cache_600002 g USING(groupID)
           WHERE t.published=1 AND t.marketGroupID>0;", [CURRENCY_SCALE],
    )?;

    let stations: Vec<u64> = tx.prepare("SELECT station_id FROM stations ORDER BY station_id")?
        .query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    let (regions, systems, types): (u32, u32, u32) = tx.query_row(
        "SELECT (SELECT count(*) FROM regions), (SELECT count(*) FROM solar_systems),
                (SELECT count(*) FROM market_types)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    ensure!(!stations.is_empty() && types > 0, "No market stations or published market types");
    let regional_ids: Vec<u32> = tx.prepare("SELECT DISTINCT region_id FROM stations ORDER BY region_id")?
        .query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    let batches = stations.chunks(BULK_STATIONS);
    let total = batches.len() * 2 + regional_ids.len() + 2;
    let mut completed = 1;
    let report = |completed, label| {
        if progress {
            println!("{}", json!({"type":"progress","stage":"market","label":label,"completed":completed,"total":total}));
        }
    };
    report(completed, "Market stations and types loaded");

    tx.execute_batch(SEED_PRICING_CREATE_SQL)?;
    tx.execute(SEED_PRICING_INSERT_SQL, (FALLBACK_PRICE, FALLBACK_MODULUS, FALLBACK_STEP))?;
    // The period CCP table lists what each NPC corporation traded. Its rows
    // have no side, price or volume. Apply V1 prices and finite supply/demand
    // to each matching market station owned by that corporation.
    let restrict = "JOIN static_npcStations npc ON npc.stationID=s.station_id
                    JOIN market_corp_trades trades ON trades.corporation_id=npc.ownerID
                    JOIN seed_pricing_types AS t ON t.type_id=trades.type_id";
    let stock_sql;
    let buy_sql;
    let (stock, buy) = match profile {
        MarketSeed::EveryItem => (SEED_STOCK_INSERT_SQL, SEED_BUY_INSERT_SQL),
        MarketSeed::Npc => {
            stock_sql = SEED_STOCK_INSERT_SQL.replace("CROSS JOIN seed_pricing_types AS t", restrict);
            buy_sql = SEED_BUY_INSERT_SQL.replace("CROSS JOIN seed_pricing_types AS t", restrict);
            (stock_sql.as_str(), buy_sql.as_str())
        }
    };
    let when = now_rfc3339();
    let mut sell_rows = 0u64;
    let mut buy_rows = 0u64;
    for (sql, spread, quantity, rows, label) in [
        (stock, MARKUP, SELL_QUANTITY, &mut sell_rows, "Seeding sell orders"),
        (buy, DISCOUNT, BUY_QUANTITY, &mut buy_rows, "Seeding buy orders"),
    ] {
        let mut insert = tx.prepare(sql)?;
        for chunk in batches.clone() {
            let (first, last) = (chunk[0], chunk[chunk.len() - 1]);
            *rows += insert.execute(params![
                spread, STATION_JITTER, REGION_JITTER, quantity, &when, first, last, DEFAULT_PRICE_FLOOR,
            ])? as u64;
            completed += 1;
            report(completed, label);
        }
    }
    if profile == MarketSeed::EveryItem {
        let expected = stations.len() as u64 * u64::from(types);
        ensure!(sell_rows == expected && buy_rows == expected, "Every-item market seed is incomplete");
    } else {
        ensure!(sell_rows > 0 && sell_rows == buy_rows, "NPC market seed is incomplete");
    }

    // Keep the V1 regional rollup, doing one measured region at a time.
    for region in &regional_ids {
        market_common::rebuild_crucible_region(&tx, *region, &when)?;
        completed += 1;
        report(completed, "Preparing regional market quotes");
    }
    let manifest = MarketManifest {
        schema_version: MARKET_SCHEMA_VERSION,
        generated_at: when.clone(),
        static_data_dir: String::new(),
        database_path: path.to_string_lossy().into_owned(),
        source_kind: "crucible_market_seed_v1".into(),
        source_url: String::new(),
        source_etag: String::new(),
        source_last_modified: String::new(),
        snapshot_min_http_last_modified: String::new(),
        snapshot_max_http_last_modified: String::new(),
        snapshot_station_order_count: 0,
        snapshot_structure_order_count: 0,
        snapshot_skipped_order_count: 0,
        selection_mode: profile.as_str().into(),
        selection_label: match profile {
            MarketSeed::Npc => "NPC corporation seed",
            MarketSeed::EveryItem => "Every-item seed",
        }.into(),
        selected_solar_system_ids: Vec::new(),
        selected_solar_system_names: Vec::new(),
        region_count: regions,
        solar_system_count: systems,
        station_count: u32::try_from(stations.len())?,
        market_type_count: types,
        seed_row_count: sell_rows,
        default_quantity_per_station_type: SELL_QUANTITY,
        seed_buy_orders_enabled: true,
        history_days_seeded: 0,
        seed_markup_percent: MARKUP,
        station_jitter_percent: STATION_JITTER,
        region_jitter_percent: REGION_JITTER,
    };
    tx.execute("INSERT OR REPLACE INTO manifest VALUES(?1,?2)", (MANIFEST_KEY, serde_json::to_string(&manifest)?))?;
    tx.execute(
        "INSERT OR REPLACE INTO market_runtime_stats VALUES(?1,?3,?4),(?2,?3,?4)",
        (STAT_SEED_BUY_ORDERS_TOTAL, STAT_SEED_BUY_ORDERS_OPEN, buy_rows, &when),
    )?;
    record_seed(&tx, profile.as_str())?;
    tx.execute_batch(
        "DROP TABLE temp.seed_pricing_types;
         DROP TABLE temp.market_station_operations;
         DROP TABLE temp.market_corp_trades;",
    )?;
    tx.commit()?;
    report(total, "Market ready");
    println!("{}", json!({"type":"result","ready":true,"seed":profile.as_str(),
        "stations":stations.len(),"stocks":sell_rows,"buys":buy_rows}));
    Ok(())
}
