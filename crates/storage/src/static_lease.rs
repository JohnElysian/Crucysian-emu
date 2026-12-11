//! Publication metadata leases. These do not hold a SQLite read transaction.
//! Acquire on a blocking worker; drop all clones before explicit shutdown.
use super::*;

const MAX_STATIC_LEASES: usize = 4096;

#[derive(Debug)]
struct LeaseToken(Arc<AtomicUsize>);
impl Drop for LeaseToken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
struct LeaseInner {
    // Drop the count before releasing the final authority handle.
    _token: LeaseToken,
    _owner: Arc<Shared>,
    generation: u64,
    manifest_sha256: String,
}
/// Prevents both static publication paths from changing this authority until
/// the last clone drops. It retains no SQLite snapshot and permits player writes
/// and checkpoints. External writers are outside this authority's contract.
#[derive(Clone)]
pub struct StaticPublicationGuard(Arc<LeaseInner>);
impl StaticPublicationGuard {
    pub fn generation(&self) -> u64 {
        self.0.generation
    }
    pub fn manifest_sha256(&self) -> &str {
        &self.0.manifest_sha256
    }
}
impl Storage {
    /// Atomically verify and lease the current publication on this exact
    /// authority's writer queue. Holding the lifecycle lock through the reply
    /// prevents shutdown racing a queued lease. The worker must never acquire
    /// that lock in this operation. This method blocks and is not for I/O/ticks.
    pub fn lease_static_publication(
        &self,
        generation: u64,
        manifest_sha256: &str,
    ) -> Result<StaticPublicationGuard> {
        if generation == 0
            || manifest_sha256.len() != 64
            || !manifest_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid("invalid expected static identity"));
        }
        let expected_hash = manifest_sha256.to_owned();
        let check_hash = expected_hash.clone();
        let counter = Arc::clone(&self.shared.static_leases);
        let (tx, rx) = mpsc::sync_channel(1);
        let state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        state
            .sender
            .as_ref()
            .ok_or(Error::WorkerStopped)?
            .send(Box::new(move |conn| {
                let outcome = (|| -> Result<LeaseToken> {
                    let publication =
                        static_import::read_published(conn)?.ok_or(Error::NotFound)?;
                    let current: i64 = conn.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
                        |r| r.get(0),
                    )?;
                    if publication.generation != generation
                        || publication.manifest_sha256 != check_hash
                        || u64::try_from(current).ok() != Some(generation)
                    {
                        return Err(Error::Conflict("static publication changed"));
                    }
                    counter
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                            if n < MAX_STATIC_LEASES {
                                n.checked_add(1)
                            } else {
                                None
                            }
                        })
                        .map_err(|_| Error::Conflict("too many static publication leases"))?;
                    Ok(LeaseToken(Arc::clone(&counter)))
                })();
                // The count token travels in the channel. If the receiver is gone,
                // dropping the result releases the count without touching Shared or
                // attempting to join the writer from its own thread.
                let _ = tx.send(outcome);
            }))
            .map_err(|_| Error::WorkerStopped)?;
        let token = rx.recv().map_err(|_| Error::WorkerStopped)??;
        let guard = StaticPublicationGuard(Arc::new(LeaseInner {
            _token: token,
            _owner: Arc::clone(&self.shared),
            generation,
            manifest_sha256: expected_hash,
        }));
        drop(state);
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abandoned_writer_reply_releases_lease_count() {
        let count = Arc::new(AtomicUsize::new(1));
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(LeaseToken(Arc::clone(&count))).unwrap();
        drop(receiver);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
}
