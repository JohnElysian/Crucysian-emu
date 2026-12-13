use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;

const FACTS_SHA256: &str = "7b521af0f83336702d2aefb99c0ee45f5a10d45528f2dcf5e63efe48704224ee";
const SEED_VERSION: i64 = 1;
pub const SEED_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS market_seed_state (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        static_digest TEXT NOT NULL,
        profile TEXT NOT NULL,
        seed_version INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS market_region_revision (
        region_id INTEGER PRIMARY KEY,
        revision INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS market_book_revision (
        region_id INTEGER NOT NULL,
        type_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        PRIMARY KEY(region_id,type_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS market_seed_stock_depleted ON seed_stock(region_id,type_id)
        WHERE quantity < initial_quantity;
    CREATE INDEX IF NOT EXISTS market_seed_buy_depleted ON seed_buy_orders(region_id,type_id)
        WHERE quantity < initial_quantity;";

#[derive(Deserialize)]
pub struct MarketFacts {
    pub build: u32,
    pub groups: Vec<MarketGroup>,
    pub station_operations: Vec<u32>,
    pub npc_trades: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Deserialize)]
pub struct MarketGroup(
    pub u32,
    pub Option<u32>,
    pub u32,
    pub u32,
    pub Option<u32>,
    pub bool,
);

impl MarketFacts {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).context("Open Setup.bat to prepare your market catalog")?;
        ensure!(
            base16ct::lower::encode_string(&Sha256::digest(&bytes)) == FACTS_SHA256,
            "Market catalog differs from the reviewed Crucible data"
        );
        let facts: Self = serde_json::from_slice(&bytes)?;
        ensure!(facts.build == 360229, "Market catalog is for a different client build");
        Ok(facts)
    }
}

pub fn seed_is_current(db: &Connection, profile: &str) -> Result<bool> {
    let initialized = db.query_row(
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='market_seed_state'",
        [], |_| Ok(()),
    ).optional()?.is_some();
    if !initialized {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM market_seed_state m JOIN static_publication p USING(singleton)
         WHERE m.static_digest=p.sqlite_sha256 AND m.profile=?1 AND m.seed_version=?2)",
        (profile, SEED_VERSION), |row| row.get(0),
    )?)
}

pub fn record_seed(db: &Connection, profile: &str) -> Result<()> {
    ensure!(db.execute(
        "INSERT INTO market_seed_state(singleton,static_digest,profile,seed_version)
         SELECT singleton,sqlite_sha256,?1,?2 FROM static_publication WHERE singleton=1
         ON CONFLICT(singleton) DO UPDATE SET static_digest=excluded.static_digest,
            profile=excluded.profile,seed_version=excluded.seed_version",
        (profile, SEED_VERSION),
    )? == 1, "The universe has no published static catalog");
    Ok(())
}

/// Restore finite NPC quantities when switching to replenishing operation.
/// The partial indexes keep an ordinary start independent of the seed size.
pub fn restore_quantities(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let books: Vec<(u32,u32)> = tx.prepare(
        "SELECT region_id,type_id FROM seed_stock WHERE quantity < initial_quantity
         UNION SELECT region_id,type_id FROM seed_buy_orders WHERE quantity < initial_quantity",
    )?.query_map([], |r| Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    if books.is_empty() { return Ok(()); }
    tx.execute("UPDATE seed_stock SET quantity=initial_quantity WHERE quantity < initial_quantity", [])?;
    tx.execute("UPDATE seed_buy_orders SET quantity=initial_quantity WHERE quantity < initial_quantity", [])?;
    tx.execute("UPDATE market_runtime_stats SET value=(SELECT value FROM market_runtime_stats WHERE key=?1) WHERE key=?2",
        (crate::STAT_SEED_BUY_ORDERS_TOTAL,crate::STAT_SEED_BUY_ORDERS_OPEN))?;
    let now = crate::now_rfc3339();
    for (region,type_id) in books { crate::rebuild_crucible_book(&tx,region,type_id,&now)?; }
    tx.commit()?;
    Ok(())
}
