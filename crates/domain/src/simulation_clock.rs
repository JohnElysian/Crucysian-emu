//! Process-monotonic simulation clock, policy v1.
//!
//! Epoch and restart catch-up are explicit authority policy: the storage owner
//! persists max(wallclock at boot, last committed sim time) before constructing
//! this clock. This is not an alias for wallclock and is not yet a wire clock.
use std::time::Instant;

pub const SIM_CLOCK_POLICY_VERSION: u32 = 1;
const TICKS_PER_SECOND: u128 = 10_000_000;
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SimClockError {
    #[error("simulation clock anchor must be positive")]
    InvalidAnchor,
    #[error("simulation clock sample predates its process anchor")]
    BeforeAnchor,
    #[error("simulation clock exceeds its supported range")]
    Overflow,
}
/// One process incarnation, driven only by `Instant` after its durable anchor.
#[derive(Clone, Debug)]
pub struct SimulationClock {
    anchor: i64,
    started: Instant,
}
impl SimulationClock {
    pub fn new(durable_anchor: i64) -> Result<Self, SimClockError> {
        if durable_anchor <= 0 {
            return Err(SimClockError::InvalidAnchor);
        }
        Ok(Self {
            anchor: durable_anchor,
            started: Instant::now(),
        })
    }
    pub fn anchor(&self) -> i64 {
        self.anchor
    }
    pub fn now(&self) -> Result<i64, SimClockError> {
        self.at(Instant::now())
    }
    /// The monotonic instant this clock reads `at` (the inverse of `now`), for
    /// waking at a simulation time. Times before the anchor read as its start; None
    /// beyond `Instant`'s range.
    pub fn instant_at(&self, at: i64) -> Option<Instant> {
        const PER_SECOND: u64 = TICKS_PER_SECOND as u64;
        let ticks = u64::try_from(at.saturating_sub(self.anchor)).unwrap_or(0);
        let elapsed = std::time::Duration::from_secs(ticks / PER_SECOND)
            + std::time::Duration::from_nanos(ticks % PER_SECOND * 100);
        #[cfg(feature = "day-test")]
        if let Some(when) = crate::clock::exercise::after(self.started, elapsed) {
            return Some(when);
        }
        self.started.checked_add(elapsed)
    }
    fn at(&self, now: Instant) -> Result<i64, SimClockError> {
        let elapsed = crate::clock::game_elapsed(self.started, now)
            .ok_or(SimClockError::BeforeAnchor)?;
        let ticks = u128::from(elapsed.as_secs())
            .checked_mul(TICKS_PER_SECOND)
            .and_then(|v| v.checked_add(u128::from(elapsed.subsec_nanos() / 100)))
            .ok_or(SimClockError::Overflow)?;
        let ticks = i64::try_from(ticks).map_err(|_| SimClockError::Overflow)?;
        self.anchor
            .checked_add(ticks)
            .ok_or(SimClockError::Overflow)
    }
}
/// `last_committed` may be zero only when the clock authority has never run.
pub fn boot_anchor(wall_filetime: i64, last_committed: i64) -> Result<i64, SimClockError> {
    if wall_filetime <= 0 || last_committed < 0 {
        return Err(SimClockError::InvalidAnchor);
    }
    Ok(wall_filetime.max(last_committed))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn durable_restart_never_reverses_and_process_time_uses_monotonic_ticks() {
        assert_eq!(boot_anchor(1000, 1200), Ok(1200));
        assert_eq!(boot_anchor(1300, 1200), Ok(1300));
        assert!(boot_anchor(0, 0).is_err());
        let clock = SimulationClock::new(1000).unwrap();
        assert_eq!(
            clock.at(clock.started + Duration::from_millis(2)).unwrap(),
            21_000
        );
        assert_eq!(
            clock.at(clock.started + Duration::from_nanos(99)).unwrap(),
            1000
        );
        assert!(
            SimulationClock::new(i64::MAX)
                .unwrap()
                .at(clock.started + Duration::from_secs(1))
                .is_err()
        );
        // A simulation time maps back to the instant the clock reads it at.
        let later = clock.instant_at(21_000 + 25_000_000).unwrap();
        assert_eq!(later - clock.started, Duration::from_millis(2_502));
        assert_eq!(clock.at(later).unwrap(), 21_000 + 25_000_000);
        assert_eq!(clock.instant_at(0), Some(clock.started));
    }
}
