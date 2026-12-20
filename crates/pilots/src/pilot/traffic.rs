//! Emergency relief for settlement traffic. The monitor is the sole writer.
//! A pilot can recover on its own clock even if no trips complete in the hold.
use crate::{capacity::Sample, identity::mix, inventory::Fit, sight::Sight};
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

const DRAIN_MS: u64 = 25_000;
const RAMP_MS: u64 = 35_000;

pub(super) fn urgent(
    fit: &Fit,
    returning: bool,
    space: Option<&Sight>,
    safe_until: u64,
    at: u64,
) -> bool {
    fit.ty == 670
        || fit.damaged
        || returning
        || space.is_some_and(|s| {
            safe_until > at
                || !s.incoming.is_empty()
                || s.aggressor.is_some_and(|(_, t)| at.saturating_sub(t) < 8)
        })
}

pub(crate) struct Traffic {
    origin: Instant,
    resume_ms: AtomicU64,
}

impl Default for Traffic {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            resume_ms: AtomicU64::new(0),
        }
    }
}

fn stalled(s: Sample) -> bool {
    let trips = s.travel.all();
    // Normal jumps include playback. Require corroborating station waits
    // or an outright refusal storm (a frozen queue may report no samples).
    let queue = s.queued >= 8 && s.queue_ms >= 2_000;
    queue && (trips.busy >= 3 || trips.over_5s >= 3)
        || s.queued >= 8 && s.queue_ms >= 10_000
        || trips.busy >= 12 && trips.busy.saturating_mul(4) >= trips.attempts
}

impl Traffic {
    fn millis(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_millis() as u64
    }

    pub(crate) fn observe(&self, now: Instant, sample: Sample) -> Option<&'static str> {
        let ms = self.millis(now);
        let mut resume = self.resume_ms.load(Relaxed);
        if !sample.paused && stalled(sample) {
            resume = ms + DRAIN_MS;
            self.resume_ms.store(resume, Relaxed);
        }
        if resume == 0 {
            None
        } else if ms < resume {
            Some("Letting station and travel queues clear")
        } else if ms < resume + RAMP_MS {
            Some("Resuming routine trips gradually")
        } else {
            self.resume_ms.store(0, Relaxed);
            None
        }
    }

    pub(crate) fn held(&self, slot: usize) -> bool {
        let resume = self.resume_ms.load(Relaxed);
        resume != 0 && self.held_at(slot, resume, Instant::now())
    }

    fn held_at(&self, slot: usize, resume: u64, now: Instant) -> bool {
        // Rotate the first pilots to resume between incidents.
        self.millis(now) < resume + mix(slot as u64 ^ resume) % RAMP_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn storm() -> Sample {
        let mut s = Sample::default();
        s.travel.jump.attempts = 48;
        s.travel.jump.busy = 12;
        s
    }

    #[test]
    fn priority_tracks_recall_damage_and_new_threats_each_turn() {
        let mut sight = Sight::default();
        let mut fit = Fit::default();
        assert!(!urgent(&fit, false, Some(&sight), 0, 50));
        assert!(urgent(&fit, true, Some(&sight), 0, 50));
        assert!(urgent(&fit, false, Some(&sight), 51, 50));
        sight.incoming.insert(1234);
        assert!(urgent(&fit, false, Some(&sight), 0, 50));
        sight.incoming.clear();
        sight.aggressor = Some((1234, 50));
        assert!(urgent(&fit, false, Some(&sight), 0, 57));
        assert!(!urgent(&fit, false, Some(&sight), 0, 58));
        fit.damaged = true;
        assert!(urgent(&fit, false, None, 0, 58));
        fit.damaged = false;
        fit.ty = 670;
        assert!(urgent(&fit, false, None, 0, 58));
    }

    #[test]
    fn ordinary_warnings_and_slow_jump_playback_do_not_stop_work() {
        let mut s = storm();
        s.travel.jump.attempts += 1;
        s.travel.jump.over_5s = 12;
        s.busy = 95;
        s.queued = 32;
        s.queue_ms = 1_999;
        assert!(!stalled(s));
        s.queue_ms = 2_000;
        assert!(stalled(s));
        s.travel = Default::default();
        assert!(!stalled(s));
        s.queue_ms = 64_000;
        assert!(stalled(s));
        s.queued = 1;
        assert!(!stalled(s));
    }

    #[test]
    fn even_without_new_observations_all_slots_resume_in_stages() {
        let traffic = Traffic::default();
        let at = |ms| traffic.origin + Duration::from_millis(ms);
        assert!(!traffic.held(1));
        assert!(traffic.observe(at(0), storm()).is_some());
        let resume = traffic.resume_ms.load(Relaxed);
        let held = |ms| {
            (1..=1628)
                .filter(|&slot| traffic.held_at(slot, resume, at(ms)))
                .count()
        };
        assert_eq!(held(DRAIN_MS - 1), 1628);
        let middle = held(DRAIN_MS + RAMP_MS / 2);
        assert!((700..950).contains(&middle));
        for second in 0..RAMP_MS / 1000 {
            let start = DRAIN_MS + 1000 * second;
            let released = held(start - 1) - held(start + 999);
            assert!((1..80).contains(&released));
        }
        assert_eq!(held(DRAIN_MS + RAMP_MS), 0);
        assert!(traffic.observe(at(60_000), Sample::default()).is_none());
        assert!(!traffic.held(1));
    }

    #[test]
    fn only_new_stalls_restart_the_drain() {
        let traffic = Traffic::default();
        let at = |seconds| traffic.origin + Duration::from_secs(seconds);
        let mut paused = storm();
        paused.paused = true;
        assert!(traffic.observe(at(0), paused).is_none());
        assert!(traffic.observe(at(0), storm()).is_some());
        assert!(traffic.observe(at(30), storm()).is_some());
        let resume = traffic.resume_ms.load(Relaxed);
        assert_eq!(resume, 55_000);
        for t in (35..90).step_by(5) {
            assert!(traffic.observe(at(t), Sample::default()).is_some());
            assert_eq!(traffic.resume_ms.load(Relaxed), resume);
        }
        assert!(traffic.observe(at(90), Sample::default()).is_none());
    }
}
