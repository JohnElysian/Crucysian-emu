//! Size the whole population, admit it gradually, then learn from real
//! sessions. A synthetic timing and a sustained run are deliberately distinct.
mod observers;
mod pressure;
mod probe;
pub(crate) mod ticks;
mod trial;
use crate::{
    settings::{Settings, atomic, bounded, now},
    windows::Host,
};
use probe::Speeds;
pub(crate) use probe::speed;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
pub use trial::Reading;
pub(crate) const LATENCY_LIMIT_MS: u64 = 150;
const SUSTAINED_MS: u64 = 50;
pub(crate) const MAX_SAMPLE_GAP: Duration = Duration::from_secs(12);
pub(crate) const WINDOW_LENGTH: Duration = Duration::from_secs(trial::SECONDS);

fn record_path(clustered: bool) -> &'static str {
    if clustered {
        "runtime/pilots/capacity-clustered.json"
    } else {
        "runtime/pilots/capacity-spread.json"
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Observation {
    time: u64,
    cores: usize,
    ram: u64,
    #[serde(default)]
    seek_penalty: Option<bool>,
    profile: String,
    online: usize,
    active: usize,
    systems: usize,
    available_mib: u64,
    busy: u8,
    p99_ms: u64,
    response_p99_ms: u64,
    queue_p99_ms: u64,
    flight: ticks::Flight,
    build: String,
}
// Workload comparisons must follow new settings automatically. Only the
// population selector and options that cannot run are outside the profile.
fn profile(s: &Settings) -> String {
    use sha2::{Digest, Sha256};
    let mut workload = s.clone();
    workload.enabled = true;
    workload.count = 0;
    if !s.local_chat {
        workload.chat_minutes = 0;
    }
    if !s.ai {
        workload.model.clear();
        workload.ai_minutes = 0;
        workload.daily_cents = 0;
    }
    let bytes = serde_json::to_vec(&workload).expect("primitive pilot settings");
    crate::settings::hex(&Sha256::digest(bytes))
}
fn memory_reserve(ram: u64) -> u64 {
    (ram / 4).clamp(1536, 4096)
}
/// Reopening Setup estimates the total for the next launch. Account for
/// the current population exactly once, without borrowing memory used by
/// the human client, increasing the launch budget or overriding pressure.
pub(crate) fn sizing_memory(free: u64, ram: u64, live: Option<&crate::ipc::Summary>) -> u64 {
    let Some(live) = live else { return free };
    if live.online == 0 || free <= memory_reserve(ram) {
        return free;
    }
    let lost = live.launch_free_mib.min(ram).saturating_sub(free);
    free + lost.min(live.private_resident_mib.unwrap_or(0))
}
fn memory_limit(free: u64, ram: u64, clustered: bool) -> usize {
    // At 1,500 to 2,500 grouped clients the highest combined private
    // working sets, less the 320 MiB base below, cost 0.52 to 0.62 MiB
    // per pilot. Allow 1.25 MiB and double it for dispersed systems
    // until a comparable observation is available for that workload.
    let left = free.saturating_sub(memory_reserve(ram)).saturating_sub(320);
    (left.saturating_mul(if clustered { 4 } else { 2 }) / 5) as usize
}
fn growth_allowance(target: usize, free: u64, ram: u64, clustered: bool) -> usize {
    // Use the minimum free RAM across the completed trial. Keep room for
    // a new system, a human joining or a short burst of disk cache on top
    // of the normal desktop and service reserves. A second full desktop
    // reserve stopped healthy machines with 8 GiB well below capacity.
    let room = memory_limit(free.saturating_sub(512), ram, clustered);
    (target / 10).clamp(1, 128).min(room)
}
fn estimate(threads: usize, ram: u64, free: u64, s: &Settings, timing: Option<Speeds>) -> usize {
    // The four-core reference machine ran the dense 512-ship fixture at
    // 9.3 ms per simulation second. Use it only for relative core speed.
    // Full-population holds consumed about 0.48 to 0.60 ms of CPU per
    // connected pilot per second, with the 95th percentile near 1 ms.
    // Budget 1.25 ms plus measured movement costs. Keep 35% spare.
    let ratio = timing.map_or(1., |p| {
        (9300. / p.dense_512_us.max(1) as f64)
            .sqrt()
            .clamp(0.25, 2.5)
    });
    let motion = timing.map_or(0., |p| {
        let elapsed = if s.clustered {
            p.systems_32_us
        } else {
            p.systems_128_us
        };
        elapsed as f64 / 1024.
    });
    // One fully populated movement broadcast per simulation second.
    // The update sample includes decoding and local pilot motion. SQL,
    // login and other gameplay costs still require the planning allowance.
    let clients = timing
        .and_then(|p| {
            if s.clustered {
                p.updates_32_systems_us
            } else {
                p.updates_128_systems_us
            }
        })
        .map_or(0., |micros| micros as f64 / 1024.);
    let mut workload = 1250.;
    if !s.ratting && !s.security_missions && !s.pvp {
        workload -= 200.;
    }
    if !s.trading {
        workload -= 90.;
    }
    if !s.mining && !s.hauling && !s.distribution_missions && !s.salvage && !s.looting {
        workload -= 80.;
    }
    let cores = threads.clamp(1, 64) as f64;
    let cpu = (cores * 650_000. / (workload / ratio + motion + clients)) as usize;
    let total = cpu.min(memory_limit(free, ram, s.clustered)).clamp(1, 9999);
    // Avoid implying single-pilot precision for an untested configuration.
    let step = match total {
        0..=49 => 1,
        50..=249 => 5,
        250..=999 => 25,
        _ => 50,
    };
    total / step * step
}
/// Extra CPU cannot make the drive service random writes in parallel. On
/// an unmeasured seek-penalty volume start within the verified grouped
/// reference workload. Live growth, measured launches and manual counts
/// remain free to exceed it. Unknown media keep the CPU and RAM estimate.
fn cold_limit(seek_penalty: Option<bool>, resources: usize) -> usize {
    if seek_penalty == Some(true) {
        resources.min(1500)
    } else {
        resources
    }
}

fn starting_population(host: &Host, settings: &Settings) -> usize {
    cold_limit(
        host.seek_penalty,
        estimate(
            host.threads,
            host.ram_mib,
            host.available_mib,
            settings,
            speed(),
        ),
    )
}

/// Each pilot takes one ordinary session. Keep one free for the owner even
/// when the operator has lowered max_sessions to a single connection.
pub(crate) fn roster_limit(max_sessions: usize) -> usize {
    max_sessions.saturating_sub(1).min(9999)
}
pub(crate) fn server_limit() -> usize {
    crucysian_tools::Config::load(crate::settings::DEFAULTS)
        .ok()
        .map_or(9999, |cfg| roster_limit(cfg.server.max_sessions))
}
/// The native configurator can change activities while offline. Provide the
/// full set of estimates from the same Rust model used at startup.
pub fn estimates(host: &Host) -> [usize; 16] {
    let cap = server_limit();
    std::array::from_fn(|i| {
        let field = i & 8 != 0;
        let settings = Settings {
            clustered: i & 1 != 0,
            ratting: i & 2 != 0,
            security_missions: i & 2 != 0,
            distribution_missions: field,
            pvp: false,
            trading: i & 4 != 0,
            mining: field,
            hauling: field,
            salvage: field,
            looting: field,
            ..Default::default()
        };
        starting_population(host, &settings).min(cap)
    })
}
pub fn recommend(host: &Host, s: &Settings) -> (usize, bool) {
    // A fresh setup has no measurement to validate and may still be
    // preparing its server programs. Avoid reading them in that case.
    let build = std::path::Path::new(record_path(s.clustered))
        .is_file()
        .then(|| {
            crate::settings::digest()
                .ok()
                .and_then(|p| trial::build_id(&p))
        })
        .flatten();
    choose_capacity(host, s, build.as_deref())
}

fn choose_capacity(host: &Host, s: &Settings, build: Option<&str>) -> (usize, bool) {
    let cap = server_limit();
    if let Some(build) = build
        && let Some(o) = Observation::read(record_path(s.clustered), host, s, build)
    {
        let room = memory_limit(host.available_mib, host.ram_mib, s.clustered);
        let suggested = o.online.min(room.max(1)).min(cap);
        return (suggested, suggested == o.online);
    }
    (starting_population(host, s).min(cap), false)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub paused: bool,
    pub online: usize,
    pub active: usize,
    pub systems: usize,
    pub busy: u8,
    pub available_mib: u64,
    pub p99_ms: u64,
    pub queued: usize,
    pub queue_ms: u64,
    pub calls: usize,
    pub errors: u64,
    pub travel: crate::wire::travel::Travel,
    pub(crate) flight: Option<ticks::Flight>,
}
impl Sample {
    fn critical(self, reserve: u64) -> Option<&'static str> {
        if self.available_mib < reserve {
            Some("Low available memory")
        } else if self.busy >= 83 {
            Some("Host CPU is busy")
        } else if self.errors > 0 && self.errors.saturating_mul(200) >= self.online as u64 {
            Some("Checking connection health")
        } else {
            None
        }
    }
    fn warning(self, reserve: u64) -> Option<&'static str> {
        self.critical(reserve).or({
            if self.travel.all().faults >= 3 {
                Some("Server errors during travel")
            } else if self.flight.is_some_and(|f| f.missed > 0) {
                Some("Simulation crossed a tick deadline")
            } else if self
                .flight
                .is_some_and(|f| f.p99_ms > 100 || f.worst_ms > 250)
            {
                Some("Waiting for faster simulation ticks")
            } else if self.p99_ms > 250 && self.calls >= 8 {
                Some("Slow server replies")
            } else if self.queue_ms > 250 && self.queued >= 8 {
                Some("Station requests are backing up")
            } else if self.travel.all().busy >= 3 {
                Some("Server busy during travel")
            } else {
                None
            }
        })
    }
    fn representative(self) -> bool {
        !self.paused
            && self.online > 0
            && self.active * 3 >= self.online * 2
            && self.systems > 0
            && self.busy <= 70
            && self.p99_ms <= LATENCY_LIMIT_MS
            && self.queue_ms <= LATENCY_LIMIT_MS
            && self.travel.all().busy == 0
            && self.travel.all().faults == 0
            && self.flight.is_some_and(|f| {
                (f.duration_ms == 0 || f.ticks > 0)
                    && f.missed == 0
                    && f.p99_ms <= 100
                    && f.worst_ms <= 250
            })
            && self.errors == 0
    }
}
/// Login pacing is independent of certification. A pause for a disk stall
/// should not suspend the careers of already connected pilots. Hardware and
/// session warnings still suspend all optional work until fully recovered.
#[derive(Default)]
struct Recovery {
    high: u8,
    healthy: u8,
    held: bool,
    critical: bool,
    probe: bool,
    delay_ms: u64,
}
impl Recovery {
    fn observe(&mut self, sample: Sample, reserve: u64) -> Option<&'static str> {
        self.probe = false;
        if let Some(problem) = sample.warning(reserve) {
            self.high = self.high.saturating_add(1);
            self.healthy = 0;
            self.critical |= sample.critical(reserve).is_some();
            self.held |= self.critical || self.high >= 2;
            // A fresh market receipt can invalidate an undock preview even
            // on an idle host. Back off on the first burst, keeping the
            // warning and the capacity reset. A second burst still holds
            // admissions completely. Never use fast recovery after a stall.
            let travel = sample.travel.undock;
            self.delay_ms = if self.delay_ms == 0
                && !self.held
                && !sample.paused
                && sample.busy < 52
                && sample.errors == 0
                && sample.calls >= 20
                && sample.p99_ms <= 25
                && sample.queue_ms <= 25
                && travel.busy >= 3
                && travel.busy == sample.travel.all().busy
                && travel.attempts > travel.busy
                && travel.worst_ms <= 50
                && sample
                    .flight
                    .is_some_and(|f| f.smooth() && f.worst_ms <= 100)
            {
                100
            } else {
                (self.delay_ms * 2).clamp(400, 1600)
            };
            return Some(problem);
        }
        self.high = 0;
        self.healthy = self.healthy.saturating_add(1);
        if self.healthy >= 4 || !self.held && self.delay_ms == 100 && self.healthy >= 2 {
            self.held = false;
            self.critical = false;
            self.delay_ms /= 2;
            if self.delay_ms < 30 {
                self.delay_ms = 0;
            }
        } else if self.held
            && !self.critical
            && sample.calls >= 8
            && sample.p99_ms <= LATENCY_LIMIT_MS
            && sample.queue_ms <= LATENCY_LIMIT_MS
            && sample.errors == 0
            && sample.busy <= 70
            && !sample.paused
        {
            // In a measured gap between stalls allow at most one new start
            // per second. A single further slow sample closes this window.
            self.probe = true;
        }
        None
    }
    fn gap(&self) -> Option<Duration> {
        if self.probe {
            Some(Duration::from_millis(self.delay_ms.max(1000)))
        } else if self.held {
            None
        } else {
            Some(Duration::from_millis(self.delay_ms))
        }
    }
}
pub struct Governor {
    pub target: usize,
    pub reason: &'static str,
    pub(crate) traffic_hold: Option<&'static str>,
    limit: usize,
    auto: bool,
    recovery: Recovery,
    pressure: pressure::Sustained,
    build: String,
    previous_save: Option<Instant>,
    peak: usize,
    window: trial::Window,
    pub reading: Reading,
}
impl Governor {
    pub fn new(host: &Host, s: &Settings, max_sessions: usize, program: &str) -> Self {
        let limit = roster_limit(max_sessions);
        let auto = s.count == 0;
        let build = trial::build_id(program).unwrap_or_default();
        let target = if auto {
            choose_capacity(host, s, Some(&build)).0
        } else {
            s.count
        }
        .min(limit);
        Self {
            target,
            limit,
            auto,
            recovery: Recovery::default(),
            pressure: pressure::Sustained::default(),
            reason: "Starting",
            traffic_hold: None,
            peak: 0,
            window: Default::default(),
            reading: Reading::load(host, s, &build),
            build,
            previous_save: None,
        }
    }
    fn reset(&mut self, reason: &'static str) {
        self.reading.waiting = reason;
        self.reading.seconds = 0;
        self.window.reset();
    }
    pub fn stage(&mut self, requested: usize) {
        if !self.auto && (1..=self.limit).contains(&requested) {
            self.target = requested;
            // Keep any active protection. A new target starts a fresh trial
            // and must wait out any previous performance warning.
            self.reset("Population target changed");
        }
    }
    pub fn login_gap(&self) -> Option<Duration> {
        self.recovery.gap()
    }
    pub fn critical(&self) -> bool {
        self.recovery.critical
    }
    pub fn slow(&self) -> bool {
        self.recovery.held
    }
    pub fn update(
        &mut self,
        host: &Host,
        s: &Settings,
        sample: Sample,
        admitted: usize,
        visited: usize,
        service: Option<&crate::wire::recent::Summary>,
    ) {
        let reserve = (host.ram_mib / 8).clamp(900, 3072);
        self.reading.update(sample, visited);
        if self.auto
            && s.always_online
            && let Some(lower) = self
                .pressure
                .observe(Instant::now(), self.target, reserve, sample)
        {
            // The same dock-before-signout path handles an owner reduction.
            // A healthy lower count must be able to replace an older peak.
            self.target = lower;
            self.peak = 0;
            self.previous_save = None;
            self.reset("Reducing population to protect play");
        }
        if let Some(problem) = self.recovery.observe(sample, reserve) {
            self.reset(problem);
            self.reason = problem;
            // During startup, hold further admissions. Isolated slow reads
            // never force a session out of space.
            if self.auto
                && !sample.paused
                && self.recovery.high >= 6
                && sample.online >= 16
                && s.always_online
            {
                self.target = self.target.min(admitted.max(sample.online));
            }
            return;
        }
        // Recovery still runs during a pause so a dropped ship can log
        // back in to finish a recall. Recalls cannot certify capacity.
        if sample.paused {
            self.reason = "Paused by owner";
            self.reset(self.reason);
            return;
        }
        // A quiet interval while trips are withheld cannot certify capacity.
        if let Some(reason) = self.traffic_hold {
            self.reason = reason;
            self.reset(reason);
            return;
        }
        self.reason = if self.recovery.probe && sample.online < self.target {
            "Resuming logins gradually"
        } else if self.slow() {
            "Recovering"
        } else if sample.online < self.target {
            "Bringing pilots online"
        } else if sample.online > self.target {
            "Returning excess pilots to station"
        } else {
            "Steady"
        };
        // A manual run can be compared to other runs but cannot replace
        // the automatic startup estimate with the owner's chosen count.
        if !s.always_online {
            self.reset("Use continuous play to compare capacity");
            return;
        }
        if self.slow() || sample.online != self.target {
            self.reset(self.reason);
            return;
        }
        if !sample.representative() {
            let reason = if sample.active * 3 < sample.online * 2 {
                "Waiting for two thirds of pilots to be active"
            } else if sample.errors > 0 {
                "Waiting for stable connections"
            } else if sample.travel.all().busy > 0 {
                "Server busy during travel"
            } else if sample.busy > 70 {
                "Waiting for CPU headroom"
            } else if sample.p99_ms > LATENCY_LIMIT_MS {
                "Waiting for faster replies"
            } else if sample.queue_ms > LATENCY_LIMIT_MS {
                "Waiting for the station queue"
            } else if sample.flight.is_none() {
                "Waiting for continuous server timing"
            } else if sample.flight.is_some_and(|f| f.ticks == 0) {
                "Waiting for pilots in space"
            } else {
                "Waiting for activity"
            };
            self.reset(reason);
            return;
        }
        let elapsed = self.window.push(Instant::now(), sample);
        self.reading.seconds = elapsed.min(trial::SECONDS);
        self.reading.waiting = if elapsed < trial::SECONDS {
            "Measuring sustained activity"
        } else {
            "Checking request volume"
        };
        if !self.window.ready(elapsed) {
            return;
        }
        let worst = self.window.worst;
        let Some(flight) = worst.flight else {
            self.reset("Waiting for server timing");
            return;
        };
        if flight.duration_ms < trial::SECONDS * 1000 {
            self.reading.waiting = "Collecting simulation ticks";
            return;
        }
        if !flight.smooth() {
            self.reset("Waiting for 99% of ticks within 50 ms");
            return;
        }
        let Some(service) =
            service.filter(|r| r.seconds >= trial::SECONDS && r.calls >= sample.online.max(20))
        else {
            self.reading.waiting = "Collecting four minutes of replies";
            return;
        };
        if service.p99_ms > SUSTAINED_MS || service.station_wait_ms > SUSTAINED_MS {
            self.reset("Waiting for sustained p99 within 50 ms");
            return;
        }
        let o = Observation {
            time: now(),
            cores: host.threads,
            ram: host.ram_mib,
            seek_penalty: host.seek_penalty,
            profile: profile(s),
            online: worst.online,
            active: worst.active,
            systems: worst.systems,
            available_mib: worst.available_mib,
            busy: worst.busy,
            p99_ms: worst.p99_ms,
            response_p99_ms: service.p99_ms,
            queue_p99_ms: service.station_wait_ms,
            flight,
            build: self.build.clone(),
        };
        let mut saved = self.reading.save(&o);
        if self.auto
            && sample.online >= self.peak
            && self.previous_save.is_none_or(|t| {
                t.elapsed() >= Duration::from_secs(900) || sample.online > self.peak
            })
        {
            if o.write(record_path(s.clustered)) {
                self.peak = sample.online;
                self.previous_save = Some(Instant::now());
            } else {
                saved = false;
            }
        }
        self.reading.waiting = if saved {
            "Four minutes of sustained activity"
        } else {
            "Could not save the reading"
        };
        if self.auto
            && self.target < self.limit
            && self.pressure.can_grow(Instant::now())
            && worst.busy < 58
            && worst.p99_ms <= 96
            && worst.queue_ms <= 96
        {
            let add = growth_allowance(self.target, worst.available_mib, host.ram_mib, s.clustered);
            self.target = (self.target + add).min(self.limit);
        }
        self.window.reset();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_fast_burst_backs_off_but_repeated_refusals_close_admissions() {
        let mut sample = Sample {
            calls: 200,
            available_mib: 8000,
            flight: Some(ticks::Flight {
                duration_ms: 5000,
                ticks: 80,
                pilot_ticks: 900,
                ..Default::default()
            }),
            ..Default::default()
        };
        sample.travel.undock.busy = 4;
        sample.travel.undock.attempts = 25;
        sample.travel.undock.worst_ms = 12;
        let mut recovery = Recovery::default();
        assert!(recovery.observe(sample, 1500).is_some());
        assert_eq!(recovery.gap(), Some(Duration::from_millis(100)));
        assert!(recovery.observe(sample, 1500).is_some());
        assert_eq!(recovery.gap(), None);
        sample.travel.undock.worst_ms = 600;
        let mut slow = Recovery::default();
        assert!(slow.observe(sample, 1500).is_some());
        assert_eq!(slow.gap(), Some(Duration::from_millis(400)));
    }

    #[test]
    fn logins_resume_slowly_between_flushes_without_certifying_early() {
        let ok = Sample {
            online: 490,
            active: 461,
            systems: 77,
            busy: 9,
            p99_ms: 118,
            queue_ms: 1,
            available_mib: 4530,
            calls: 358,
            queued: 95,
            ..Default::default()
        };
        let mut r = Recovery::default();
        assert_eq!(r.gap(), Some(Duration::ZERO));
        for ms in [255, 586, 259, 763, 480, 268, 347] {
            assert!(r.observe(Sample { p99_ms: ms, ..ok }, 1000).is_some());
        }
        assert_eq!(r.gap(), None);
        assert!(!r.critical);
        r.observe(
            Sample {
                calls: 0,
                p99_ms: 0,
                ..ok
            },
            1000,
        );
        assert!(r.gap().is_none());
        r.observe(ok, 1000);
        assert!(r.held && r.probe && !r.critical);
        assert!(r.gap().unwrap() >= Duration::from_secs(1));
        r.observe(
            Sample {
                queue_ms: 280,
                ..ok
            },
            1000,
        );
        assert!(r.gap().is_none());
        for i in 1..=10 {
            r.observe(ok, 1000);
            assert_eq!(r.held, i < 4);
        }
        assert_eq!(r.gap(), Some(Duration::ZERO));
    }
    #[test]
    fn memory_cpu_and_disconnects_never_admit_probe_logins() {
        let ok = Sample {
            online: 500,
            available_mib: 4200,
            calls: 560,
            p99_ms: 67,
            ..Default::default()
        };
        for problem in [
            Sample {
                available_mib: 800,
                ..ok
            },
            Sample { busy: 83, ..ok },
            Sample {
                errors: 3,
                p99_ms: 400,
                ..ok
            },
        ] {
            let mut r = Recovery::default();
            r.observe(problem, 1000);
            assert!(r.critical && r.gap().is_none());
            for _ in 0..3 {
                r.observe(ok, 1000);
                assert!(r.critical && r.gap().is_none());
            }
            r.observe(ok, 1000);
            assert!(!r.critical && r.gap().is_some());
        }
    }
    #[test]
    fn live_setup_only_reclaims_measured_private_pages_inside_the_launch_budget() {
        let mut live = crate::ipc::Summary {
            online: 685,
            launch_free_mib: 5100,
            private_resident_mib: Some(630),
        };
        assert_eq!(sizing_memory(4300, 8192, Some(&live)), 4930);
        assert_eq!(sizing_memory(4900, 8192, Some(&live)), 5100);
        assert_eq!(sizing_memory(5250, 8192, Some(&live)), 5250);
        assert_eq!(sizing_memory(1800, 8192, Some(&live)), 1800);
        assert_eq!(sizing_memory(4300, 8192, None), 4300);
        live.online = 0;
        assert_eq!(sizing_memory(4300, 8192, Some(&live)), 4300);
        let old = serde_json::from_str(r#"{"online":685}"#).unwrap();
        assert_eq!(sizing_memory(4300, 8192, Some(&old)), 4300);
    }

    #[test]
    fn even_a_one_seat_server_keeps_the_owners_place() {
        assert_eq!(roster_limit(0), 0);
        assert_eq!(roster_limit(1), 0);
        assert_eq!(roster_limit(2), 1);
        assert_eq!(roster_limit(420), 419);
        assert_eq!(roster_limit(usize::MAX), 9999);
    }

    #[test]
    fn a_spinning_disk_limits_only_the_first_estimate_and_never_increases_it() {
        assert_eq!(cold_limit(Some(true), 9999), 1500);
        assert_eq!(cold_limit(Some(true), 625), 625);
        assert_eq!(cold_limit(Some(false), 4000), 4000);
        assert_eq!(cold_limit(None, 2500), 2500);
    }
    #[test]
    fn memory_budget_reserves_the_desktop_and_host_before_sizing_the_population() {
        let ram = 8192;
        let floor = 2048 + 320;
        assert_eq!(memory_limit(floor, ram, true), 0);
        assert_eq!(memory_limit(floor - 1, ram, false), 0);
        assert_eq!(memory_limit(floor + 2500, ram, true), 2000);
        assert_eq!(memory_limit(floor + 2500, ram, false), 1000);
        assert_eq!(memory_limit(floor + 2499, ram, true), 1999);
    }
    #[test]
    fn a_qualified_run_can_expand_without_spending_the_desktop_reserve() {
        let floor = 2048 + 320 + 512;
        assert_eq!(growth_allowance(1500, 3971, 8192, true), 128);
        assert_eq!(growth_allowance(300, 3971, 8192, true), 30);
        assert_eq!(growth_allowance(1500, floor + 50, 8192, true), 40);
        assert_eq!(growth_allowance(1500, floor + 50, 8192, false), 20);
        assert_eq!(growth_allowance(1500, floor, 8192, true), 0);
        assert_eq!(growth_allowance(1500, 0, 8192, true), 0);
    }
    #[test]
    fn desktop_estimate_uses_measured_core_speed_and_available_memory() {
        let sample = Speeds {
            dense_512_us: 9615,
            systems_32_us: 2443,
            systems_128_us: 1627,
            updates_32_systems_us: Some(28247),
            updates_128_systems_us: Some(10114),
            ..Default::default()
        };
        let s = Settings::default();
        let grouped = estimate(4, 8100, 5150, &s, Some(sample));
        assert!((1900..=2050).contains(&grouped));
        let spread = Settings {
            clustered: false,
            ..s
        };
        assert_eq!(estimate(4, 8100, 5150, &spread, Some(sample)), 1100);
        assert_eq!(estimate(4, 8100, 2400, &spread, Some(sample)), 22);
    }
    #[test]
    fn the_hardware_estimate_reserves_headroom_and_responds_to_measured_speed() {
        let s = Settings::default();
        let sample = Speeds {
            dense_512_us: 9300,
            systems_32_us: 4000,
            systems_128_us: 5200,
            ..Default::default()
        };
        let total = estimate(4, 8100, 6040, &s, Some(sample));
        assert!(total > 0 && total <= memory_limit(6040, 8100, true));
        assert!(
            estimate(
                4,
                8100,
                6040,
                &Settings {
                    clustered: false,
                    ..s.clone()
                },
                Some(sample)
            ) < total
        );
        assert!(
            estimate(
                4,
                8100,
                6040,
                &s,
                Some(Speeds {
                    dense_512_us: 19000,
                    ..sample
                })
            ) < total
        );
        assert!(estimate(4, 8100, 3520, &s, Some(sample)) < total);
        assert_eq!(estimate(4, 8100, 500, &s, Some(sample)), 1);
        assert!(estimate(32, 64000, 42000, &s, Some(sample)) > total);
        assert_ne!(
            profile(&s),
            profile(&Settings {
                trading: false,
                ..s
            })
        );
    }
    #[test]
    fn measurement_is_bound_to_every_activity_and_active_call_interval() {
        let settings = Settings::default();
        let initial = profile(&settings);
        let fields = serde_json::to_value(&settings).unwrap();
        for (key, value) in fields.as_object().unwrap() {
            if let Some(on) = value.as_bool() {
                let mut revised = fields.clone();
                revised[key] = serde_json::Value::Bool(!on);
                let next = profile(&serde_json::from_value(revised).unwrap());
                assert_eq!(initial == next, key == "enabled", "toggle {key}");
            }
        }
        let mut manual = Settings {
            count: 1500,
            ai_minutes: 22,
            ..settings
        };
        assert_eq!(profile(&manual), initial);
        manual.chat_minutes += 1;
        assert_ne!(profile(&manual), initial);
        manual.ai = true;
        let paid = profile(&manual);
        manual.ai_minutes += 1;
        assert_ne!(profile(&manual), paid);
        manual.ai_minutes -= 1;
        manual.daily_cents += 1;
        assert_ne!(profile(&manual), paid);
    }

    #[test]
    fn idle_or_overloaded_connections_do_not_count_as_a_calibration() {
        let ok = Sample {
            paused: false,
            online: 1000,
            active: 900,
            systems: 34,
            busy: 60,
            p99_ms: 64,
            queue_ms: 5,
            queued: 120,
            calls: 1800,
            available_mib: 3000,
            errors: 0,
            travel: Default::default(),
            flight: Some(ticks::Flight {
                duration_ms: 5000,
                ticks: 180,
                pilot_ticks: 4200,
                ..Default::default()
            }),
        };
        assert!(ok.representative());
        let mut refused = ok;
        refused.travel.jump.attempts = 8;
        refused.travel.jump.busy = 1;
        assert!(!refused.representative());
        refused.travel.jump.busy = 3;
        assert_eq!(refused.warning(1000), Some("Server busy during travel"));
        assert!(!Sample { flight: None, ..ok }.representative());
        let late = Sample {
            flight: Some(ticks::Flight {
                missed: 1,
                ..ok.flight.unwrap()
            }),
            ..ok
        };
        assert!(!late.representative());
        assert!(late.warning(1000).is_some());
        assert!(
            !(Sample {
                queue_ms: 151,
                ..ok
            })
            .representative()
        );
        assert!(
            (Sample {
                queue_ms: 380,
                ..ok
            })
            .warning(1000)
            .is_some()
        );
        assert!(!(Sample { paused: true, ..ok }).representative());
        assert!(!(Sample { active: 200, ..ok }).representative());
        assert!(!(Sample { errors: 1, ..ok }).representative());
        assert!((Sample { busy: 87, ..ok }).warning(1000).is_some());
        assert!(
            (Sample {
                available_mib: 600,
                ..ok
            })
            .warning(1000)
            .is_some()
        );
        assert!(
            (Sample {
                calls: 500,
                p99_ms: 510,
                ..ok
            })
            .warning(1000)
            .is_some()
        );
        assert!(ok.warning(1000).is_none());
    }
}
