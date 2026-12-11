//! Approved 2026 local insurance seed, prepared once against the target types.
//! The source is not evidence of historical prices or insurance eligibility.
use crate::{bulk_service::BulkBaseline, static_catalog::InventoryTypeCatalog};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{
    compatibility::sha256_matches_hex,
    insurance::{InsurancePrice, InsuranceQuotePublication},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

const SOURCE_URL: &str =
    "https://esi.evetech.net/latest/insurance/prices/?datasource=tranquility&language=en";
const SOURCE_SHA256: &str = "8bba60e4195c40e9897472613276a821791923c43add4dd1e276694baaadb8e0";
pub(crate) const RECEIPT_SHA256: &str = "d90ebe2a3cee9310b7075feb75f33d6b263c26223ae16be44c46a040e083ee2e";
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RECEIPT_BYTES: u64 = 64 * 1024;
const MAX_RECORDS: usize = 100_000;
const MAX_EXACT_CENTS: f64 = ((1u64 << 53) - 1) as f64;
const TIERS: [&str; 6] = ["Basic", "Standard", "Bronze", "Silver", "Gold", "Platinum"];

#[derive(Debug, Clone)]
pub struct InsuranceCatalogStats {
    pub source_records: usize,
    pub target_ships: usize,
    pub positive_prices: usize,
    pub explicit_zero_prices: usize,
    pub unknown_type_ids: Vec<u32>,
    pub ignored_source_records: usize,
}

pub struct InsuranceCatalog {
    _baseline: Arc<BulkBaseline>,
    _types: Arc<InventoryTypeCatalog>,
    publication: Arc<InsuranceQuotePublication>,
    stats: InsuranceCatalogStats,
}

impl InsuranceCatalog {
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        types: Arc<InventoryTypeCatalog>,
        raw_path: &Path,
        receipt_path: &Path,
    ) -> Result<Self> {
        ensure!(
            types.matches_baseline(&baseline),
            "insurance target publication mismatch"
        );
        let raw = read_bounded(raw_path, MAX_SOURCE_BYTES)?;
        let receipt = read_bounded(receipt_path, MAX_RECEIPT_BYTES)?;
        let source_sha: [u8; 32] = Sha256::digest(&raw).into();
        let receipt_sha: [u8; 32] = Sha256::digest(&receipt).into();
        ensure!(
            sha256_matches_hex(&source_sha, SOURCE_SHA256),
            "insurance source hash mismatch"
        );
        ensure!(
            sha256_matches_hex(&receipt_sha, RECEIPT_SHA256),
            "insurance receipt hash mismatch"
        );
        let receipt: serde_json::Value = serde_json::from_slice(&receipt)?;
        ensure!(
            receipt["url"].as_str() == Some(SOURCE_URL)
                && receipt["response_url"].as_str() == Some(SOURCE_URL)
                && receipt["http_status"].as_u64() == Some(200)
                && receipt["raw_bytes"].as_u64() == Some(raw.len() as u64)
                && receipt["raw_sha256"].as_str() == Some(SOURCE_SHA256),
            "invalid insurance receipt"
        );
        let name = raw_path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid insurance source filename")?;
        ensure!(
            receipt["raw_file"].as_str() == Some(name),
            "insurance receipt filename mismatch"
        );
        ensure!(
            receipt["http_headers"]["Content-Length"]
                .as_str()
                .and_then(|s| s.parse::<usize>().ok())
                == Some(raw.len()),
            "insurance content length mismatch"
        );
        let captured = parse_utc_filetime(
            receipt["captured_utc"]
                .as_str()
                .context("missing insurance capture time")?,
        )?;
        let records = decode_source(&raw)?;
        let target: BTreeSet<u32> = types
            .facts()
            .iter()
            .filter(|fact| fact.category_id == 6)
            .map(|fact| fact.type_id)
            .collect();
        ensure!(!target.is_empty(), "empty target ship catalog");
        let source_records = records.len();
        let mut prices = BTreeMap::new();
        let mut positive_prices = 0;
        let mut explicit_zero_prices = 0;
        for (&id, &price) in &records {
            if target.contains(&id) {
                match price {
                    InsurancePrice::Positive(_) => positive_prices += 1,
                    InsurancePrice::ExplicitZero => explicit_zero_prices += 1,
                }
                prices.insert(id, price);
            }
        }
        let unknown_type_ids = target
            .iter()
            .filter(|id| !prices.contains_key(id))
            .copied()
            .collect();
        let stats = InsuranceCatalogStats {
            source_records,
            target_ships: target.len(),
            positive_prices,
            explicit_zero_prices,
            unknown_type_ids,
            ignored_source_records: source_records - prices.len(),
        };
        let manifest = parse_sha256(baseline.manifest_sha256())?;
        let publication = InsuranceQuotePublication::new(
            baseline.generation(),
            manifest,
            source_sha,
            captured,
            prices,
        )
        .context("invalid insurance quote publication")?;
        Ok(Self {
            _baseline: baseline,
            _types: types,
            publication: Arc::new(publication),
            stats,
        })
    }
    pub fn publication(&self) -> Arc<InsuranceQuotePublication> {
        Arc::clone(&self.publication)
    }
    pub fn stats(&self) -> &InsuranceCatalogStats {
        &self.stats
    }
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    ensure!(file.metadata()?.is_file(), "insurance source is not a file");
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= max,
        "insurance source size bound"
    );
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceRow {
    type_id: u32,
    levels: Vec<SourceTier>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceTier {
    name: String,
    cost: f64,
    payout: f64,
}

// Local policy: round nonnegative ISK values to nearest hundredth, ties away
// from zero. Validate each price/payout tier at the same cent precision.
fn cents(amount: f64) -> Result<i64> {
    ensure!(
        amount.is_finite() && amount >= 0.0,
        "invalid insurance amount"
    );
    let rounded = (amount * 100.0).round();
    ensure!(
        rounded.is_finite() && rounded <= MAX_EXACT_CENTS,
        "insurance amount out of range"
    );
    Ok(rounded as i64)
}
fn decode_source(raw: &[u8]) -> Result<BTreeMap<u32, InsurancePrice>> {
    let rows: Vec<SourceRow> = serde_json::from_slice(raw)?;
    ensure!(
        !rows.is_empty() && rows.len() <= MAX_RECORDS,
        "insurance record count"
    );
    let mut result = BTreeMap::new();
    for row in rows {
        ensure!(
            row.type_id > 0 && row.type_id <= i32::MAX as u32 && row.levels.len() == TIERS.len(),
            "invalid insurance type or tier count"
        );
        let mut tiers = BTreeMap::new();
        for tier in row.levels {
            ensure!(
                TIERS.contains(&tier.name.as_str()),
                "unknown insurance tier"
            );
            cents(tier.cost)?;
            cents(tier.payout)?;
            ensure!(
                tiers.insert(tier.name.clone(), tier).is_none(),
                "duplicate insurance tier"
            );
        }
        let full = tiers
            .get("Platinum")
            .context("missing platinum tier")?
            .payout;
        let full_cents = cents(full)?;
        let zero = full == 0.0;
        ensure!(
            zero || full_cents > 0,
            "positive insurance price rounds to zero"
        );
        for (index, name) in TIERS.iter().enumerate() {
            let tier = tiers.get(*name).context("missing insurance tier")?;
            if zero {
                ensure!(
                    tier.cost == 0.0 && tier.payout == 0.0,
                    "mixed zero insurance tiers"
                );
            } else {
                ensure!(
                    tier.cost > 0.0 && tier.payout > 0.0,
                    "mixed zero insurance tiers"
                );
                let expected_cost = full * (index + 1) as f64 * 0.05;
                let expected_payout = full * (5 + index) as f64 * 0.1;
                ensure!(
                    cents(tier.cost)? == cents(expected_cost)?
                        && cents(tier.payout)? == cents(expected_payout)?,
                    "inconsistent insurance tiers"
                );
            }
        }
        let value = if zero {
            InsurancePrice::ExplicitZero
        } else {
            InsurancePrice::Positive(full_cents)
        };
        ensure!(
            result.insert(row.type_id, value).is_none(),
            "duplicate insurance type"
        );
    }
    Ok(result)
}

fn parse_sha256(value: &str) -> Result<[u8; 32]> {
    ensure!(
        value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid manifest hash"
    );
    let mut bytes = [0u8; 32];
    for (index, out) in bytes.iter_mut().enumerate() {
        *out = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)?;
    }
    Ok(bytes)
}

