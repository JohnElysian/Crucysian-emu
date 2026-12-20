//! Give the optional final SQLite RESTART a turn between writer jobs.
//! One worker runs jobs, one runs checkpoints. The passive copy and file
//! flush always run concurrently with the writer. Readers never enter here.
use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

#[derive(Default)]
struct State {
    writing: bool,
    requested: bool,
}

#[derive(Default)]
pub(crate) struct Turns {
    state: Mutex<State>,
    changed: Condvar,
}

pub(crate) struct Job<'a>(&'a Turns);

pub(super) struct Idle<'a> {
    _guard: MutexGuard<'a, State>,
}

impl Turns {
    pub(crate) fn job(&self) -> Job<'_> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self
            .changed
            .wait_while(state, |s| s.requested)
            .unwrap_or_else(|p| p.into_inner());
        debug_assert!(!state.writing);
        state.writing = true;
        Job(self)
    }

    /// Never wait on a writer from inside a SQLite operation. If the
    /// current job runs long, let it and the next job proceed normally.
    /// The caller must re-read the live tail after obtaining this guard.
    pub(super) fn idle(&self, budget: Duration) -> Option<Idle<'_>> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.requested = true;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, budget, |s| s.writing)
            .unwrap_or_else(|p| p.into_inner());
        state.requested = false;
        // A job queued behind a finishing writer may already be asleep.
        // It cannot enter until the returned guard is dropped.
        self.changed.notify_one();
        (!state.writing).then_some(Idle { _guard: state })
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.writing = false;
        if state.requested {
            self.0.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    #[test]
    fn a_busy_job_cannot_be_interrupted_or_block_the_following_job_on_timeout() {
        let turns = Turns::default();
        let job = turns.job();
        assert!(turns.idle(Duration::ZERO).is_none());
        drop(job);
        drop(turns.job());
        assert!(turns.idle(Duration::ZERO).is_some());
    }

    #[test]
    fn a_waiting_checkpoint_gets_one_turn_between_back_to_back_jobs() {
        let turns = Turns::default();
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let job = turns.job();
            let end = std::time::Instant::now() + Duration::from_secs(3);
            let other = tx.clone();
            let gate = &turns;
            let checkpointer = scope.spawn(move || {
                let _idle = gate.idle(Duration::from_secs(5)).unwrap();
                other.send(1).unwrap();
            });
            while !turns.state.lock().unwrap().requested {
                assert!(std::time::Instant::now() < end);
                thread::yield_now();
            }
            drop(job);
            let _next = turns.job();
            tx.send(2).unwrap();
            checkpointer.join().unwrap();
            assert_eq!(rx.recv().unwrap(), 1);
            assert_eq!(rx.recv().unwrap(), 2);
        });
    }
}
