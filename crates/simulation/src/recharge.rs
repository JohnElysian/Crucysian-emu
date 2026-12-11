//! Lazy recharge from a single validated simulation-time sample.
//!
//! The caller supplies timestamps in one consistent simulation-clock domain.
//! This type deliberately does not convert wallclock, FILETIME or Unix time.

/// A simulation-clock count in 100 ns units. Its epoch and lifecycle are
/// established by the caller; values from different clocks must not be mixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SimTime100ns(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum RechargeError {
    #[error("recharge values and capacity must be finite and nonnegative")]
    InvalidValue,
    #[error("recharge duration must be finite and positive")]
    InvalidDuration,
    #[error("a parameter change cannot precede its source sample")]
    BackwardChange,
    #[error("recharge evaluation produced a nonfinite result")]
    NonFiniteResult,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RechargeParameters {
    capacity: f64,
    recharge_millis: f64,
}
impl RechargeParameters {
    pub fn new(capacity: f64, recharge_millis: f64) -> Result<Self, RechargeError> {
        if !capacity.is_finite() || capacity < 0.0 {
            return Err(RechargeError::InvalidValue);
        }
        if !recharge_millis.is_finite() || recharge_millis <= 0.0 {
            return Err(RechargeError::InvalidDuration);
        }
        Ok(Self {
            capacity,
            recharge_millis,
        })
    }
    pub fn capacity(self) -> f64 {
        self.capacity
    }
    pub fn recharge_millis(self) -> f64 {
        self.recharge_millis
    }
}

/// The represented state is immutable between explicit parameter replacements.
/// No per-tick work is scheduled. Above-capacity values remain above capacity
/// until the source-derived decay brings them toward it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChargedSample {
    value: f64,
    at: SimTime100ns,
    parameters: RechargeParameters,
}
impl ChargedSample {
    pub fn new(
        value: f64,
        at: SimTime100ns,
        parameters: RechargeParameters,
    ) -> Result<Self, RechargeError> {
        if !value.is_finite() || value < 0.0 {
            return Err(RechargeError::InvalidValue);
        }
        Ok(Self {
            value,
            at,
            parameters,
        })
    }
    pub fn sample_value(self) -> f64 {
        self.value
    }
    pub fn sample_time(self) -> SimTime100ns {
        self.at
    }
    pub fn parameters(self) -> RechargeParameters {
        self.parameters
    }

    /// Evaluate at a simulation time. The target treats earlier query times
    /// as zero elapsed; a zero capacity returns zero even at/before the sample.
    pub fn value_at(self, now: SimTime100ns) -> Result<f64, RechargeError> {
        let cap = self.parameters.capacity;
        if cap == 0.0 {
            return Ok(0.0);
        }
        if now <= self.at || self.value == cap {
            return Ok(self.value);
        }
        let ticks = i128::from(now.0) - i128::from(self.at.0);
        let elapsed_ms = ticks as f64 / 10_000.0;
        // Divide before multiplying by five, so a tiny positive recharge
        // does not underflow in an intermediate recharge/5 calculation.
        let exponent = (elapsed_ms / self.parameters.recharge_millis) * 5.0;
        let old_root = self.value.sqrt();
        let cap_root = cap.sqrt();
        // Choose the endpoint with the smaller increment: this retains short
        // intervals and avoids cancellation near the equilibrium endpoint.
        let root = if exponent <= std::f64::consts::LN_2 {
            let gain = -(-exponent).exp_m1();
            old_root + (cap_root - old_root) * gain
        } else {
            let decay = (-exponent).exp();
            cap_root + (old_root - cap_root) * decay
        };
        let low = self.value.min(cap);
        let high = self.value.max(cap);
        if root <= old_root.min(cap_root) {
            return Ok(low);
        }
        if root >= old_root.max(cap_root) {
            return Ok(high);
        }
        let value = root * root;
        if !value.is_finite() {
            return Err(RechargeError::NonFiniteResult);
        }
        // Only guard floating-point endpoint rounding; this is not a clamp to
        // capacity, which would incorrectly erase an above-capacity sample.
        Ok(value.clamp(low, high))
    }