// Receipt timestamps are RFC 3339 UTC, with at most FILETIME's 100 ns precision.
fn parse_utc_filetime(value: &str) -> Result<u64> {
    let text = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))
        .context("insurance capture must be UTC")?;
    let bytes = text.as_bytes();
    ensure!(
        bytes.len() >= 19
            && bytes.len() <= 27
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b'T'
            && bytes[13] == b':'
            && bytes[16] == b':',
        "invalid insurance capture time"
    );
    let number = |start: usize, end: usize| -> Result<i64> {
        let digits = &bytes[start..end];
        ensure!(
            digits.iter().all(u8::is_ascii_digit),
            "invalid insurance capture digits"
        );
        Ok(digits
            .iter()
            .fold(0i64, |n, c| n * 10 + i64::from(c - b'0')))
    };
    let year = number(0, 4)?;
    let month = number(5, 7)?;
    let day = number(8, 10)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    ensure!(
        (1601..=9999).contains(&year)
            && (1..=12).contains(&month)
            && hour <= 23
            && minute <= 59
            && second <= 59,
        "invalid insurance capture date"
    );
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    ensure!(
        day >= 1 && day <= lengths[(month - 1) as usize],
        "invalid insurance capture day"
    );
    let mut fraction = 0u64;
    if bytes.len() > 19 {
        ensure!(
            bytes[19] == b'.' && (21..=27).contains(&bytes.len()),
            "invalid insurance capture fraction"
        );
        fraction = number(20, bytes.len())? as u64 * 10u64.pow((27 - bytes.len()) as u32);
    }
    let y = year - i64::from(month <= 2);
    let era = y / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    let seconds = days * 86400 + hour * 3600 + minute * 60 + second + 11_644_473_600;
    let ticks = u64::try_from(seconds)?
        .checked_mul(10_000_000)
        .and_then(|v| v.checked_add(fraction))
        .context("insurance capture overflow")?;
    ensure!(
        ticks > 0 && ticks <= i64::MAX as u64,
        "invalid insurance capture timestamp"
    );
    Ok(ticks)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_decoder_retains_zero_and_rejects_inconsistent_prices() -> Result<()> {
        let tier_rows = |full: f64| {
            TIERS.iter().enumerate().map(|(i, name)| serde_json::json!({"name": name, "cost": full * (i + 1) as f64 * 0.05, "payout": full * (i + 5) as f64 * 0.1})).collect::<Vec<_>>()
        };
        let raw = serde_json::to_vec(
            &serde_json::json!([{"type_id":1,"levels":tier_rows(100.0)},{"type_id":2,"levels":tier_rows(0.0)}]),
        )?;
        let decoded = decode_source(&raw)?;
        assert_eq!(decoded[&1], InsurancePrice::Positive(10_000));
        assert_eq!(decoded[&2], InsurancePrice::ExplicitZero);
        assert_eq!(
            parse_utc_filetime("2026-11-03T14:36:17.765622+00:00")?,
            134_381_901_777_656_220
        );
        assert!(parse_utc_filetime("2026-02-29T00:00:00Z").is_err());
        let mut invalid: serde_json::Value = serde_json::from_slice(&raw)?;
        invalid[0]["levels"][2]["cost"] = serde_json::json!(999.0);
        assert!(decode_source(&serde_json::to_vec(&invalid)?).is_err());
        invalid[0]["levels"][2]["cost"] = serde_json::json!(15.0);
        invalid[1]["type_id"] = serde_json::json!(1);
        assert!(decode_source(&serde_json::to_vec(&invalid)?).is_err());
        Ok(())
    }
    #[test]
    #[ignore = "requires pinned private ESI capture"]
    fn pinned_capture_passes_source_validation() -> Result<()> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../_local/research/insurance/esi-insurance-20261103T143617765622Z.json");
        let raw = read_bounded(&path, MAX_SOURCE_BYTES)?;
        let digest: [u8; 32] = Sha256::digest(&raw).into();
        assert!(sha256_matches_hex(&digest, SOURCE_SHA256));
        assert_eq!(decode_source(&raw)?.len(), 572);
        Ok(())
    }
}
