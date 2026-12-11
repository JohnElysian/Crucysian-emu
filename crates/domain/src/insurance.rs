//! Versioned insurance quote facts and stock client package arithmetic.
//! The 2026 price publication is an explicit local-economy input, not a claim
//! about historical market prices or missing type eligibility.
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsurancePrice {
    ExplicitZero,
    Positive(i64),
}

#[derive(Clone, Debug)]
pub struct InsuranceQuotePublication {
    target_generation: u64,
    target_manifest_sha256: [u8; 32],
    source_sha256: [u8; 32],
    captured_filetime: u64,
    identity: [u8; 32],
    prices: BTreeMap<u32, InsurancePrice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InsuranceRejection {
    #[error("insurance price is unknown")]
    UnknownPrice,
    #[error("ship is not insurable")]
    Ineligible,
    #[error("insurance quote is invalid or has changed")]
    InvalidQuote,
    #[error("ship is not available for personal insurance")]
    InvalidShip,
    #[error("the ship already has an insurance contract")]
    ExistingContract,
    #[error("the ship has no active insurance contract")]
    NoActiveContract,
    #[error("insurance origin is unknown")]
    UnknownOrigin,
}

impl InsuranceQuotePublication {
    pub fn new(
        target_generation: u64,
        target_manifest_sha256: [u8; 32],
        source_sha256: [u8; 32],
        captured_filetime: u64,
        prices: BTreeMap<u32, InsurancePrice>,
    ) -> Option<Self> {
        if target_generation == 0 || target_manifest_sha256 == [0; 32]
            || source_sha256 == [0; 32] || captured_filetime == 0
            || captured_filetime > i64::MAX as u64 || prices.is_empty() || prices.len() > 100_000
            || prices.iter().any(|(&id, price)| id == 0 || id > i32::MAX as u32
                || matches!(price, InsurancePrice::Positive(value) if *value <= 0 || *value > (1_i64 << 53) - 1))
        { return None; }
        let mut hash = Sha256::new();
        hash.update(b"crucysian-insurance-quote-publication-v1\0");
        hash.update(target_generation.to_le_bytes());
        hash.update(target_manifest_sha256);
        hash.update(source_sha256);
        hash.update(captured_filetime.to_le_bytes());
        hash.update((prices.len() as u64).to_le_bytes());
        for (&id, price) in &prices {
            hash.update(id.to_le_bytes());
            match price {
                InsurancePrice::ExplicitZero => hash.update([0]),
                InsurancePrice::Positive(value) => {
                    hash.update([1]);
                    hash.update(value.to_le_bytes());
                }
            }
        }
        let identity = hash.finalize().into();
        Some(Self {
            target_generation,
            target_manifest_sha256,
            source_sha256,
            captured_filetime,
            identity,
            prices,
        })
    }

    pub fn target_generation(&self) -> u64 {
        self.target_generation
    }
    pub fn target_manifest_sha256(&self) -> &[u8; 32] {
        &self.target_manifest_sha256
    }
    pub fn source_sha256(&self) -> &[u8; 32] {
        &self.source_sha256
    }
    pub fn captured_filetime(&self) -> u64 {
        self.captured_filetime
    }

    pub fn identity(&self) -> &[u8; 32] {
        &self.identity
    }

    /// None means no factual row, not a zero quote.
    pub fn price(&self, type_id: u32) -> Option<InsurancePrice> {
        self.prices.get(&type_id).copied()
    }

    /// The target client sends its computed floating-point premium, not a
    /// package index. Match its six locally constructed quotes before rounding
    /// the accepted charge to the authority's integer hundredths of ISK.
    pub fn package(&self, type_id: u32, quoted_isk: f64) -> Result<(u8, i64), InsuranceRejection> {
        let full = match self.price(type_id) {
            Some(InsurancePrice::Positive(v)) => v,
            Some(InsurancePrice::ExplicitZero) => return Err(InsuranceRejection::Ineligible),
            None => return Err(InsuranceRejection::UnknownPrice),
        };
        if !quoted_isk.is_finite() || quoted_isk <= 0.0 {
            return Err(InsuranceRejection::InvalidQuote);
        }
        let step = (full as f64 / 100.0) * 0.05;
        let mut value = step;
        for level in 0..6_u8 {
            let tolerance = 1e-9_f64.max(value.abs() * 1e-12);
            if (quoted_isk - value).abs() <= tolerance {
                let minor = (value * 100.0).round();
                if minor < 1.0 || minor > ((1_u64 << 53) - 1) as f64 {
                    return Err(InsuranceRejection::InvalidQuote);
                }
                return Ok((5 + level, minor as i64));
            }
            value += step;
        }
        Err(InsuranceRejection::InvalidQuote)
    }
}
