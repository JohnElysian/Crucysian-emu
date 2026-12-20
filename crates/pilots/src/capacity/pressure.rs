//! Separate startup pacing from overload at a stable population. A short
//! checkpoint spike should neither send everyone home nor teach a larger
//! startup count. Readings arrive about once every five seconds.
use super::{Duration, Instant, LATENCY_LIMIT_MS, MAX_SAMPLE_GAP, Sample};

// On a mechanical drive each log reuse can stall station work for a
// second or more, with healthy samples between stalls. Three separate
// episodes in eight minutes warrant the same reduction as a backlog.
const EPISODE_GAP: Duration = Duration::from_secs(60);
const HISTORY: Duration = Duration::from_secs(8 * 60);

#[derive(Default)]
pub(super) struct Sustained {
    last: Option<(Instant, usize)>,
    slow: u16,
    missed: u16,
    multi_second: u16,
    episodes: [Option<Instant>; 2],
    next_growth: Option<Instant>,
}

impl Sustained {
    pub(super) fn can_grow(&self, now: Instant) -> bool {
        self.next_growth.is_none_or(|at| now >= at)
    }

    fn repeated_stall(&mut self, now: Instant, delay_ms: u64) -> bool {
        if delay_ms < 1000
            || self.episodes[1].is_some_and(|t| now.saturating_duration_since(t) < EPISODE_GAP)
        {
            return false;
        }
        let recent = |t| now.saturating_duration_since(t) <= HISTORY;
        let third = self.episodes[0].is_some_and(recent);
        if self.episodes[1].is_some_and(recent) {
            // A quiet four minutes can still qualify for a reading. Do
            // not grow right back into a pattern of slow service.
            let next = now + HISTORY;
            self.next_growth = Some(self.next_growth.map_or(next, |old| old.max(next)));
        }
        self.episodes = [self.episodes[1], Some(now)];
        third
    }

