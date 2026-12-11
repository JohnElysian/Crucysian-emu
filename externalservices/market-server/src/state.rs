//! Read-only market service on Crucysian's SQLite authority. The seed and player
//! books share the prices, ordering and IDs from Continuum's local market.
use anyhow::{Context, Result};
use market_common::{
    HistoryResponse, HistoryRow, MANIFEST_KEY, MarketManifest, OrderBookResponse,
    OrderRow, OwnerOrderRow, SummaryRow, now_rfc3339, seed_buy_order_id, seed_sell_order_id,
};
use rusqlite::{Connection, OpenFlags, Transaction, OptionalExtension, params};
use std::{collections::HashMap, future::Future, path::Path, sync::{Arc, Mutex}, time::Duration};
use tokio::sync::Semaphore;

const READER_COUNT: usize = 12;
const CACHE_LIMIT: usize = 256;
const SEEDED_DURATION: u32 = 3650;
const STATION_RANGE: i32 = -1;
const REGION_RANGE: i32 = 32_767;

#[derive(Clone)]
pub struct MarketRuntime {
    readers: Arc<Mutex<Vec<Connection>>>,
    available: Arc<Semaphore>,
    books: Arc<Mutex<HashMap<(u32,u32),Arc<OrderBookResponse>>>>,
    summaries: Arc<Mutex<HashMap<Scope,Summary>>>,
    pub manifest: Arc<MarketManifest>,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope { Region(u32), System(u32), Station(u64) }

struct Summary {
    revision: u64,
    rows: Arc<Vec<SummaryRow>>,
}

impl MarketRuntime {
    pub async fn load(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut readers = Vec::with_capacity(READER_COUNT);
            for _ in 0..READER_COUNT {
                let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                db.busy_timeout(Duration::from_secs(3))?;
                db.set_prepared_statement_cache_capacity(48);
                readers.push(db);
            }
            let manifest: String = readers[0].query_row(
                "SELECT value FROM manifest WHERE key=?1", [MANIFEST_KEY], |r| r.get(0),
            )?;
            Ok(Self {
                readers: Arc::new(Mutex::new(readers)),
                available: Arc::new(Semaphore::new(READER_COUNT)),
                books: Arc::new(Mutex::new(HashMap::new())),
                summaries: Arc::new(Mutex::new(HashMap::new())),
                manifest: Arc::new(serde_json::from_str(&manifest)?),
            })
        }).await.context("Market database task failed")?
    }

    fn query<T, F>(&self, query: F) -> impl Future<Output = Result<T>> + Send
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        let available = Arc::clone(&self.available);
        let readers = Arc::clone(&self.readers);
        async move {
            let permit = available.acquire_owned().await?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut db = readers.lock().unwrap_or_else(|e|e.into_inner()).pop()
                    .context("No market reader after queue admission")?;
                let answer = db.transaction().map_err(anyhow::Error::from).and_then(|tx| query(&tx));
                readers.lock().unwrap_or_else(|e|e.into_inner()).push(db);
                answer
            }).await.context("Market database worker failed")?
        }
    }

    pub async fn get_order_book(&self, region: u32, type_id: u32) -> Result<Arc<OrderBookResponse>> {
        let cache = Arc::clone(&self.books);
        self.query(move |db| {
            let rev = db.prepare_cached("SELECT revision FROM market_book_revision WHERE region_id=?1 AND type_id=?2")?
                .query_row((region,type_id), |r| r.get::<_,u64>(0)).optional()?.unwrap_or(0);
            let key = (region,type_id);
            if let Some(book) = cache.lock().unwrap_or_else(|e|e.into_inner())
                .get(&key).filter(|book|book.book_revision==rev).cloned() {
                return Ok(book);
            }
            let book = Arc::new(OrderBookResponse {
                region_id: region, type_id, sells: side(db,region,type_id,false)?,
                buys: side(db,region,type_id,true)?, cached_at: now_rfc3339(), book_revision: rev,
            });
            let mut lock = cache.lock().unwrap_or_else(|e|e.into_inner());
            insert_bounded(&mut lock, key, Arc::clone(&book));
            Ok(book)
        }).await
    }

    pub async fn get_summary(&self, scope: Scope) -> Result<Arc<Vec<SummaryRow>>> {
        let cache = Arc::clone(&self.summaries);
        self.query(move |db| {
            let rev = match scope {
                Scope::Region(id) => db.prepare_cached("SELECT revision FROM market_region_revision WHERE region_id=?1")?
                    .query_row([id], |r| r.get(0)).optional()?,
                Scope::System(id) => db.prepare_cached(
                    "SELECT r.revision FROM market_region_revision r JOIN solar_systems s USING(region_id) WHERE s.solar_system_id=?1",
                )?.query_row([id], |r| r.get(0)).optional()?,
                Scope::Station(id) => db.prepare_cached(
                    "SELECT r.revision FROM market_region_revision r JOIN stations s USING(region_id) WHERE s.station_id=?1",
                )?.query_row([id], |r| r.get(0)).optional()?,
            }.unwrap_or(0);
            if let Some(summary) = cache.lock().unwrap_or_else(|e|e.into_inner())
                .get(&scope).filter(|summary| summary.revision == rev) {
                return Ok(Arc::clone(&summary.rows));
            }
            let rows = Arc::new(summary(db, scope)?);
            let mut lock = cache.lock().unwrap_or_else(|e|e.into_inner());
            insert_bounded(&mut lock, scope, Summary { revision: rev, rows: Arc::clone(&rows) });
            Ok(rows)
        }).await
    }

    pub async fn get_history(&self, type_id: u32) -> Result<HistoryResponse> {
        self.query(move |db| history(db, type_id)).await
    }

    pub async fn get_owner_orders(&self, owner: u64, is_corp: bool) -> Result<Vec<OwnerOrderRow>> {
        self.query(move |db| owner_orders(db, owner, is_corp)).await
    }
}

