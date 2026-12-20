//! Where a slow operation spent its time: each phase is timed, and an operation
//! that reaches the threshold logs one line naming every phase.
use std::time::{Duration, Instant};

/// An operation at or over this writes its phase split to the server log.
pub const SLOW_OPERATION: Duration = Duration::from_millis(2);

pub struct PhaseTimer {
    what: String,
    last: Instant,
    phases: Vec<(&'static str, Duration)>,
}
impl PhaseTimer {
    /// `what` names the operation and its subject, e.g. "dogma prepare for 90000001".
    pub fn start(what: String) -> Self {
        Self {
            what,
            last: Instant::now(),
            phases: Vec::with_capacity(8),
        }
    }
    /// Ends the current phase.
    pub fn mark(&mut self, phase: &'static str) {
        let now = Instant::now();
        self.phases.push((phase, now - self.last));
        self.last = now;
    }
    pub fn finish(self) {
        let total: Duration = self.phases.iter().map(|(_, t)| *t).sum();
        if total >= SLOW_OPERATION {
            #[cfg(feature = "day-test")]
            if !crate::space::exercise::PHASES.sample(total) {
                return;
            }
            let parts: Vec<String> = self
                .phases
                .iter()
                .map(|(phase, t)| format!("{phase} {:.2}", t.as_secs_f64() * 1000.0))
                .collect();
            eprintln!(
                "slow {}: {:.2} ms ({} ms)",
                self.what,
                total.as_secs_f64() * 1000.0,
                parts.join(", ")
            );
        }
    }
}
