//! One launch clock shared by new slots, reconnects and returning shifts.
use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};

struct Pace {
    gap: Duration,
    next: Instant,
}
impl Pace {
    fn start(&mut self, at: Instant) -> Duration {
        let wait = self.next.saturating_duration_since(at);
        if wait.is_zero() {
            // A pause must never accumulate a burst of unused starts.
            self.next = at + self.gap;
        }
        wait
    }
    fn observe(&mut self, at: Instant, elapsed: Duration) {
        // Give the writer half the excess time to drain after slow creation
        // or selection. Concurrent stalls share one deadline. A healthy reply
        // leaves the usual launch pace intact, even after a long idle period.
        let excess = elapsed.saturating_sub(Duration::from_millis(150));
        if !excess.is_zero() {
            self.next = self
                .next
                .max(at + (excess / 2).min(Duration::from_millis(500)));
        }
    }
}

pub(super) struct Admissions {
    slots: Semaphore,
    baseline: Duration,
    // The target closes admissions immediately. A separate threshold lets
    // excess ships finish their trips in small groups instead of all docking
    // in the same second. Neither number deletes a slot or its character.
    target: AtomicUsize,
    stay: AtomicUsize,
    held: std::sync::atomic::AtomicBool,
    turn: tokio::sync::Mutex<()>,
    pace: Mutex<Pace>,
}
impl Admissions {
    pub(super) fn new(concurrency: usize, disk_limited: bool) -> Self {
        let baseline = Duration::from_millis(if disk_limited {
            400
        } else {
            (250 / concurrency as u64).max(30)
        });
        Self {
            slots: Semaphore::new(concurrency),
            baseline,
            target: AtomicUsize::new(usize::MAX),
            stay: AtomicUsize::new(usize::MAX),
            held: Default::default(),
            turn: tokio::sync::Mutex::new(()),
            pace: Mutex::new(Pace {
                gap: baseline,
                next: Instant::now(),
            }),
        }
    }
    /// One call per host sample. Only the controller writes these limits.
    pub(super) fn population(&self, target: usize, allocated: usize, paused: bool) {
        self.target.store(target, Relaxed);
        let previous = self.stay.load(Relaxed).min(allocated);
        let batch = if paused {
            0
        } else {
            allocated.div_ceil(60).clamp(8, 48)
        };
        self.stay
            .store(target.max(previous.saturating_sub(batch)), Relaxed);
    }
    pub(super) fn wanted(&self, slot: usize) -> bool {
        slot <= self.target.load(Relaxed)
    }
    pub(super) fn returning(&self, slot: usize) -> bool {
        slot > self.stay.load(Relaxed) && !self.wanted(slot)
    }
    pub(super) fn adjust(&self, minimum: Option<Duration>, spare: bool) {
        if let Some(delay) = minimum {
            let mut pace = self.pace.lock().unwrap();
            // On rotating storage keep one admission at a time. Ease the
            // interval only while disk, simulation and replies all have room.
            // One adverse reading restores the original conservative pace.
            pace.gap = if spare && self.baseline == Duration::from_millis(400) && delay.is_zero() {
                pace.gap
                    .min(self.baseline)
                    .saturating_sub(Duration::from_millis(50))
                    .max(Duration::from_millis(150))
            } else if spare && self.baseline <= Duration::from_millis(63) && delay.is_zero() {
                // Shorten the interval only on a healthy multi-worker
                // host. Keep every slot, retry and overload guard.
                (pace.gap.min(self.baseline) * 3 / 4)
                    .max(self.baseline / 3)
            } else {
                delay.max(self.baseline)
            };
        }
        self.held
            .store(minimum.is_none(), std::sync::atomic::Ordering::Release);
    }
    pub(super) fn held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) fn available(&self, at: Instant) -> bool {
        !self.held() && self.slots.available_permits() > 0 && self.pace.lock().unwrap().next <= at
    }
    pub(super) fn poll_after(&self, now: Instant) -> Duration {
        let pace = self.pace.lock().unwrap();
        // A fixed 50ms poll turned every 31ms slot into a 51ms slot.
        // The actor we just dispatched may not yet have claimed its turn.
        let due = pace.next.saturating_duration_since(now);
        let delay = if due.is_zero() { pace.gap } else { due };
        delay.clamp(Duration::from_millis(2), Duration::from_millis(100))
    }
    pub(super) fn observe(&self, elapsed: Duration) {
        self.pace.lock().unwrap().observe(Instant::now(), elapsed);
    }
    pub(super) async fn acquire(&self, ready: impl Fn() -> bool) -> Option<SemaphorePermit<'_>> {
        let seat = self.slots.acquire().await.ok()?;
        // Only the head waiter sleeps on the clock. No login holds the turn
        // during an RPC, and a slow reply can extend the wait at any time.
        let _turn = self.turn.lock().await;
        while !self.held() && ready() {
            let wait = self.pace.lock().unwrap().start(Instant::now());
            if wait.is_zero() {
                return Some(seat);
            }
            tokio::time::sleep(wait).await;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reductions_stop_new_arrivals_and_stagger_returns_without_erasing_slots() {
        let a = Admissions::new(1, true);
        a.population(2000, 2000, false);
        assert!(a.wanted(2000) && !a.returning(2000));
        a.population(1500, 2000, true);
        assert!(!a.wanted(1800) && !a.returning(2000));
        a.population(1500, 2000, false);
        assert!(a.returning(2000));
        assert!(!a.returning(1900) && !a.wanted(1900));
        for _ in 0..60 {
            a.population(1500, 2000, false);
        }
        assert!(a.returning(1501) && !a.returning(1500));
        a.population(1950, 2000, false);
        assert!(a.wanted(1950) && !a.returning(1950) && a.returning(1951));
        a.population(3000, 2000, false);
        assert!(a.wanted(3000) && !a.returning(2000));
    }
    #[tokio::test]
    async fn throttle_applies_to_every_login_including_waiters_and_reconnects() {
        let gate = Admissions::new(1, false);
        let first = gate.acquire(|| true).await.unwrap();
        let next = gate.acquire(|| true);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("login should wait for the first"),
            _ = tokio::task::yield_now() => {}
        }
        gate.adjust(None, false);
        drop(first);
        assert!(next.await.is_none());
        assert!(!gate.available(Instant::now() + Duration::from_secs(60)));
        gate.adjust(Some(Duration::from_secs(1)), false);
        assert_eq!(gate.pace.lock().unwrap().gap, Duration::from_secs(1));
        gate.adjust(Some(Duration::ZERO), false);
        assert_eq!(gate.pace.lock().unwrap().gap, Duration::from_millis(250));
    }
    #[test]
    fn disk_starts_ramp_gradually_and_revert_on_a_single_adverse_sample() {
        let gate = Admissions::new(1, true);
        for millis in [350, 300, 250, 200, 150, 150] {
            gate.adjust(Some(Duration::ZERO), true);
            assert_eq!(gate.pace.lock().unwrap().gap, Duration::from_millis(millis));
        }
        gate.adjust(Some(Duration::ZERO), false);
        assert_eq!(gate.pace.lock().unwrap().gap, Duration::from_millis(400));
        gate.adjust(Some(Duration::from_millis(900)), true);
        assert_eq!(gate.pace.lock().unwrap().gap, Duration::from_millis(900));
        gate.adjust(None, true);
        assert!(gate.held());
    }
    #[test]
    fn slow_replies_extend_one_deadline_and_healthy_starts_recover_immediately() {
        let at = Instant::now();
        let ms = Duration::from_millis;
        let mut pace = Pace {
            gap: ms(50),
            next: at,
        };
        assert_eq!(pace.start(at), Duration::ZERO);
        pace.observe(at + ms(20), ms(90));
        assert_eq!(pace.start(at + ms(30)), ms(20));
        pace.observe(at + ms(40), ms(450));
        pace.observe(at + ms(55), ms(280));
        assert_eq!(pace.start(at + ms(60)), ms(130));
        assert_eq!(pace.start(at + ms(190)), Duration::ZERO);
        assert_eq!(pace.start(at + ms(190)), ms(50));
        pace.observe(at + ms(200), Duration::from_secs(30));
        assert_eq!(pace.start(at + ms(200)), ms(500));
        assert_eq!(pace.start(at + ms(5000)), Duration::ZERO);
        assert_eq!(pace.start(at + ms(5000)), ms(50));
    }
    #[tokio::test]
    async fn a_queued_login_rechecks_capacity_and_returns_its_permit() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let gate = Admissions::new(1, false);
        let busy = gate.slots.acquire().await.unwrap();
        let allowed = AtomicBool::new(true);
        let queued = gate.acquire(|| allowed.load(Relaxed));
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("no seat available yet"),
            _ = tokio::task::yield_now() => {}
        }
        allowed.store(false, Relaxed);
        drop(busy);
        assert!(queued.await.is_none());
        assert!(gate.available(Instant::now()));
        let admitted = gate.acquire(|| true).await.unwrap();
        assert_eq!(gate.slots.available_permits(), 0);
        drop(admitted);
        assert_eq!(gate.slots.available_permits(), 1);
    }
    #[tokio::test]
    async fn cancelling_a_paced_start_releases_the_turn_and_slot() {
        let gate = Admissions::new(2, false);
        gate.pace.lock().unwrap().next = Instant::now() + Duration::from_secs(60);
        {
            let waiting = gate.acquire(|| true);
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("the launch clock is still waiting"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(gate.slots.available_permits(), 1);
            assert!(gate.pace.try_lock().is_ok());
        }
        assert_eq!(gate.slots.available_permits(), 2);
        assert!(gate.turn.try_lock().is_ok());
    }
}
