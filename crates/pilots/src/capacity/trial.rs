//! Four continuous minutes at the requested headcount. A pilot count can be
//! observed with either manual or automatic sizing. Only an automatic run
//! can teach the next startup what size to select.
use super::*;

pub(super) const SECONDS: u64 = 240;
/// Start.bat selects the three programs in the same binary directory.
/// A server-only performance change must invalidate a previous measurement
/// even when the pilot program and every owner option are unchanged.
pub(super) fn build_id(program: &str) -> Option<String> {
    let path = std::env::current_exe().ok()?;
    build_in(path.parent()?, program)
}

fn build_in(dir: &std::path::Path, program: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new()
        .chain_update(b"capacity-v3")
        .chain_update(program);
    for name in ["crucysian-server", "crucysian-market-server"] {
        let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        hash.update(crate::settings::digest_file(&exe).ok()?);
    }
    Some(crate::settings::hex(&hash.finalize()))
}

pub(super) fn best_path(grouped: bool) -> &'static str {
    if grouped {
        "runtime/pilots/observed-grouped.json"
    } else {
        "runtime/pilots/observed-spread.json"
    }
}

#[derive(Default, Clone, Serialize)]
pub struct Reading {
    pub grouped: bool,
    pub automatic: bool,
    pub waiting: &'static str,
    pub seconds: u64,
    pub required: u64,
    pub peak_cpu: u8,
    pub worst_p99: u64,
    pub station_wait_ms: u64,
    pub min_free: u64,
    pub visited: usize,
    pub grouped_record: Option<Observation>,
    pub spread_record: Option<Observation>,
}
impl Reading {
    pub(super) fn load(host: &Host, s: &Settings, build: &str) -> Self {
        let read = |clustered| {
            let other = Settings {
                clustered,
                ..s.clone()
            };
            Observation::read(best_path(clustered), host, &other, build)
        };
        Self {
            grouped: s.clustered,
            automatic: s.count == 0,
            waiting: "Starting",
            required: SECONDS,
            grouped_record: read(true),
            spread_record: read(false),
            ..Default::default()
        }
    }
    pub(super) fn update(&mut self, sample: Sample, visited: usize) {
        self.peak_cpu = self.peak_cpu.max(sample.busy);
        self.worst_p99 = self.worst_p99.max(sample.p99_ms);
        self.station_wait_ms = sample.queue_ms;
        if self.min_free == 0 || sample.available_mib < self.min_free {
            self.min_free = sample.available_mib;
        }
        self.visited = visited;
    }
    pub(super) fn save(&mut self, record: &Observation) -> bool {
        let place = if self.grouped {
            &mut self.grouped_record
        } else {
            &mut self.spread_record
        };
        if let Some(previous) = place
            && previous.time.abs_diff(record.time) < 30 * 86400
            && (previous.online > record.online
                || previous.online == record.online && previous.time.abs_diff(record.time) < 900)
        {
            return true;
        }
        if !record.write(best_path(self.grouped)) {
            return false;
        }
        *place = Some(record.clone());
        true
    }
}
impl Observation {
    pub(super) fn read(path: &str, host: &Host, s: &Settings, build: &str) -> Option<Self> {
        if build.is_empty() {
            return None;
        }
        let bytes = bounded(path, 2048).ok()?;
        let o: Self = serde_json::from_slice(&bytes).ok()?;
        (o.cores == host.threads
            && o.ram == host.ram_mib
            && o.seek_penalty == host.seek_penalty
            && o.profile == profile(s)
            && o.time.abs_diff(now()) < 30 * 86400
            && (1..=9999).contains(&o.online)
            && o.active <= o.online
            && o.active * 3 >= o.online * 2
            && o.systems > 0
            && o.systems <= o.online
            && o.busy <= 70
            && o.p99_ms <= LATENCY_LIMIT_MS
            && o.response_p99_ms <= SUSTAINED_MS
            && o.queue_p99_ms <= SUSTAINED_MS
            && o.flight.duration_ms >= SECONDS * 1000
            && o.flight.smooth()
            && o.build == build)
            .then_some(o)
    }
    pub(super) fn write(&self, path: &str) -> bool {
        !self.build.is_empty()
            && serde_json::to_vec(self).is_ok_and(|data| atomic(path, &data).is_ok())
    }
}
#[derive(Default)]
pub(super) struct Window {
    first: Option<Instant>,
    last: Option<Instant>,
    pub worst: Sample,
}
impl Window {
    pub(super) fn reset(&mut self) {
        *self = Default::default();
    }
    pub(super) fn push(&mut self, at: Instant, current: Sample) -> u64 {
        if self.first.is_none()
            || self.worst.online != current.online
            || self
                .last
                .is_some_and(|last| at.saturating_duration_since(last) > MAX_SAMPLE_GAP)
        {
            self.first = Some(at);
            self.worst = current;
            // The first server interval overlaps the run-up. Start counting
            // flight time once the population is known to be at the target.
            self.worst.flight = current.flight.map(|_| ticks::Flight::default());
        } else {
            let w = &mut self.worst;
            w.active = w.active.min(current.active);
            w.systems = w.systems.max(current.systems);
            w.available_mib = w.available_mib.min(current.available_mib);
            w.busy = w.busy.max(current.busy);
            w.p99_ms = w.p99_ms.max(current.p99_ms);
            w.queue_ms = w.queue_ms.max(current.queue_ms);
            w.calls = w.calls.saturating_add(current.calls);
            if let (Some(total), Some(batch)) = (&mut w.flight, current.flight) {
                total.add(batch);
            } else {
                w.flight = None;
            }
        }
        self.last = Some(at);
        at.saturating_duration_since(self.first.unwrap_or(at))
            .as_secs()
    }
    pub(super) fn ready(&self, seconds: u64) -> bool {
        seconds >= SECONDS && self.worst.calls >= self.worst.online.max(20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_expires_when_any_program_changes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = |name: &str| {
            dir.path()
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
        };
        let server = file("crucysian-server");
        let market = file("crucysian-market-server");
        std::fs::write(&server, "server A")?;
        let identity = |pilots| build_in(dir.path(), pilots);
        assert_eq!(identity("a"), None);
        std::fs::write(&market, "market A")?;
        let initial = identity("a");
        assert!(initial.is_some());
        assert_ne!(initial, identity("b"));
        std::fs::write(&server, "server B")?;
        assert_ne!(initial, identity("a"));
        std::fs::write(&server, "server A")?;
        assert_eq!(initial, identity("a"));
        std::fs::write(&market, "market B")?;
        assert_ne!(initial, identity("a"));
        Ok(())
    }
    #[test]
    fn sustained_means_no_sleep_gaps_or_quiet_tail_masking_busy_intervals() {
        let mut w = Window::default();
        let start = Instant::now();
        let ok = Sample {
            paused: false,
            online: 1000,
            active: 930,
            systems: 40,
            available_mib: 3000,
            busy: 22,
            p99_ms: 40,
            queue_ms: 5,
            queued: 15,
            calls: 40,
            errors: 0,
            travel: Default::default(),
            flight: Some(ticks::Flight {
                duration_ms: 5000,
                ticks: 200,
                pilot_ticks: 4500,
                ..Default::default()
            }),
        };
        for i in 0..=48 {
            let current = if i == 7 {
                Sample {
                    active: 802,
                    busy: 67,
                    p99_ms: 146,
                    systems: 100,
                    available_mib: 2020,
                    ..ok
                }
            } else {
                ok
            };
            let elapsed = w.push(start + Duration::from_secs(5 * i), current);
            assert_eq!(w.ready(elapsed), i == 48);
            assert_eq!(w.worst.flight.unwrap().duration_ms, i * 5000);
        }
        assert_eq!(
            (
                w.worst.active,
                w.worst.busy,
                w.worst.p99_ms,
                w.worst.systems,
                w.worst.available_mib
            ),
            (802, 67, 146, 100, 2020)
        );
        assert_eq!(w.push(start + Duration::from_secs(280), ok), 0);
        assert!(!w.ready(0));
        assert_eq!(w.push(start + Duration::from_secs(285), ok), 5);
        assert_eq!(
            w.push(
                start + Duration::from_secs(290),
                Sample { online: 999, ..ok }
            ),
            0
        );
    }
    #[test]
    fn an_idle_connection_cannot_pass_the_work_threshold() {
        let mut w = Window::default();
        let start = Instant::now();
        for i in 0..=50 {
            let elapsed = w.push(
                start + Duration::from_secs(i * 5),
                Sample {
                    online: 1000,
                    calls: 3,
                    ..Default::default()
                },
            );
            assert!(!w.ready(elapsed));
        }
    }
}