fn insert_bounded<K: Copy + Eq + std::hash::Hash,V>(entries: &mut HashMap<K,V>, key: K, value: V) {
    if entries.len() == CACHE_LIMIT && !entries.contains_key(&key)
        && let Some(victim) = entries.keys().copied().next()
    {
        entries.remove(&victim);
    }
    entries.insert(key,value);
}

fn side(db: &Connection, region: u32, type_id: u32, bid: bool) -> Result<Vec<OrderRow>> {
    let sql = if bid {
        "SELECT station_id,solar_system_id,constellation_id,price,quantity,initial_quantity,updated_at
         FROM seed_buy_orders WHERE region_id=?1 AND type_id=?2 AND quantity>0"
    } else {
        "SELECT station_id,solar_system_id,constellation_id,price,quantity,initial_quantity,updated_at
         FROM seed_stock WHERE region_id=?1 AND type_id=?2 AND quantity>0"
    };
    let mut seeds = db.prepare_cached(sql)?;
    let rows = seeds.query_map((region,type_id), |r| {
        let station_id = r.get(0)?;
        Ok(OrderRow {
            order_id: if bid { seed_buy_order_id(station_id,type_id) } else { seed_sell_order_id(station_id,type_id) },
            price: r.get(3)?, vol_remaining: r.get(4)?, type_id,
            range_value: if bid { STATION_RANGE } else { REGION_RANGE },
            vol_entered: r.get(5)?, min_volume: 1, bid, issued_at: r.get(6)?,
            duration_days: SEEDED_DURATION, station_id, region_id: region,
            solar_system_id: r.get(1)?, constellation_id: r.get(2)?, source: "seed".to_owned(),
        })
    })?;
    let mut orders = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut players = db.prepare_cached(
        "SELECT order_id,price,vol_remaining,vol_entered,min_volume,range_value,duration_days,
                station_id,solar_system_id,constellation_id,issued_at,source
         FROM market_orders WHERE region_id=?1 AND type_id=?2 AND state='open' AND bid=?3 AND vol_remaining>0",
    )?;
    let rows = players.query_map((region,type_id,bid), |r| Ok(OrderRow {
        order_id:r.get(0)?, price:r.get(1)?, vol_remaining:r.get(2)?, type_id, range_value:r.get(5)?,
        vol_entered:r.get(3)?, min_volume:r.get(4)?, bid, issued_at:r.get(10)?, duration_days:r.get(6)?,
        station_id:r.get(7)?, region_id:region, solar_system_id:r.get(8)?, constellation_id:r.get(9)?,
        source:r.get(11)?,
    }))?;
    for row in rows { orders.push(row?); }
    orders.sort_unstable_by(|a,b| {
        let price = if bid { b.price.total_cmp(&a.price) } else { a.price.total_cmp(&b.price) };
        price.then_with(|| a.issued_at.cmp(&b.issued_at))
            .then_with(|| a.station_id.cmp(&b.station_id)).then_with(|| a.order_id.cmp(&b.order_id))
    });
    Ok(orders)
}

