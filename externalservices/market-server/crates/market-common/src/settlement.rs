//! Stable cross-store market operation contract. A daemon mutation is never
//! evidence that PostgreSQL has finalized its money/item obligations.
use crate::{FillOrderRequest, ModifyOrderRequest, PlaceOrderRequest};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS continuum_settlement_receipts (
    operation_id TEXT PRIMARY KEY,
    payload_hash TEXT NOT NULL CHECK(length(payload_hash)=64),
    request_json TEXT NOT NULL,
    response_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('applied','confirmed','rejected')),
    applied_at TEXT NOT NULL,
    confirmed_at TEXT
);
CREATE TABLE IF NOT EXISTS continuum_settlement_scopes (
    operation_id TEXT NOT NULL REFERENCES continuum_settlement_receipts(operation_id),
    region_id INTEGER NOT NULL,
    solar_system_id INTEGER NOT NULL,
    station_id INTEGER NOT NULL,
    type_id INTEGER NOT NULL,
    owner_id INTEGER NOT NULL,
    PRIMARY KEY(operation_id,region_id,solar_system_id,station_id,type_id,owner_id)
);
CREATE TABLE IF NOT EXISTS continuum_settlement_book_revisions (
    region_id INTEGER NOT NULL,
    type_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY(region_id,type_id)
);
CREATE INDEX IF NOT EXISTS continuum_settlement_pending ON continuum_settlement_receipts(state,operation_id);
CREATE INDEX IF NOT EXISTS continuum_settlement_scope ON continuum_settlement_scopes(region_id,type_id,operation_id);
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRequest {
    pub operation_id: String,
    pub payload_hash: String,
    /// Authenticated character whose durable PostgreSQL intent admitted this operation.
    pub actor_id: i64,
    pub commands: Vec<Command>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "action",
    content = "request",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Command {
    CheckBook { region_id: u32, type_id: u32, revision: u64 },
    Place(PlaceOrderRequest),
    Modify {
        order: ModifyOrderRequest,
        owner_id: u64,
        expected_price_cents: i64,
        expected_remaining: u64,
        /// Quantity matched while the revised order was the incoming order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_quantity: Option<u64>,
    },
    Cancel {
        #[serde(with = "crate::string_i64")]
        order_id: i64,
        owner_id: u64,
    },
    Fill {
        order: FillOrderRequest,
        expected_price_cents: i64,
        expected_remaining: u64,
    },
    /// PostgreSQL owns the expiry clock: an open player order whose
    /// duration elapsed is closed in the same receipted settlement that
    /// refunds its escrow or returns its items.
    Expire {
        #[serde(with = "crate::string_i64")]
        order_id: i64,
        owner_id: u64,
        expected_remaining: u64,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub operation_id: String,
    pub payload_hash: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub operation_id: String,
    pub payload_hash: String,
    pub state: String,
    pub results: Vec<serde_json::Value>,
    pub rejection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_before_apply: Option<bool>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Scope {
    pub region_id: u32,
    pub solar_system_id: u32,
    pub station_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
}
