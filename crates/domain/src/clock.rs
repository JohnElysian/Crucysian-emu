//! Actual wall-clock timestamps in the target's Windows FILETIME unit.
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "day-test")]
pub mod exercise;

/// Only the separately compiled, isolated day test has an alternate calendar.
/// Production and any uninitialised test process read the operating system.
#[inline]
pub fn calendar() -> SystemTime {
    #[cfg(feature = "day-test")]
    if let Some(time) = exercise::calendar() {
        return time;
    }
    SystemTime::now()
}

/// Convert a gameplay wait to scheduler time. Socket and watchdog deadlines
/// must never use this conversion.
#[inline]
pub fn game_wait(d: std::time::Duration) -> std::time::Duration {
    #[cfg(feature = "day-test")]
    {
        let now = std::time::Instant::now();
        if let Some(at) = exercise::after(now, d) {
            return at.saturating_duration_since(now);
        }
    }
    d
}

#[inline]
pub fn game_elapsed(start: std::time::Instant, end: std::time::Instant) -> Option<std::time::Duration> {
    #[cfg(feature = "day-test")]
    if let Some(span) = exercise::elapsed(start, end) {
        return Some(span);
    }
    end.checked_duration_since(start)
}

#[derive(Debug, thiserror::Error)]
pub enum ClockError {
    #[error("wall clock is before the Unix epoch")]
    BeforeUnixEpoch,
    #[error("wall clock exceeds the target's signed FILETIME range")]
    OutOfRange,
}

/// FILETIME units (100 ns). Every duration in filetime is built from these.
pub const FILETIME_SECOND: u64 = 10_000_000;
pub const FILETIME_MINUTE: u64 = 60 * FILETIME_SECOND;
pub const FILETIME_HOUR: u64 = 60 * FILETIME_MINUTE;
pub const FILETIME_DAY: u64 = 24 * FILETIME_HOUR;
/// Seconds from the FILETIME epoch (1601) to the Unix epoch.
const UNIX_EPOCH_SECONDS: u128 = 11_644_473_600;

/// The Unix second of a FILETIME.
pub fn unix_seconds(filetime: u64) -> i64 {
    (filetime / FILETIME_SECOND) as i64 - UNIX_EPOCH_SECONDS as i64
}

pub fn filetime_now() -> Result<u64, ClockError> {
    let elapsed = calendar()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ClockError::BeforeUnixEpoch)?;
    let value = (u128::from(elapsed.as_secs()) + UNIX_EPOCH_SECONDS) * u128::from(FILETIME_SECOND)
        + u128::from(elapsed.subsec_nanos() / 100);
    if !(1..=i64::MAX as u128).contains(&value) {
        return Err(ClockError::OutOfRange);
    }
    Ok(value as u64)
}