fn summary(db: &Connection, scope: Scope) -> Result<Vec<SummaryRow>> {
    let (sql,id) = match scope {
        Scope::Region(id) => (
            "SELECT type_id,best_ask_price,total_ask_quantity,best_ask_station_id,
                    best_bid_price,total_bid_quantity,best_bid_station_id
             FROM region_summaries WHERE region_id=?1",
            u64::from(id),
        ),
        Scope::System(id) => (SYSTEM_SUMMARY.as_str(), u64::from(id)),
        Scope::Station(id) => (STATION_SUMMARY.as_str(),id),
    };
    let mut query = db.prepare_cached(sql)?;
    let rows = query.query_map([id], |r| Ok(SummaryRow {
        type_id:r.get(0)?, best_ask_price:r.get(1)?, total_ask_quantity:r.get(2)?, best_ask_station_id:r.get(3)?,
        best_bid_price:r.get(4)?, total_bid_quantity:r.get(5)?, best_bid_station_id:r.get(6)?,
    }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
static SYSTEM_SUMMARY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| scope_summary("solar_system_id"));
static STATION_SUMMARY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| scope_summary("station_id"));
fn scope_summary(column: &str) -> String {
    // The market browse asks only for sell quotes at these two scopes.
    format!("WITH available AS (
      SELECT type_id,station_id,price,quantity FROM seed_stock WHERE {column}=?1 AND quantity>0
      UNION ALL SELECT type_id,station_id,price,vol_remaining FROM market_orders
       WHERE {column}=?1 AND state='open' AND bid=0 AND vol_remaining>0
    ), ranked AS (
      SELECT type_id,price,station_id,sum(quantity) OVER (PARTITION BY type_id) AS total,
        row_number() OVER (PARTITION BY type_id ORDER BY price,station_id) AS priority FROM available
    ) SELECT type_id,price,total,station_id,NULL,0,NULL FROM ranked WHERE priority=1")
}

fn history(db: &Connection, type_id: u32) -> Result<HistoryResponse> {
    let mut query = db.prepare_cached(
        "SELECT day,low_price,high_price,avg_price,volume,order_count FROM price_history
         WHERE type_id=?1 ORDER BY day",
    )?;
    let rows = query.query_map([type_id], |r| Ok(HistoryRow {
        day:r.get(0)?, low_price:r.get(1)?, high_price:r.get(2)?, avg_price:r.get(3)?,
        volume:r.get(4)?, order_count:r.get(5)?,
    }))?;
    Ok(HistoryResponse { type_id, rows:rows.collect::<rusqlite::Result<_>>()? })
}
fn owner_orders(db: &Connection, owner_id: u64, is_corp: bool) -> Result<Vec<OwnerOrderRow>> {
    let mut query = db.prepare_cached(
        "SELECT order_id,state,source,price,vol_remaining,type_id,range_value,vol_entered,min_volume,bid,
                issued_at,duration_days,station_id,region_id,solar_system_id,constellation_id,last_state_change_at,escrow
         FROM market_orders WHERE owner_id=?1 AND is_corp=?2 ORDER BY updated_at DESC,order_id DESC",
    )?;
    let rows = query.query_map(params![owner_id,is_corp], |r| {
        let order_id = r.get(0)?;
        let source: String = r.get(2)?;
        Ok(OwnerOrderRow {
            order_id, owner_id, is_corp, state:r.get(1)?, source:source.clone(), last_state_change_at:r.get(16)?, escrow:r.get(17)?,
            row:OrderRow { order_id, price:r.get(3)?, vol_remaining:r.get(4)?, type_id:r.get(5)?, range_value:r.get(6)?,
                vol_entered:r.get(7)?, min_volume:r.get(8)?, bid:r.get(9)?, issued_at:r.get(10)?, duration_days:r.get(11)?,
                station_id:r.get(12)?, region_id:r.get(13)?, solar_system_id:r.get(14)?, constellation_id:r.get(15)?, source },
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
