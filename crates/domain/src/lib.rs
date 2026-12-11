//! Shared identities and clocks. Wire formats belong in the protocol crate.
pub mod limits;
pub mod clock;
pub mod ids;
pub mod compatibility;
pub mod flags;
pub mod insurance;
pub mod name_search;
pub mod reprocessing;
pub mod roles;
pub mod security;
pub mod simulation_clock;
pub mod skills;
pub mod text;

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ValueError {
    #[error("an authority ID must be between 1 and SQLite's signed 64-bit maximum")]
    InvalidId,
    #[error("coordinate components must be finite")]
    NonFinitePosition,
}

macro_rules! authority_id {
    ($($name:ident),+ $(,)?) => {$ (
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "u64", into = "u64")]
        pub struct $name(NonZeroU64);
        impl $name {
            pub fn new(value: u64) -> Result<Self, ValueError> {
                if value > i64::MAX as u64 { return Err(ValueError::InvalidId); }
                NonZeroU64::new(value).map(Self).ok_or(ValueError::InvalidId)
            }
            pub const fn get(self) -> u64 { self.0.get() }
        }
        impl TryFrom<u64> for $name {
            type Error = ValueError;
            fn try_from(value: u64) -> Result<Self, Self::Error> { Self::new(value) }
        }
        impl From<$name> for u64 { fn from(value: $name) -> Self { value.get() } }
    )+};
}
authority_id!(AccountId, CharacterId, ItemId, SystemId, StationId, TypeId);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "[f64; 3]", into = "[f64; 3]")]
pub struct Position([f64; 3]);
impl Position {
    pub fn new(x: f64, y: f64, z: f64) -> Result<Self, ValueError> {
        let coordinates = [x, y, z];
        if coordinates.iter().all(|v| v.is_finite()) {
            Ok(Self(coordinates))
        } else {
            Err(ValueError::NonFinitePosition)
        }
    }
    pub const fn coordinates(self) -> [f64; 3] {
        self.0
    }
}
impl TryFrom<[f64; 3]> for Position {
    type Error = ValueError;
    fn try_from(v: [f64; 3]) -> Result<Self, Self::Error> {
        Self::new(v[0], v[1], v[2])
    }
}
impl From<Position> for [f64; 3] {
    fn from(v: Position) -> Self {
        v.0
    }
}

/// Persisted Unix milliseconds. Conversion to the client clock is a wire concern.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnixMillis(pub i64);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authority_values_reject_unrepresentable_state() {
        for value in [0, i64::MAX as u64 + 1, u64::MAX] {
            assert_eq!(ItemId::new(value), Err(ValueError::InvalidId));
        }
        assert_eq!(ItemId::new(i64::MAX as u64).unwrap().get(), i64::MAX as u64);
        assert!(Position::new(f64::NAN, 0.0, 0.0).is_err());
        assert!(Position::new(0.0, f64::INFINITY, 0.0).is_err());
    }
}
pub mod character_names;
