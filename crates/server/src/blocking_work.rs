//! Shared bounded admission for blocking preparation and service work.
//! Capacity belongs to the actual job, including after its caller disconnects.
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{runtime::Handle, sync::Semaphore, task::JoinHandle};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingWorkError {
    InvalidCapacity,
    RuntimeUnavailable,
    Busy,
    Closed,
    WorkerFailed,
}
impl std::fmt::Display for BlockingWorkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidCapacity => "invalid blocking-work capacity",
            Self::RuntimeUnavailable => "blocking-work runtime unavailable",
            Self::Busy => "blocking-work capacity reached",
            Self::Closed => "blocking-work admission closed",
            Self::WorkerFailed => "blocking-work worker failed",
        })
    }
}
impl std::error::Error for BlockingWorkError {}

/// A clone shares one admission limit. A job runs at once while a slot is free,
/// otherwise it waits in line (without blocking an I/O thread) and runs when one
/// frees. Composition should pass the same gate to related services instead of
/// making one per call.
#[derive(Clone)]
pub struct BlockingWork {
    slots: Arc<Semaphore>,
    /// Places in line for a slot.
    waiting: Arc<Semaphore>,
    /// CPU-heavy jobs, such as encrypting a very large reply. A small share of the
    /// cores, so everyone's normal traffic always has a core to run on.
    heavy: Arc<Semaphore>,
    capacity: usize,
}
impl BlockingWork {
    /// A pool of `capacity` slots with the configuration's other defaults (tests).
    pub fn new(capacity: usize) -> Result<Self, BlockingWorkError> {
        let defaults = crucysian_tools::ServerLimits::default();
        Self::with_limits(capacity, defaults.blocking_waiting_per_job, defaults.heavy_jobs())
    }
    /// `[limits]` blocking_jobs, blocking_waiting_per_job and heavy_jobs. A call to
    /// arms brings thousands of pilots' calls at once: they wait their turn, in
    /// order, each bounded by its caller's own deadline, instead of being refused
    /// while every slot is busy. Only past the waiting room is a job refused.
    pub fn with_limits(
        capacity: usize,
        waiting_per_slot: usize,
        heavy: usize,
    ) -> Result<Self, BlockingWorkError> {
        if capacity == 0 || waiting_per_slot == 0 || heavy == 0 {
            return Err(BlockingWorkError::InvalidCapacity);
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(capacity)),
            waiting: Arc::new(Semaphore::new(capacity.saturating_mul(waiting_per_slot))),
            heavy: Arc::new(Semaphore::new(heavy)),
            capacity,
        })
    }
    /// Waits its turn behind other heavy jobs only, then runs like any other job.
    pub async fn submit_heavy<F, T>(&self, operation: F) -> Result<BlockingJob<T>, BlockingWorkError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let heavy = self
            .heavy
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BlockingWorkError::Closed)?;
        self.submit_when_available(move || {
            let _heavy = heavy;
            operation()
        })
        .await
    }

    pub fn in_flight(&self) -> usize {
        self.capacity - self.slots.available_permits()
    }
    pub fn close(&self) {
        self.slots.close();
        self.waiting.close();
    }

    /// The permit moves into the submitted closure. Dropping the returned job
    /// neither cancels it nor releases admission while its work is still waiting
    /// or running: a submitted job always runs. Operations must enforce their own
    /// I/O deadlines and bounded inputs.
    pub fn submit<F, T>(&self, operation: F) -> Result<BlockingJob<T>, BlockingWorkError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let runtime = Handle::try_current().map_err(|_| BlockingWorkError::RuntimeUnavailable)?;
        let refused = |error| match error {
            tokio::sync::TryAcquireError::NoPermits => BlockingWorkError::Busy,
            tokio::sync::TryAcquireError::Closed => BlockingWorkError::Closed,
        };
        let task = match self.slots.clone().try_acquire_owned() {
            Ok(permit) => runtime.spawn_blocking(move || {
                let _permit = permit;
                Ok(operation())
            }),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                let place = self.waiting.clone().try_acquire_owned().map_err(refused)?;
                let slots = Arc::clone(&self.slots);
                runtime.spawn(async move {
                    let permit = slots
                        .acquire_owned()
                        .await
                        .map_err(|_| BlockingWorkError::Closed)?;
                    drop(place);
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        operation()
                    })
                    .await
                    .map_err(|_| BlockingWorkError::WorkerFailed)
                })
            }
            Err(error) => return Err(refused(error)),
        };
        Ok(BlockingJob { task })
    }
    /// Fair asynchronous admission for the single bounded skills coordinator.
    /// Network callers use `submit` to avoid creating application wait queues.
    /// Dropping this future cancels the semaphore waiter and its owned closure;
    /// after admission, the normal job retains its permit through completion.
    pub async fn submit_when_available<F, T>(
        &self,
        operation: F,
    ) -> Result<BlockingJob<T>, BlockingWorkError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let runtime = Handle::try_current().map_err(|_| BlockingWorkError::RuntimeUnavailable)?;
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BlockingWorkError::Closed)?;
        let task = runtime.spawn_blocking(move || {
            let _permit = permit;
            Ok(operation())
        });
        Ok(BlockingJob { task })
    }
}