    /// Settle under the old parameters, then atomically replace them at the
    /// effective simulation time. Failed or backward changes leave self intact.
    pub fn replace_parameters(
        &mut self,
        at: SimTime100ns,
        parameters: RechargeParameters,
    ) -> Result<(), RechargeError> {
        if at < self.at {
            return Err(RechargeError::BackwardChange);
        }
        let value = self.value_at(at)?;
        *self = Self::new(value, at, parameters)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-12 * b.abs().max(1.0), "{a} != {b}");
    }

    #[test]
    fn source_formula_and_time_boundaries() -> Result<(), RechargeError> {
        let params = RechargeParameters::new(100.0, 2000.0)?;
        let sample = ChargedSample::new(25.0, SimTime100ns(10), params)?;
        assert_eq!(sample.value_at(SimTime100ns(9))?, 25.0);
        assert_eq!(sample.value_at(SimTime100ns(10))?, 25.0);
        let expected = (1.0 + (0.5 - 1.0) * (-1.0f64).exp()).powi(2) * 100.0;
        close(sample.value_at(SimTime100ns(4_000_010))?, expected);
        let halfway_time = SimTime100ns(2_000_010);
        let halfway = ChargedSample::new(sample.value_at(halfway_time)?, halfway_time, params)?;
        close(halfway.value_at(SimTime100ns(4_000_010))?, expected);
        let zero = ChargedSample::new(25.0, SimTime100ns(10), RechargeParameters::new(0.0, 1.0)?)?;
        assert_eq!(zero.value_at(SimTime100ns(0))?, 0.0);
        Ok(())
    }

    #[test]
    fn above_capacity_and_extreme_values_stay_finite() -> Result<(), RechargeError> {
        let params = RechargeParameters::new(100.0, 2000.0)?;
        let sample = ChargedSample::new(400.0, SimTime100ns(0), params)?;
        let mid = sample.value_at(SimTime100ns(4_000_000))?;
        assert!(mid > 100.0 && mid < 400.0);
        assert_eq!(sample.value_at(SimTime100ns(i64::MAX))?, 100.0);
        let tiny = f64::from_bits(1);
        let falling = ChargedSample::new(
            f64::MAX,
            SimTime100ns(0),
            RechargeParameters::new(tiny, 2000.0)?,
        )?;
        let rising = ChargedSample::new(
            tiny,
            SimTime100ns(0),
            RechargeParameters::new(f64::MAX, 2000.0)?,
        )?;
        close(
            falling.value_at(SimTime100ns(4_000_000))?,
            f64::MAX * (-2.0f64).exp(),
        );
        close(
            rising.value_at(SimTime100ns(4_000_000))?,
            f64::MAX * (1.0 - (-1.0f64).exp()).powi(2),
        );
        for (old, cap, recharge) in [
            (f64::MAX, tiny, 1000.0),
            (tiny, f64::MAX, 1000.0),
            (0.0, f64::MAX, tiny),
        ] {
            let sample = ChargedSample::new(
                old,
                SimTime100ns(i64::MIN),
                RechargeParameters::new(cap, recharge)?,
            )?;
            let value = sample.value_at(SimTime100ns(i64::MAX))?;
            assert!(value.is_finite() && value >= old.min(cap) && value <= old.max(cap));
            assert_eq!(value, cap);
        }
        Ok(())
    }

    #[test]
    fn change_settles_old_curve_and_failed_change_is_atomic() -> Result<(), RechargeError> {
        let original = RechargeParameters::new(100.0, 2000.0)?;
        let replacement = RechargeParameters::new(200.0, 1000.0)?;
        let mut sample = ChargedSample::new(25.0, SimTime100ns(0), original)?;
        let settled = sample.value_at(SimTime100ns(4_000_000))?;
        sample.replace_parameters(SimTime100ns(4_000_000), replacement)?;
        assert_eq!(sample.sample_value(), settled);
        assert_eq!(sample.value_at(SimTime100ns(4_000_000))?, settled);
        let expected =
            (200.0f64.sqrt() + (settled.sqrt() - 200.0f64.sqrt()) * (-1.0f64).exp()).powi(2);
        close(sample.value_at(SimTime100ns(6_000_000))?, expected);
        let before = sample;
        assert_eq!(
            sample.replace_parameters(SimTime100ns(3), original),
            Err(RechargeError::BackwardChange)
        );
        assert_eq!(sample, before);
        assert_eq!(
            RechargeParameters::new(1.0, 0.0),
            Err(RechargeError::InvalidDuration)
        );
        assert_eq!(
            ChargedSample::new(f64::NAN, SimTime100ns(0), original),
            Err(RechargeError::InvalidValue)
        );
        Ok(())
    }
}
