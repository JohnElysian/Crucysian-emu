//! Wall-clock wakeups for the disposable exercise only. At 100× a one
//! millisecond scheduling delay costs a tenth of a game second. There is
//! one sleeper for all short deadlines. It has no access to world state.
use std::{
    collections::BTreeMap,
    sync::{Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

static TIMER: OnceLock<Timer> = OnceLock::new();
const LIMIT: usize = 8192;

#[derive(Default)]
struct Pending {
    done: bool,
    sequence: u64,
    alarms: BTreeMap<(Instant, u64), oneshot::Sender<()>>,
}

#[derive(Default)]
struct Timer {
    pending: Mutex<Pending>,
    changed: Condvar,
}

pub(super) struct Worker(thread::JoinHandle<()>);
impl Worker {
    pub fn start() -> std::io::Result<Self> {
        let timer = TIMER.get_or_init(Timer::default);
        thread::Builder::new()
            .name("solar-clock".into())
            .spawn(move || timer.run())
            .map(Self)
    }
    pub fn stop(self) {
        let timer = TIMER.get().unwrap();
        timer.pending.lock().unwrap().done = true;
        timer.changed.notify_one();
        let _ = self.0.join();
    }
}

impl Timer {
    fn arm(&self, at: Instant) -> Option<oneshot::Receiver<()>> {
        let mut q = self.pending.lock().unwrap();
        if q.done || q.alarms.len() >= LIMIT {
            return None;
        }
        let first = q.alarms.is_empty();
        q.sequence = q.sequence.wrapping_add(1);
        let seq = q.sequence;
        let (tx, rx) = oneshot::channel();
        q.alarms.insert((at, seq), tx);
        drop(q);
        if first {
            self.changed.notify_one();
        }
        Some(rx)
    }

    fn run(&self) {
        let mut ready = Vec::new();
        loop {
            let mut q = self.pending.lock().unwrap();
            while !q.done && q.alarms.is_empty() {
                q = self.changed.wait(q).unwrap();
            }
            if q.done {
                q.alarms.clear();
                return;
            }
            let now = Instant::now();
            while q
                .alarms
                .first_key_value()
                .is_some_and(|(&(at, _), _)| at <= now)
            {
                ready.push(q.alarms.pop_first().unwrap().1);
            }
            let next = q.alarms.first_key_value().map(|(&(at, _), _)| at);
            drop(q);
            // Wake outside the queue lock. A command may have won the
            // owner's select, or that owner may have retired meanwhile.
            if !ready.is_empty() {
                for alarm in ready.drain(..) {
                    let _ = alarm.send(());
                }
            } else if let Some(at) = next {
                // Bound how long a newly registered earlier deadline has
                // to wait. No polling when the desktop returns to 1×.
                let left = at.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    thread::sleep(left.min(Duration::from_micros(400)));
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Alarm(Option<(Instant, oneshot::Receiver<()>)>);
impl Alarm {
    pub(super) async fn wait(&mut self, at: Instant) {
        let left = at.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(125)
            && let Some(timer) = TIMER.get()
        {
            // Keep a single registration across the owner's many command
            // wakeups. Dropping the select branch must not spend a tick.
            if self.0.as_ref().is_none_or(|(old, _)| *old != at) {
                self.0 = timer.arm(at).map(|rx| (at, rx));
            }
            if let Some((_, rx)) = self.0.as_mut() {
                let _ = rx.await;
                self.0 = None;
                if Instant::now() >= at {
                    return;
                }
            }
        }
        tokio::time::sleep_until(at.into()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn equal_deadlines_and_cancelled_receivers_do_not_hide_later_ticks() {
        let timer = Timer::default();
        thread::scope(|scope| {
            scope.spawn(|| timer.run());
            let due = Instant::now() + Duration::from_millis(2);
            let later = due + Duration::from_millis(1);
            let a = timer.arm(later).unwrap();
            drop(timer.arm(due));
            let b = timer.arm(due).unwrap();
            let c = timer.arm(due).unwrap();
            b.blocking_recv().unwrap();
            c.blocking_recv().unwrap();
            assert!(Instant::now() >= due);
            a.blocking_recv().unwrap();
            assert!(Instant::now() >= later);
            timer.pending.lock().unwrap().done = true;
            timer.changed.notify_one();
        });
        assert!(timer.arm(Instant::now()).is_none());
    }
}