/// An awaitable result, not a cancellation guarantee. Running durable work can
/// finish after this handle is dropped; callers must reconcile committed state.
pub struct BlockingJob<T> {
    task: JoinHandle<Result<T, BlockingWorkError>>,
}
impl<T> Future for BlockingJob<T> {
    type Output = Result<T, BlockingWorkError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().task)
            .poll(cx)
            .map(|result| result.map_err(|_| BlockingWorkError::WorkerFailed)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    use tokio::{sync::oneshot, time::timeout};

    #[tokio::test(flavor = "current_thread")]
    async fn canceled_result_keeps_capacity_and_work_stays_off_runtime_thread()
    -> Result<(), Box<dyn std::error::Error>> {
        let gate = BlockingWork::new(1)?;
        assert!(matches!(
            BlockingWork::new(0),
            Err(BlockingWorkError::InvalidCapacity)
        ));
        let runtime_thread = std::thread::current().id();
        let (started, ready) = oneshot::channel();
        let (release, held) = mpsc::channel();
        let job = gate.submit(move || {
            let _ = started.send(std::thread::current().id());
            held.recv().expect("release sender");
            7
        })?;
        assert_ne!(
            timeout(Duration::from_secs(5), ready).await??,
            runtime_thread
        );
        drop(job);
        assert_eq!(gate.in_flight(), 1);
        // A full gate puts the next job in line; it runs once the slot frees.
        let queued = gate.clone().submit(|| 40)?;
        release.send(())?;
        assert_eq!(timeout(Duration::from_secs(5), queued).await??, 40);
        timeout(Duration::from_secs(5), async {
            while gate.in_flight() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(gate.submit(|| 41)?.await?, 41);
        Ok(())
    }
    #[tokio::test(flavor = "current_thread")]
    async fn fair_wait_cancels_without_running_and_close_releases_waiter()
    -> Result<(), Box<dyn std::error::Error>> {
        let gate = BlockingWork::new(1)?;
        let (started, ready) = oneshot::channel();
        let (release, held) = mpsc::channel();
        let running = gate.submit(move || {
            let _ = started.send(());
            held.recv().expect("release")
        })?;
        ready.await?;
        let (executed, observed) = oneshot::channel::<()>();
        let mut waiting = Box::pin(gate.submit_when_available(move || {
            let _ = executed.send(());
        }));
        std::future::poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(waiting);
        assert!(
            observed.await.is_err(),
            "canceled waiting closure must never run"
        );
        let mut closed = Box::pin(gate.submit_when_available(|| 7));
        std::future::poll_fn(|cx| {
            assert!(closed.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        gate.close();
        assert!(matches!(closed.await, Err(BlockingWorkError::Closed)));
        assert!(matches!(gate.submit(|| 0), Err(BlockingWorkError::Closed)));
        release.send(())?;
        running.await?;
        assert_eq!(gate.in_flight(), 0);
        Ok(())
    }
}
