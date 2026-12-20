//! A constant game-time period. The driver can change its wall-clock
//! cadence. A delayed frame still runs exactly once, including after load.
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::runtime::{Handle, Runtime};
mod timer;

pub struct Owners {
    runtime: Runtime,
    clock: timer::Worker,
}

impl Owners {
    pub fn shutdown_timeout(self, timeout: Duration) {
        self.clock.stop();
        self.runtime.shutdown_timeout(timeout);
    }
}

static OWNERS: OnceLock<Handle> = OnceLock::new();

/// Keep sub-10ms Destiny deadlines independent of client sockets and the
/// dispatcher's blocking pool. Owners still receive the ordinary ordered
/// messages and run every one-second evolution on their own clock.
pub fn start_owners() -> std::io::Result<Owners> {
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 3).clamp(2, 8));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("solar-owner")
        .worker_threads(threads)
        .global_queue_interval(7)
        .event_interval(7)
        .enable_all()
        .build()?;
    OWNERS
        .set(runtime.handle().clone())
        .map_err(|_| std::io::Error::other("Solar workers already running"))?;
    Ok(Owners { runtime, clock: timer::Worker::start()? })
}

pub(super) fn executor() -> Handle {
    OWNERS.get().cloned().unwrap_or_else(Handle::current)
}

/// Emit a small number of detailed examples per reporting window, keeping
/// the volume and worst latency of *all* slow operations. A slow terminal
/// or a redirected log must not become a second serialized workload.
#[derive(Default)]
pub(crate) struct Slow {
    count: AtomicU64,
    max_us: AtomicU64,
}
impl Slow {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }
    pub(crate) fn sample(&self, took: Duration) -> bool {
        self.max_us.fetch_max(took.as_micros() as u64, Relaxed);
        self.count.fetch_add(1, Relaxed) < 12
    }
    fn take(&self) -> (u64, u64) {
        (self.count.swap(0, Relaxed), self.max_us.swap(0, Relaxed))
    }
}
pub(crate) static CALLS: Slow = Slow::new();
pub(crate) static PHASES: Slow = Slow::new();
pub(super) static COMMANDS: Slow = Slow::new();
static COST: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
pub(super) struct Phases(Instant);
impl Phases {
    pub(super) fn start() -> Self { Self(Instant::now()) }
    pub(super) fn mark(&mut self, index: usize) {
        let end = Instant::now();
        COST[index].fetch_add((end - self.0).as_nanos() as u64, Relaxed);
        self.0 = end;
    }
}
pub fn report() {
    eprintln!("solar motion,spawns,bubbles,due,saves,states,commands,timers,empty={:?}",
        COST.each_ref().map(|v| v.swap(0, Relaxed) / 1000));
    let (calls, call_us) = CALLS.take();
    let (phases, phase_us) = PHASES.take();
    let (commands, command_us) = COMMANDS.take();
    eprintln!(
        "work calls={calls}/{call_us} phases={phases}/{phase_us} solar_commands={commands}/{command_us}"
    );
}

pub(crate) async fn wait(span: Duration) {
    let start = Instant::now();
    loop {
        let Some(due) = crucysian_domain::clock::exercise::after(start, span) else {
            return tokio::time::sleep(span).await;
        };
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // The driver announces changes several seconds ahead. Recompute a
        // long deadline before its original real-time wake can go stale.
        tokio::time::sleep(left.min(Duration::from_secs(2))).await;
    }
}

pub(super) struct Frames {
    start: Instant,
    period: Duration,
    next: Duration,
    alarm: timer::Alarm,
}
impl Frames {
    pub(super) fn new(period: Duration) -> Self {
        Self {
            start: Instant::now(),
            period,
            next: period,
            alarm: timer::Alarm::default(),
        }
    }

    pub(super) async fn tick(&mut self) -> tokio::time::Instant {
        let deadline = crucysian_domain::clock::exercise::after(self.start, self.next)
            .unwrap_or_else(|| self.start + self.next);
        if Instant::now() < deadline {
            self.alarm.wait(deadline).await;
        } else {
            // Don't re-register past deadlines or monopolize a worker if
            // several systems become runnable at the same time.
            tokio::task::consume_budget().await;
        }
        // Nothing before this point advances the frame on select cancellation.
        self.next += self.period;
        deadline.into()
    }
}
