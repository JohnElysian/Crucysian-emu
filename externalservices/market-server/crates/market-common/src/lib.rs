use serde::{Deserialize, Serialize};
pub mod settlement;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

mod string_i64 {
  use serde::de::Error as _;
  use serde::{Deserialize, Deserializer, Serializer};

  pub fn serialize<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    serializer.serialize_str(&value.to_string())
  }

  pub fn deserialize<'de, D>(deserializer: D) -> Result<i64, D::Error>
  where
    D: Deserializer<'de>,
  {
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
      serde_json::Value::String(text) => text
        .parse::<i64>()
        .map_err(|error| D::Error::custom(format!("invalid i64 string: {error}"))),
      serde_json::Value::Number(number) => number
        .as_i64()
        .ok_or_else(|| D::Error::custom("invalid i64 number")),
      _ => Err(D::Error::custom("expected string or number for i64 value")),
    }
  }
}

// Original retained SQL values shared with the explicit static refresh adapter.
pub const SEED_PRICING_CREATE_SQL: &str = include_str!("../sql/seed_pricing_create.sql");
pub const SEED_PRICING_INSERT_SQL: &str = include_str!("../sql/seed_pricing_insert.sql");
pub const SEED_STOCK_INSERT_SQL: &str = include_str!("../sql/seed_stock_insert.sql");
pub const SEED_BUY_INSERT_SQL: &str = include_str!("../sql/seed_buy_insert.sql");
pub const REGION_SUMMARY_INSERT_SQL: &str = include_str!("../sql/region_summary_insert.sql");
pub const SYSTEM_SEED_SUMMARY_INSERT_SQL: &str = include_str!("../sql/system_seed_summary_insert.sql");

