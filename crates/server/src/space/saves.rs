//! Group already pending periodic saves from independent solar systems.
//! An owner retains its immutable samples until the transaction receipt.
//! Fitting, departures and losses still save in their own transactions.
use super::{Checkpoint, Command, SpaceService, mpsc, oneshot};
use crucysian_storage::combat_checkpoint::MAX_CHECKPOINT_BATCH;
use std::sync::{Arc, OnceLock, Weak};

struct Request {
    samples: Vec<Checkpoint>,
    done: oneshot::Sender<bool>,
}

#[derive(Default)]
pub(super) struct Queue(OnceLock<mpsc::Sender<Request>>);

impl Queue {
    pub(super) fn submit(
        &self,
        space: &Arc<SpaceService>,
        samples: Vec<Checkpoint>,
        done: oneshot::Sender<bool>,
    ) {
        let sender = self.0.get_or_init(|| {
            let (sender, inbox) = mpsc::channel(512);
            tokio::spawn(run(Arc::downgrade(space), inbox));
            sender
        });
        // A full inbox drops the sender. The owner treats a closed receipt
        // as a failed save, restoring its dirty set for the next evolution.
        let _ = sender.try_send(Request { samples, done });
    }
}

type Receipt = (u64, oneshot::Sender<bool>);
struct Batch {
    samples: Vec<Checkpoint>,
    receipts: Vec<Receipt>,
}

impl Batch {
    fn take(first: Request, inbox: &mut mpsc::Receiver<Request>) -> (Self, Option<Request>) {
        let mut batch = Self {
            samples: Vec::new(),
            receipts: Vec::new(),
        };
        let mut next = Some(first);
        // Never wait to fill a batch, split an owner's request or overtake
        // the first request that cannot fit. At most one in flight per park.
        while let Some(request) = next.take() {
            if batch.samples.len() + request.samples.len() > MAX_CHECKPOINT_BATCH {
                return (batch, Some(request));
            }
            if let Some(sample) = request.samples.first() {
                batch.receipts.push((sample.system, request.done));
                if batch.samples.is_empty() {
                    batch.samples = request.samples;
                } else {
                    batch.samples.extend(request.samples);
                }
            }
            if batch.samples.len() == MAX_CHECKPOINT_BATCH {
                break;
            }
            next = inbox.try_recv().ok();
        }
        (batch, None)
    }
}

async fn run(space: Weak<SpaceService>, mut inbox: mpsc::Receiver<Request>) {
    let mut next = None;
    loop {
        let first = match next.take() {
            Some(first) => first,
            None => match inbox.recv().await {
                Some(request) => request,
                None => break,
            },
        };
        if first.samples.is_empty() || first.samples.len() > MAX_CHECKPOINT_BATCH {
            let _ = first.done.send(false);
            continue;
        }
        let Some(service) = space.upgrade() else {
            break;
        };
        let (batch, remaining) = Batch::take(first, &mut inbox);
        next = remaining;
        let worker = Arc::clone(&service);
        let job = service
            .work
            .submit_when_available(move || worker.persist_combat_samples(batch.samples, true))
            .await;
        let success = match job {
            Ok(job) => match job.await {
                Ok(Ok(())) => true,
                Ok(Err(error)) => {
                    eprintln!("space: combat checkpoint will retry: {error:#}");
                    false
                }
                Err(_) => false,
            },
            Err(_) => false,
        };
        for (system, done) in batch.receipts {
            if done.send(success).is_ok() && success {
                let _ = service.send_existing(system, Command::CheckpointProgress);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(system: u64, count: usize) -> (Request, oneshot::Receiver<bool>) {
        let (done, receipt) = oneshot::channel();
        let samples = (0..count)
            .map(|i| Checkpoint {
                character: i as u64,
                ship: i as u64,
                context: 3,
                system,
                at: 100,
                sequence: 1,
                position: [1., 2., 3.],
                state: None,
                aggression: Vec::new(),
            })
            .collect();
        (Request { samples, done }, receipt)
    }
    #[test]
    fn whole_systems_share_a_transaction_in_admission_order_and_keep_separate_receipts() {
        let (sender, mut inbox) = mpsc::channel(4);
        let (a, mut ra) = request(5, MAX_CHECKPOINT_BATCH - 5);
        let (b, mut rb) = request(8, 4);
        let (c, mut rc) = request(4, 2);
        let (d, _rd) = request(9, 1);
        assert!(sender.try_send(b).is_ok());
        assert!(sender.try_send(c).is_ok());
        assert!(sender.try_send(d).is_ok());
        let (batch, next) = Batch::take(a, &mut inbox);
        assert_eq!(batch.samples.len(), MAX_CHECKPOINT_BATCH - 1);
        assert_eq!(batch.samples.last().unwrap().system, 8);
        for (_, done) in batch.receipts {
            done.send(true).unwrap();
        }
        assert!(ra.try_recv().unwrap() && rb.try_recv().unwrap());
        assert!(matches!(
            rc.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let (batch, next) = Batch::take(next.unwrap(), &mut inbox);
        assert!(next.is_none());
        assert_eq!(
            batch.samples.iter().map(|c| c.system).collect::<Vec<_>>(),
            [4, 4, 9]
        );
        drop(batch);
        assert!(matches!(
            rc.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }
}