    pub(super) fn observe(
        &mut self,
        now: Instant,
        target: usize,
        reserve: u64,
        s: Sample,
    ) -> Option<usize> {
        if s.paused || target <= 1 || s.online != target {
            self.last = None;
            return None;
        }
        if self.last.is_none_or(|(at, size)| {
            size != target || now.saturating_duration_since(at) > MAX_SAMPLE_GAP
        }) {
            self.slow = 0;
            self.missed = 0;
            self.multi_second = 0;
            self.episodes = [None; 2];
        }
        self.last = Some((now, target));
        let late = s.flight.is_some_and(|f| f.missed > 0);
        let reply = if s.calls >= 8 { s.p99_ms } else { 0 };
        let queue = if s.queued >= 8 { s.queue_ms } else { 0 };
        let delay = reply.max(queue);
        let loaded = s.available_mib < reserve
            || s.busy >= 83
            || delay > LATENCY_LIMIT_MS
            || s.travel.all().busy > 0
            || s.flight.is_some_and(|f| f.ticks > 0 && !f.smooth());
        // A single disk episode can leave travel and station work waiting
        // several seconds for consecutive intervals while flight stays on
        // time. Count each interval just once even when both queues stall.
        self.slow = ((self.slow << 1) | u16::from(loaded)) & 0xfff;
        self.missed = ((self.missed << 1) | u16::from(late)) & 0xfff;
        self.multi_second = ((self.multi_second << 1) | u16::from(delay >= 2000)) & 0xfff;
        if !self.repeated_stall(now, delay)
            && self.missed.count_ones() < 3
            && self.multi_second.count_ones() < 3
            && self.slow.count_ones() < 8
        {
            return None;
        }
        self.last = None;
        // The next good four minutes may certify a lower size. Require
        // further headroom before growing back into the same bottleneck.
        self.next_growth = Some(now + Duration::from_secs(15 * 60));
        Some(target - target.div_ceil(10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::ticks::Flight;
    fn normal() -> Sample {
        Sample {
            online: 1500,
            active: 1490,
            available_mib: 3000,
            busy: 30,
            calls: 800,
            queued: 180,
            p99_ms: 15,
            queue_ms: 2,
            ..Default::default()
        }
    }
    #[test]
    fn ordinary_disk_spikes_and_pauses_are_distinct_from_persistent_backlog() {
        let start = Instant::now();
        let mut state = Sustained::default();
        let bad = Sample {
            queue_ms: 1800,
            ..normal()
        };
        let at = |i: u64| start + Duration::from_secs(5 * i);
        for i in 0..20 {
            let reading = if i < 7 { bad } else { normal() };
            assert_eq!(state.observe(at(i), 1500, 1000, reading), None);
        }
        for i in 20..27 {
            assert_eq!(state.observe(at(i), 1500, 1000, bad), None);
        }
        assert_eq!(
            state.observe(
                at(27),
                1500,
                1000,
                Sample {
                    paused: true,
                    ..bad
                }
            ),
            None
        );
        for i in 28..35 {
            assert_eq!(state.observe(at(i), 1500, 1000, bad), None);
        }
        assert_eq!(state.observe(at(35), 1500, 1000, bad), Some(1350));
        assert!(!state.can_grow(at(210)) && state.can_grow(at(215)));
        // The old headcount can remain online until all its returns finish.
        for i in 36..58 {
            assert_eq!(state.observe(at(i), 1350, 1000, bad), None);
        }
    }
    #[test]
    fn gaps_reset_the_evidence_and_repeated_missed_deadlines_act_early() {
        let start = Instant::now();
        let mut state = Sustained::default();
        let mut late = normal();
        late.flight = Some(Flight {
            ticks: 340,
            pilot_ticks: 7400,
            missed: 1,
            ..Default::default()
        });
        for i in [0, 5, 30, 35] {
            assert_eq!(
                state.observe(start + Duration::from_secs(i), 1500, 1000, late),
                None
            );
        }
        assert_eq!(
            state.observe(start + Duration::from_secs(40), 1500, 1000, late),
            Some(1350)
        );
    }
    #[test]
    fn multi_second_backlogs_are_detected_while_simulation_is_healthy() {
        let start = Instant::now();
        for (online, values) in [
            (2000, [1200, 2730, 2340, 3240]),
            (2500, [18, 3510, 3840, 5050]),
        ] {
            let mut state = Sustained::default();
            for (i, queue_ms) in values.into_iter().enumerate() {
                let sample = Sample {
                    online,
                    active: online - 30,
                    queue_ms,
                    ..normal()
                };
                let at = start + Duration::from_secs(i as u64 * 5);
                assert_eq!(
                    state.observe(at, online, 1000, sample),
                    (i == 3).then_some(online * 9 / 10)
                );
            }
        }
    }

    #[test]
    fn sparse_or_interrupted_multi_second_readings_do_not_count_as_a_backlog() {
        let start = Instant::now();
        let mut state = Sustained::default();
        let at = |i: u64| start + Duration::from_secs(i * 5);
        for i in 0..31 {
            let sample = Sample {
                queued: if i < 5 { 7 } else { 80 },
                queue_ms: if i <= 6 || i == 8 || i == 9 || i == 25 {
                    2400
                } else {
                    5
                },
                paused: i == 7,
                ..normal()
            };
            assert_eq!(state.observe(at(i), 1500, 1000, sample), None);
        }
        let slow = Sample {
            p99_ms: 2050,
            queue_ms: 4000,
            ..normal()
        };
        assert_eq!(state.observe(at(31), 1500, 1000, slow), None);
        assert_eq!(state.observe(at(32), 1500, 1000, slow), Some(1350));
    }

    #[test]
    fn spaced_disk_stalls_are_visible_even_with_clean_minutes_between_them() {
        let start = Instant::now();
        let mut state = Sustained::default();
        // Rounded sample times and queue p99 from the 2,500-pilot HDD run.
        for seconds in (0..=455).step_by(5) {
            let now = start + Duration::from_secs(seconds);
            let queue_ms = match seconds {
                155 => 2830,
                290 => 3590,
                455 => 3640,
                _ => 1,
            };
            let sample = Sample {
                online: 2500,
                active: 2460,
                queue_ms,
                ..normal()
            };
            assert_eq!(
                state.observe(now, 2500, 1000, sample),
                (seconds == 455).then_some(2250)
            );
            assert_eq!(state.can_grow(now), seconds < 290);
        }
        assert!(!state.can_grow(start + Duration::from_secs(1354)));
        assert!(state.can_grow(start + Duration::from_secs(1355)));
    }

    #[test]
    fn one_burst_or_scattered_outliers_cannot_cut_the_population() {
        let start = Instant::now();
        let mut state = Sustained::default();
        for seconds in (0..=1800).step_by(5) {
            let now = start + Duration::from_secs(seconds);
            let sample = match seconds % 600 {
                0 | 5 | 10 => Sample {
                    p99_ms: 1180,
                    ..normal()
                },
                100 | 200 => Sample {
                    p99_ms: 1700,
                    calls: 7,
                    ..normal()
                },
                250 | 350 => Sample {
                    queue_ms: 1200,
                    queued: 1,
                    ..normal()
                },
                400 | 500 => Sample {
                    queue_ms: 999,
                    ..normal()
                },
                _ => normal(),
            };
            assert_eq!(state.observe(now, 1500, 1000, sample), None);
            assert!(state.can_grow(now));
        }
    }

    #[test]
    fn separate_targets_and_an_owner_pause_break_an_episode_sequence() {
        let start = Instant::now();
        let mut state = Sustained::default();
        for seconds in (0..=610).step_by(5) {
            let now = start + Duration::from_secs(seconds);
            let online = if seconds < 205 { 1500 } else { 1600 };
            let sample = Sample {
                online,
                paused: seconds == 410,
                queue_ms: if seconds % 100 == 0 && seconds > 0 {
                    1000
                } else {
                    2
                },
                ..normal()
            };
            assert_eq!(state.observe(now, online, 1000, sample), None);
        }
        assert!(state.can_grow(start + Duration::from_secs(1080)));
    }
}
