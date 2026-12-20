//! A rolling request distribution for the dashboard and the sustained capacity
//! test. Each individual interval also has its own, separate spike limit.
use super::Histogram;
use crate::capacity::{LATENCY_LIMIT_MS, MAX_SAMPLE_GAP, Sample, WINDOW_LENGTH};
use serde::Serialize;
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Serialize)]
pub struct Summary {
    pub travel: super::travel::Travel,
    pub seconds: u64,
    pub calls: usize,
    pub late_calls: usize,
    pub p99_ms: u64,
    pub station_requests: usize,
    pub late_station: usize,
    pub station_wait_ms: u64,
}

struct Interval {
    travel: super::travel::Travel,
    start: Instant,
    end: Instant,
    replies: Vec<(usize, usize)>,
    station: Vec<(usize, usize)>,
}

#[derive(Default)]
pub struct Window {
    previous: Option<(Instant, usize)>,
    intervals: VecDeque<Interval>,
}

impl Window {
    pub fn observe(
        &mut self,
        now: Instant,
        target: usize,
        sample: Sample,
        replies: &mut Histogram,
        station: &mut Histogram,
    ) -> Option<Summary> {
        if target == 0
            || sample.online != target
            || sample.paused
            || sample.errors != 0
            || sample.active == 0
        {
            self.previous = None;
            self.intervals.clear();
            return None;
        }
        // Wait for two observations at the same population. The interval
        // that first reached the target also contains work during admission.
        let (start, count) = self.previous.replace((now, target))?;
        if count != target || now <= start || now.duration_since(start) > MAX_SAMPLE_GAP {
            self.intervals.clear();
            return None;
        }
        while self
            .intervals
            .front()
            .is_some_and(|i| now.duration_since(i.end) >= WINDOW_LENGTH)
        {
            self.intervals.pop_front();
        }
        self.intervals.push_back(Interval {
            travel: sample.travel,
            start,
            end: now,
            replies: std::mem::take(&mut replies.latest),
            station: std::mem::take(&mut station.latest),
        });
        // Give every request the same weight. A busy five seconds and a
        // quiet five seconds may have very different sample counts.
        let mut service = Histogram::default();
        let mut local = Histogram::default();
        let mut travel = super::travel::Travel::default();
        for i in &self.intervals {
            travel.merge(i.travel);
            for &(bin, n) in &i.replies {
                service.counts[bin] += n;
            }
            for &(bin, n) in &i.station {
                local.counts[bin] += n;
            }
        }
        let (calls, p99_ms) = service.percentile();
        let (station_requests, station_wait_ms) = local.percentile();
        let late = |h: &Histogram| h.counts[LATENCY_LIMIT_MS as usize..].iter().sum();
        (calls + station_requests > 0 || travel.all().attempts > 0).then(|| Summary {
            travel,
            seconds: now.duration_since(self.intervals[0].start).as_secs(),
            calls,
            late_calls: late(&service),
            p99_ms,
            station_requests,
            late_station: late(&local),
            station_wait_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Latencies;
    use std::time::Duration;

    #[test]
    fn raw_requests_drive_the_display_even_when_the_log_resets() {
        let start = Instant::now();
        let data = Latencies::default();
        let mut recent = Window::default();
        let mut log = Histogram::default();
        let mut station = Histogram::default();
        let s = Sample {
            online: 1000,
            active: 950,
            ..Sample::default()
        };
        let mut tick = |t, log: &mut Histogram| {
            data.take(log);
            data.queued(&mut station);
            recent.observe(start + Duration::from_secs(t), 1000, s, log, &mut station)
        };
        data.record("During admission", Duration::from_secs(2));
        assert!(tick(0, &mut log).is_none());
        for _ in 0..99 {
            data.record("Fast", Duration::from_millis(150));
        }
        data.local[150].store(3, std::sync::atomic::Ordering::Relaxed);
        let a = tick(5, &mut log).unwrap();
        assert_eq!(
            (a.calls, a.late_calls, a.station_requests, a.late_station),
            (99, 0, 3, 3)
        );
        assert_eq!(log.percentile(), (100, 150));
        log = Histogram::default();
        data.record("Slow", Duration::from_micros(150_001));
        let b = tick(10, &mut log).unwrap();
        assert_eq!(
            (
                b.seconds,
                b.calls,
                b.late_calls,
                b.p99_ms,
                b.station_wait_ms
            ),
            (10, 100, 1, 150, 151)
        );
        assert_eq!(log.percentile(), (1, 151));
        for t in (15..=240).step_by(5) {
            tick(t, &mut log).unwrap();
        }
        let c = tick(246, &mut log).unwrap();
        assert_eq!(
            (
                c.seconds,
                c.calls,
                c.late_calls,
                c.p99_ms,
                c.station_requests
            ),
            (241, 1, 1, 151, 0)
        );
        assert!(tick(251, &mut log).is_none());
    }

    #[test]
    fn a_pause_disconnect_population_change_or_gap_cannot_blend_two_runs() {
        let mut w = Window::default();
        let first = Instant::now();
        let base = Sample {
            online: 100,
            active: 90,
            ..Sample::default()
        };
        let mut observe = |t, n, s| {
            let mut log = Histogram::default();
            log.latest.push((0, 7));
            w.observe(
                first + Duration::from_secs(t),
                n,
                s,
                &mut log,
                &mut Histogram::default(),
            )
        };
        assert!(observe(0, 100, base).is_none());
        assert_eq!(observe(5, 100, base).unwrap().calls, 7);
        for (i, s) in [
            Sample {
                paused: true,
                ..base
            },
            Sample { online: 99, ..base },
            Sample { active: 0, ..base },
            Sample { errors: 1, ..base },
        ]
        .into_iter()
        .enumerate()
        {
            let t = i as u64 * 15 + 10;
            assert!(observe(t, 100, s).is_none());
            assert!(observe(t + 5, 100, base).is_none());
            assert_eq!(observe(t + 10, 100, base).unwrap().calls, 7);
        }
        assert!(observe(85, 100, base).is_none());
        assert_eq!(observe(90, 100, base).unwrap().seconds, 5);
        let reduced = Sample { online: 98, ..base };
        assert!(observe(95, 98, reduced).is_none());
        assert_eq!(observe(100, 98, reduced).unwrap().calls, 7);
    }
}