pub const MARKET_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MARKET_SERVER_PORT: u16 = 40110;
pub const DEFAULT_MARKET_SERVER_HOST: &str = "127.0.0.1";
pub const DEFAULT_MARKET_SERVER_CONFIG_PATH: &str = "config/market-server.local.toml";
pub const DEFAULT_MARKET_SEED_CONFIG_PATH: &str = "config/market-seed.local.toml";
pub const MANIFEST_KEY: &str = "manifest_json";
pub const STAT_PRICE_HISTORY_ROWS: &str = "price_history_rows";
pub const STAT_MARKET_ORDERS_TOTAL: &str = "market_orders_total";
pub const STAT_MARKET_ORDERS_OPEN: &str = "market_orders_open";
pub const STAT_MARKET_ORDERS_OPEN_BUY: &str = "market_orders_open_buy";
pub const STAT_MARKET_ORDERS_OPEN_SELL: &str = "market_orders_open_sell";
pub const STAT_SEED_BUY_ORDERS_TOTAL: &str = "seed_buy_orders_total";
pub const STAT_SEED_BUY_ORDERS_OPEN: &str = "seed_buy_orders_open";
pub const STAT_ORDER_EVENT_ROWS: &str = "market_order_events_rows";
pub const TQ_SNAPSHOT_SOURCE_KIND: &str = "everef_market_orders_csv_bz2";
pub const TQ_SNAPSHOT_ORDER_SOURCE: &str = "tq_snapshot";
pub const TQ_EXACT_SELECTION_MODE: &str = "tq_station_exact_orders";
pub const TQ_EXACT_PLAYER_ORDER_ID_BASE: i64 = 6_000_000_000_000_000_000;
/// Smallest ISK price tick (0.01). Seeded prices follow the official
/// averages; a higher floor would overprice minerals and ore.
pub const DEFAULT_PRICE_FLOOR: f64 = 0.01;
const SEED_SELL_ORDER_ID_BASE: i64 = 2_000_000_000_000_000_000;
const SEED_BUY_ORDER_ID_BASE: i64 = 4_000_000_000_000_000_000;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS manifest (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS regions (
  region_id INTEGER PRIMARY KEY,
  region_name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS solar_systems (
  solar_system_id INTEGER PRIMARY KEY,
  region_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  solar_system_name TEXT NOT NULL,
  security REAL NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS stations (
  station_id INTEGER PRIMARY KEY,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  station_name TEXT NOT NULL,
  security REAL NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS market_types (
  type_id INTEGER PRIMARY KEY,
  group_id INTEGER NOT NULL,
  category_id INTEGER NOT NULL,
  market_group_id INTEGER NOT NULL,
  name TEXT NOT NULL,
  group_name TEXT NOT NULL,
  base_price REAL,
  volume REAL,
  portion_size INTEGER NOT NULL,
  published INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS seed_stock (
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  price REAL NOT NULL,
  quantity INTEGER NOT NULL,
  initial_quantity INTEGER NOT NULL,
  price_version INTEGER NOT NULL DEFAULT 1,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (station_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS seed_buy_orders (
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  price REAL NOT NULL,
  quantity INTEGER NOT NULL,
  initial_quantity INTEGER NOT NULL,
  price_version INTEGER NOT NULL DEFAULT 1,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (station_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tq_mirror_orders (
  order_id INTEGER PRIMARY KEY,
  region_id INTEGER NOT NULL,
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  is_buy_order INTEGER NOT NULL,
  price REAL NOT NULL,
  volume_remain INTEGER NOT NULL,
  volume_total INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  range_value TEXT NOT NULL,
  issued_at TEXT NOT NULL,
  duration_days INTEGER NOT NULL,
  seen_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tq_seed_local_usage (
  side TEXT NOT NULL,
  station_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  consumed_quantity INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (side, station_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tq_live_state (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS market_orders (
  order_id INTEGER PRIMARY KEY AUTOINCREMENT,
  owner_id INTEGER NOT NULL,
  is_corp INTEGER NOT NULL DEFAULT 0,
  wallet_division INTEGER NOT NULL DEFAULT 1000,
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  price REAL NOT NULL,
  vol_entered INTEGER NOT NULL,
  vol_remaining INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  bid INTEGER NOT NULL,
  range_value INTEGER NOT NULL DEFAULT 32767,
  duration_days INTEGER NOT NULL DEFAULT 90,
  escrow REAL NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'open',
  source TEXT NOT NULL DEFAULT 'player',
  issued_at TEXT NOT NULL,
  last_state_change_at TEXT,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS market_order_events (
  event_id INTEGER PRIMARY KEY AUTOINCREMENT,
  event_type TEXT NOT NULL,
  order_id INTEGER NOT NULL,
  owner_id INTEGER NOT NULL,
  is_corp INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  source TEXT NOT NULL,
  price REAL NOT NULL,
  vol_remaining INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  range_value INTEGER NOT NULL,
  vol_entered INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  bid INTEGER NOT NULL,
  issued_at TEXT NOT NULL,
  duration_days INTEGER NOT NULL DEFAULT 90,
  station_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  last_state_change_at TEXT,
  occurred_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS market_runtime_stats (
  key TEXT PRIMARY KEY,
  value INTEGER NOT NULL,
  updated_at TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS region_summaries (
  region_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  best_ask_price REAL,
  total_ask_quantity INTEGER NOT NULL DEFAULT 0,
  best_ask_station_id INTEGER,
  best_bid_price REAL,
  total_bid_quantity INTEGER NOT NULL DEFAULT 0,
  best_bid_station_id INTEGER,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (region_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS system_seed_summaries (
  solar_system_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  best_ask_price REAL,
  total_ask_quantity INTEGER NOT NULL DEFAULT 0,
  best_ask_station_id INTEGER,
  best_bid_price REAL,
  total_bid_quantity INTEGER NOT NULL DEFAULT 0,
  best_bid_station_id INTEGER,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (solar_system_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS price_history (
  type_id INTEGER NOT NULL,
  day TEXT NOT NULL,
  low_price REAL NOT NULL,
  high_price REAL NOT NULL,
  avg_price REAL NOT NULL,
  volume INTEGER NOT NULL,
  order_count INTEGER NOT NULL,
  PRIMARY KEY (type_id, day)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_seed_stock_region_type_price
  ON seed_stock (region_id, type_id, price, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_stock_system_type_price
  ON seed_stock (solar_system_id, type_id, price, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_stock_station_type_price
  ON seed_stock (station_id, type_id, price);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_region_type_price
  ON seed_buy_orders (region_id, type_id, price DESC, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_system_type_price
  ON seed_buy_orders (solar_system_id, type_id, price DESC, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_station_type_price
  ON seed_buy_orders (station_id, type_id, price DESC);

CREATE INDEX IF NOT EXISTS idx_tq_mirror_orders_region_type
  ON tq_mirror_orders (region_id, type_id, is_buy_order, price);

CREATE INDEX IF NOT EXISTS idx_tq_mirror_orders_station_type
  ON tq_mirror_orders (station_id, type_id, is_buy_order);

CREATE INDEX IF NOT EXISTS idx_market_orders_region_type_bid_state_price
  ON market_orders (region_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_system_type_bid_state_price
  ON market_orders (solar_system_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_station_type_bid_state_price
  ON market_orders (station_id, type_id, bid, state, price);

CREATE INDEX IF NOT EXISTS idx_market_orders_owner_state
  ON market_orders (owner_id, is_corp, state, updated_at);

CREATE INDEX IF NOT EXISTS idx_market_orders_player_owner_updated
  ON market_orders (owner_id, is_corp, updated_at DESC, order_id DESC)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_orders_player_expiry
  ON market_orders (state, issued_at, duration_days, order_id)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_order_events_type_id
  ON market_order_events (event_type, event_id);
"#;

pub const RUNTIME_INDEX_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_seed_stock_region_type_price
  ON seed_stock (region_id, type_id, price, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_stock_system_type_price
  ON seed_stock (solar_system_id, type_id, price, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_stock_station_type_price
  ON seed_stock (station_id, type_id, price);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_region_type_price
  ON seed_buy_orders (region_id, type_id, price DESC, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_system_type_price
  ON seed_buy_orders (solar_system_id, type_id, price DESC, station_id);

CREATE INDEX IF NOT EXISTS idx_seed_buy_orders_station_type_price
  ON seed_buy_orders (station_id, type_id, price DESC);

CREATE INDEX IF NOT EXISTS idx_tq_mirror_orders_region_type
  ON tq_mirror_orders (region_id, type_id, is_buy_order, price);

CREATE INDEX IF NOT EXISTS idx_tq_mirror_orders_station_type
  ON tq_mirror_orders (station_id, type_id, is_buy_order);

CREATE INDEX IF NOT EXISTS idx_market_orders_region_type_bid_state_price
  ON market_orders (region_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_system_type_bid_state_price
  ON market_orders (solar_system_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_station_type_bid_state_price
  ON market_orders (station_id, type_id, bid, state, price);

CREATE INDEX IF NOT EXISTS idx_market_orders_owner_state
  ON market_orders (owner_id, is_corp, state, updated_at);

CREATE INDEX IF NOT EXISTS idx_market_orders_player_owner_updated
  ON market_orders (owner_id, is_corp, updated_at DESC, order_id DESC)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_orders_player_expiry
  ON market_orders (state, issued_at, duration_days, order_id)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_order_events_type_id
  ON market_order_events (event_type, event_id);
"#;

pub const SERVER_RUNTIME_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS tq_mirror_orders (
  order_id INTEGER PRIMARY KEY,
  region_id INTEGER NOT NULL,
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  is_buy_order INTEGER NOT NULL,
  price REAL NOT NULL,
  volume_remain INTEGER NOT NULL,
  volume_total INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  range_value TEXT NOT NULL,
  issued_at TEXT NOT NULL,
  duration_days INTEGER NOT NULL,
  seen_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tq_seed_local_usage (
  side TEXT NOT NULL,
  station_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  consumed_quantity INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (side, station_id, type_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tq_live_state (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS market_orders (
  order_id INTEGER PRIMARY KEY AUTOINCREMENT,
  owner_id INTEGER NOT NULL,
  is_corp INTEGER NOT NULL DEFAULT 0,
  wallet_division INTEGER NOT NULL DEFAULT 1000,
  station_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  price REAL NOT NULL,
  vol_entered INTEGER NOT NULL,
  vol_remaining INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  bid INTEGER NOT NULL,
  range_value INTEGER NOT NULL DEFAULT 32767,
  duration_days INTEGER NOT NULL DEFAULT 90,
  escrow REAL NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'open',
  source TEXT NOT NULL DEFAULT 'player',
  issued_at TEXT NOT NULL,
  last_state_change_at TEXT,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS market_order_events (
  event_id INTEGER PRIMARY KEY AUTOINCREMENT,
  event_type TEXT NOT NULL,
  order_id INTEGER NOT NULL,
  owner_id INTEGER NOT NULL,
  is_corp INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  source TEXT NOT NULL,
  price REAL NOT NULL,
  vol_remaining INTEGER NOT NULL,
  type_id INTEGER NOT NULL,
  range_value INTEGER NOT NULL,
  vol_entered INTEGER NOT NULL,
  min_volume INTEGER NOT NULL DEFAULT 1,
  bid INTEGER NOT NULL,
  issued_at TEXT NOT NULL,
  duration_days INTEGER NOT NULL DEFAULT 90,
  station_id INTEGER NOT NULL,
  region_id INTEGER NOT NULL,
  solar_system_id INTEGER NOT NULL,
  constellation_id INTEGER NOT NULL,
  last_state_change_at TEXT,
  occurred_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS market_runtime_stats (
  key TEXT PRIMARY KEY,
  value INTEGER NOT NULL,
  updated_at TEXT NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_market_orders_region_type_bid_state_price
  ON market_orders (region_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_system_type_bid_state_price
  ON market_orders (solar_system_id, type_id, bid, state, price, station_id);

CREATE INDEX IF NOT EXISTS idx_market_orders_station_type_bid_state_price
  ON market_orders (station_id, type_id, bid, state, price);

CREATE INDEX IF NOT EXISTS idx_market_orders_owner_state
  ON market_orders (owner_id, is_corp, state, updated_at);

CREATE INDEX IF NOT EXISTS idx_market_orders_player_owner_updated
  ON market_orders (owner_id, is_corp, updated_at DESC, order_id DESC)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_orders_player_expiry
  ON market_orders (state, issued_at, duration_days, order_id)
  WHERE source = 'player';

CREATE INDEX IF NOT EXISTS idx_market_order_events_type_id
  ON market_order_events (event_type, event_id);
"#;

pub const RUNTIME_INDEX_DROP_SQL: &str = r#"
DROP INDEX IF EXISTS idx_seed_stock_region_type_price;
DROP INDEX IF EXISTS idx_seed_stock_system_type_price;
DROP INDEX IF EXISTS idx_seed_stock_station_type_price;
DROP INDEX IF EXISTS idx_seed_buy_orders_region_type_price;
DROP INDEX IF EXISTS idx_seed_buy_orders_system_type_price;
DROP INDEX IF EXISTS idx_seed_buy_orders_station_type_price;
DROP INDEX IF EXISTS idx_tq_mirror_orders_region_type;
DROP INDEX IF EXISTS idx_tq_mirror_orders_station_type;
DROP INDEX IF EXISTS idx_market_orders_region_type_bid_state_price;
DROP INDEX IF EXISTS idx_market_orders_system_type_bid_state_price;
DROP INDEX IF EXISTS idx_market_orders_station_type_bid_state_price;
DROP INDEX IF EXISTS idx_market_orders_owner_state;
DROP INDEX IF EXISTS idx_market_orders_player_owner_updated;
DROP INDEX IF EXISTS idx_market_orders_player_expiry;
DROP INDEX IF EXISTS idx_market_order_events_type_id;
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketManifest {
  pub schema_version: u32,
  pub generated_at: String,
  pub static_data_dir: String,
  pub database_path: String,
  #[serde(default)]
  pub source_kind: String,
  #[serde(default)]
  pub source_url: String,
  #[serde(default)]
  pub source_etag: String,
  #[serde(default)]
  pub source_last_modified: String,
  #[serde(default)]
  pub snapshot_min_http_last_modified: String,
  #[serde(default)]
  pub snapshot_max_http_last_modified: String,
  #[serde(default)]
  pub snapshot_station_order_count: u64,
  #[serde(default)]
  pub snapshot_structure_order_count: u64,
  #[serde(default)]
  pub snapshot_skipped_order_count: u64,
  #[serde(default)]
  pub selection_mode: String,
  #[serde(default)]
  pub selection_label: String,
  #[serde(default)]
  pub selected_solar_system_ids: Vec<u32>,
  #[serde(default)]
  pub selected_solar_system_names: Vec<String>,
  pub region_count: u32,
  pub solar_system_count: u32,
  pub station_count: u32,
  pub market_type_count: u32,
  pub seed_row_count: u64,
  pub default_quantity_per_station_type: u32,
  pub seed_buy_orders_enabled: bool,
  pub history_days_seeded: u32,
  pub seed_markup_percent: f64,
  pub station_jitter_percent: f64,
  pub region_jitter_percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryRow {
  pub type_id: u32,
  pub best_ask_price: Option<f64>,
  pub total_ask_quantity: u64,
  pub best_ask_station_id: Option<u64>,
  pub best_bid_price: Option<f64>,
  pub total_bid_quantity: u64,
  pub best_bid_station_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRow {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub price: f64,
  pub vol_remaining: u64,
  pub type_id: u32,
  pub range_value: i32,
  pub vol_entered: u64,
  pub min_volume: u64,
  pub bid: bool,
  pub issued_at: String,
  pub duration_days: u32,
  pub station_id: u64,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub constellation_id: u32,
  pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBookResponse {
  pub region_id: u32,
  pub type_id: u32,
  pub sells: Vec<OrderRow>,
  pub buys: Vec<OrderRow>,
  pub cached_at: String,
  #[serde(default)]
  pub book_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRow {
  pub day: String,
  pub low_price: f64,
  pub high_price: f64,
  pub avg_price: f64,
  pub volume: u64,
  pub order_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryResponse {
  pub type_id: u32,
  pub rows: Vec<HistoryRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerOrderRow {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub owner_id: u64,
  pub is_corp: bool,
  pub state: String,
  pub source: String,
  pub last_state_change_at: Option<String>,
  /// What a buy order has put aside, in ISK.
  pub escrow: f64,
  pub row: OrderRow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketOrderEvent {
  #[serde(with = "string_i64")]
  pub event_id: i64,
  pub event_type: String,
  pub occurred_at: String,
  pub order: OwnerOrderRow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsResponse {
  pub started_at: String,
  pub database_path: String,
  pub host: String,
  pub port: u16,
  pub rpc_enabled: bool,
  pub rpc_host: String,
  pub rpc_port: u16,
  pub region_summary_cache_regions: usize,
  pub region_summary_rows: usize,
  pub system_summary_cache_entries: usize,
  pub station_summary_cache_entries: usize,
  pub order_book_cache_entries: usize,
  pub manifest: MarketManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaceOrderRequest {
  pub owner_id: u64,
  pub is_corp: bool,
  pub wallet_division: Option<u32>,
  pub station_id: u64,
  pub type_id: u32,
  pub price: f64,
  pub quantity: u64,
  pub min_volume: Option<u64>,
  pub duration_days: Option<u32>,
  pub range_value: Option<i32>,
  pub bid: bool,
  pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaceOrderResponse {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub station_id: u64,
  pub type_id: u32,
  pub cached_regions_invalidated: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModifyOrderRequest {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub new_price: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModifyOrderResponse {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub station_id: u64,
  pub type_id: u32,
  pub bid: bool,
  pub price: f64,
  pub vol_remaining: u64,
  pub state: String,
  pub invalidated: bool,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub issued_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelOrderResponse {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub station_id: u64,
  pub type_id: u32,
  pub bid: bool,
  pub state: String,
  pub invalidated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillOrderRequest {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub fill_quantity: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillOrderResponse {
  #[serde(with = "string_i64")]
  pub order_id: i64,
  pub owner_id: u64,
  pub is_corp: bool,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub station_id: u64,
  pub type_id: u32,
  pub bid: bool,
  pub price: f64,
  pub filled_quantity: u64,
  pub vol_remaining: u64,
  pub state: String,
  pub invalidated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdjustSeedStockRequest {
  pub station_id: u64,
  pub type_id: u32,
  pub delta_quantity: Option<i64>,
  pub new_quantity: Option<u64>,
  pub new_price: Option<f64>,
  pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdjustSeedStockResponse {
  pub station_id: u64,
  pub type_id: u32,
  pub region_id: u32,
  pub solar_system_id: u32,
  pub quantity: u64,
  pub price: f64,
  pub quantity_delta: i64,
  pub summary_tables_refreshed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheRebuildResponse {
  pub region_id: Option<u32>,
  pub rebuilt_rows: usize,
  pub rebuilt_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordTradeRequest {
  pub type_id: u32,
  pub price: f64,
  pub quantity: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordTradeResponse {
  pub type_id: u32,
  pub day: String,
  pub price: f64,
  pub quantity: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepExpiredOrdersResponse {
  pub expired_count: usize,
  pub swept_at: String,
}

pub fn now_rfc3339() -> String {
  OffsetDateTime::now_utc()
    .format(&Rfc3339)
    .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Format an authoritative transaction instant without sampling a second clock.
pub fn rfc3339_at(unix_nanos: i128) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(unix_nanos).ok()?.format(&Rfc3339).ok()
}

pub fn round_isk(value: f64) -> f64 {
  (value * 100.0).round() / 100.0
}

pub fn fallback_base_price(type_id: u32) -> f64 {
  let base = 10_000.0 + f64::from(type_id % 250) * 250.0;
  round_isk(base.max(DEFAULT_PRICE_FLOOR))
}

pub fn seed_sell_order_id(station_id: u64, type_id: u32) -> i64 {
  let encoded = (((station_id as i128) << 32) | i128::from(type_id)) as i64;
  SEED_SELL_ORDER_ID_BASE + encoded
}

pub fn seed_buy_order_id(station_id: u64, type_id: u32) -> i64 {
  let encoded = (((station_id as i128) << 32) | i128::from(type_id)) as i64;
  SEED_BUY_ORDER_ID_BASE + encoded
}

/// NPC seed sell stock is addressed by its synthetic ask ID in the
/// [SEED_SELL_ORDER_ID_BASE, SEED_BUY_ORDER_ID_BASE) range.
pub fn try_decode_seed_sell_order_id(order_id: i64) -> Option<(u64, u32)> {
  if !(SEED_SELL_ORDER_ID_BASE..SEED_BUY_ORDER_ID_BASE).contains(&order_id) {
    return None;
  }

  let encoded = u64::try_from(order_id - SEED_SELL_ORDER_ID_BASE).ok()?;
  Some((encoded >> 32, encoded as u32))
}

pub fn try_decode_seed_buy_order_id(order_id: i64) -> Option<(u64, u32)> {
  if order_id < SEED_BUY_ORDER_ID_BASE {
    return None;
  }

  let encoded = u64::try_from(order_id - SEED_BUY_ORDER_ID_BASE).ok()?;
  Some((encoded >> 32, encoded as u32))
}

#[cfg(test)]
mod tests {
  use super::{seed_buy_order_id, seed_sell_order_id, try_decode_seed_buy_order_id};

  #[test]
  fn one_book_matches_region_including_ties_empty_sides_and_expiries() -> rusqlite::Result<()> {
    let db = rusqlite::Connection::open_in_memory()?;
    db.execute_batch("
      CREATE TABLE seed_stock(region_id,type_id,price,station_id,quantity);
      CREATE TABLE seed_buy_orders(region_id,type_id,price,station_id,quantity);
      CREATE TABLE market_orders(region_id,type_id,price,station_id,bid,state,vol_remaining,source);
      CREATE TABLE market_region_revision(region_id PRIMARY KEY,revision);
      CREATE TABLE market_book_revision(region_id,type_id,revision,PRIMARY KEY(region_id,type_id));
      CREATE TABLE region_summaries(region_id, type_id, best_ask_price, total_ask_quantity,
        best_ask_station_id, best_bid_price, total_bid_quantity, best_bid_station_id, updated_at,
        PRIMARY KEY(region_id,type_id)) WITHOUT ROWID;
      INSERT INTO seed_stock VALUES(1,2,17,31,7),(1,2,5,40,0),(1,2,17,81,1),(1,3,7,9,15),(2,2,1,1,1);
      INSERT INTO seed_buy_orders VALUES(1,2,14,15,10),(1,2,18,19,0),(1,4,9,8,20);
      INSERT INTO market_orders VALUES (1,2,17,29,0,'open',3,'player'),(1,2,14,21,1,'open',7,'player'),
        (1,2,40,51,1,'open',100,'npc'),(1,2,1,8,0,'closed',20,'player'),(1,2,3,10,0,'open',0,'player'),
        (1,5,42,27,1,'open',2,'player'),(1,6,19,5,0,'open',3,'player');
    ")?;
    db.execute(super::REGION_SUMMARY_INSERT_SQL, ["now"])?;
    db.execute_batch("CREATE TEMP TABLE reference AS SELECT * FROM region_summaries")?;
    for ty in 2..=7 {
      super::rebuild_crucible_book(&db, 1, ty, "now")?;
    }
    for (a,b) in [("reference","region_summaries"),("region_summaries","reference")] {
      let sql = format!("SELECT count(*) FROM (SELECT * FROM {a} EXCEPT SELECT * FROM {b})");
      assert_eq!(db.query_row(&sql, [], |r| r.get::<_, i64>(0))?, 0);
    }
    db.execute("UPDATE market_orders SET state='closed' WHERE type_id=5", [])?;
    super::rebuild_crucible_book(&db, 1, 5, "later")?;
    assert_eq!(db.query_row("SELECT count(*) FROM region_summaries WHERE type_id=5", [], |r|r.get::<_,i64>(0))?, 0);
    assert_eq!(db.query_row("SELECT revision FROM market_book_revision WHERE type_id=5", [], |r|r.get::<_,i64>(0))?, 2);
    Ok(())
  }

  #[test]
  fn seed_order_ids_are_positive_and_distinct() {
    let sell_id = seed_sell_order_id(60_015_169, 263);
    let buy_id = seed_buy_order_id(60_015_169, 263);

    assert!(sell_id > 0);
    assert!(buy_id > 0);
    assert_ne!(sell_id, buy_id);
  }

  #[test]
  fn seed_buy_order_ids_decode_to_station_and_type() {
    let order_id = seed_buy_order_id(60_015_169, 263);
    let decoded = try_decode_seed_buy_order_id(order_id);

    assert_eq!(decoded, Some((60_015_169, 263)));
    assert_eq!(try_decode_seed_buy_order_id(12345), None);
  }
}
pub mod crucible;
pub mod rpc;

/// Refresh one region using Seeder V1's price and quantity rollup.
pub fn rebuild_crucible_region(db: &rusqlite::Connection, region: u32, now: &str) -> rusqlite::Result<()> {
    let sql = REGION_SUMMARY_INSERT_SQL
        .replace("WHERE quantity > 0", "WHERE region_id=?2 AND quantity > 0")
        .replace("WHERE state = 'open'", "WHERE region_id=?2 AND state = 'open'");
    db.execute(&sql, (now, region))?;
    Ok(())
}

/// Refresh just the changed type inside the wallet and item settlement transaction.
pub fn rebuild_crucible_book(db: &rusqlite::Connection, region: u32, type_id: u32, now: &str) -> rusqlite::Result<()> {
    // This is one known pair, so skip the whole-region grouping and joins.
    // Resolve station ties with indexed price probes. Update an existing row
    // in place unless the last order on both sides has actually disappeared.
    const BOOK_SQL: &str = include_str!("../sql/book_summary_insert.sql");
    if db.prepare_cached(BOOK_SQL)?.execute((now, region, type_id))? == 0 {
        db.prepare_cached("DELETE FROM region_summaries WHERE region_id=?1 AND type_id=?2")?
            .execute((region, type_id))?;
    }
    db.prepare_cached("INSERT INTO market_region_revision VALUES(?1,1)
        ON CONFLICT(region_id) DO UPDATE SET revision=revision+1")?.execute([region])?;
    db.prepare_cached("INSERT INTO market_book_revision VALUES(?1,?2,1)
        ON CONFLICT(region_id,type_id) DO UPDATE SET revision=revision+1")?.execute((region,type_id))?;
    Ok(())
}

pub fn unix_timestamp(issued: &str) -> Result<i64, time::error::Parse> {
    time::OffsetDateTime::parse(issued, &time::format_description::well_known::Rfc3339)
        .map(|value| value.unix_timestamp())
}
