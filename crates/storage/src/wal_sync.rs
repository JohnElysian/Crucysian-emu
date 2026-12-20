//! One turn of the background durability worker. A WAL can keep receiving
//! writes during a passive checkpoint. Its high-water mark then includes
//! frames already copied to the database and can grow indefinitely.
use super::{CHECKPOINT_FRAMES, Result, SYNC_INTERVAL};
use rusqlite::{Connection, MAIN_DB, wal::CheckpointMode};
use std::{
    fs::OpenOptions,
    path::Path,
    time::{Duration, Instant},
};

#[cfg(windows)]
mod reserve;
mod reclaim;
#[cfg(all(test, windows))]
mod sustained;
mod traffic;
mod turn;
pub(super) use traffic::Traffic;
pub(super) use turn::Turns;

// Try to reuse the file at an already scheduled checkpoint before a
// sustained stream of writes saturates a mechanical drive. The tail
// limits bound the number of page writes under the writer lock.
const WINDOWS_FIRST_REUSE: u64 = 2 * CHECKPOINT_FRAMES;
const RECYCLE_FRAMES: u64 = if cfg!(windows) { 32_768 } else { 65_536 };
const PRESSURE_FRAMES: u64 = RECYCLE_FRAMES + RECYCLE_FRAMES / 2;
const DRAIN_TAIL: u64 = 2_048;
const RESTART_TAIL: u64 = 128;
// The extra burst allowed during a compact Windows preflush must fit
// in the same 4 MiB copy as 4,096 one-KiB pages.
const COMPACT_COPY_BYTES: u64 = 4 * 1024 * 1024;
// On a mechanical Windows volume give SQLite time for a few more retries
// when the writer is appending. This limits lock waits, not the disk flush.
pub(super) const RESTART_WAIT: Duration =
    Duration::from_millis(if cfg!(windows) { 60 } else { 10 });
const SLOW_DRAIN: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
    frames: u64,
    copied: u64,
}

impl Progress {
    fn pending(self) -> u64 {
        self.frames.saturating_sub(self.copied)
    }

    fn plan(self, allow_drain: bool) -> Work {
        let pending = self.pending();
        if pending == 0 {
            Work::Sync
        } else if allow_drain
            && (self.frames >= PRESSURE_FRAMES
                || (self.frames >= RECYCLE_FRAMES && pending <= DRAIN_TAIL))
        {
            Work::Drain(self)
        } else if pending >= CHECKPOINT_FRAMES {
            Work::Checkpoint
        } else {
            Work::Sync
        }
    }

    fn can_restart_after(self, before: Self, elapsed: Duration) -> bool {
        let limit = if self.frames >= PRESSURE_FRAMES {
            DRAIN_TAIL
        } else {
            RESTART_TAIL
        };
        // RESTART holds the writer lock through the copy and database flush.
        // Skip this optional phase if the drain took half the sync interval.
        self.frames >= before.frames
            && self.copied > before.copied
            && (1..=limit).contains(&self.pending())
            && elapsed < SYNC_INTERVAL / 2
    }

    fn final_tail(self, before: Self, after: Self, elapsed: Duration, page_size: u64) -> bool {
        if self.copied != after.copied || self.frames < after.frames {
            return false;
        }
        if self.can_restart_after(before, elapsed) {
            return true;
        }
        // Compact Windows files can receive several thousand new frames
        // during the preflush. Keep the ordinary, smaller entry threshold
        // and admit only a fast burst within the existing byte budget.
        matches!(page_size, 512 | 1024)
            && after.frames >= PRESSURE_FRAMES * 4
            && elapsed < SLOW_DRAIN
            && after.can_restart_after(before, elapsed)
            && self.pending() <= COMPACT_COPY_BYTES / page_size
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Sync,
    Checkpoint,
    Drain(Progress),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drain {
    Copied,
    Recycled,
    Deferred,
}

#[derive(Default)]
pub(super) struct Maintenance<'a> {
    next_drain: Option<Instant>,
    follow_up_head: Option<u64>,
    turns: Option<&'a Turns>,
    initial_frames: u64,
    page_size: u64,
}

impl<'a> Maintenance<'a> {
    pub(super) fn new(turns: &'a Turns, page_size: u64) -> Self {
        // Compact pages come from many scattered edits in the same OS
        // block. Give SQLite a chance to coalesce them before copying
        // back to the main file. Sync the WAL at the normal interval.
        let pages = (CHECKPOINT_FRAMES * 4096) / page_size.clamp(512, 4096);
        Self {
            next_drain: None,
            follow_up_head: None,
            turns: cfg!(windows).then_some(turns),
            initial_frames: if page_size == 512 { 2 * pages } else { pages.min(RECYCLE_FRAMES) },
            page_size,
        }
    }
    fn due(&self, now: Instant) -> bool {
        self.next_drain.is_none_or(|next| now >= next)
    }

    fn small_follow_up(&self, state: Progress) -> bool {
        // A slow flush can use up the restart budget even after PASSIVE has
        // copied its entire snapshot. On a busy spindle ten more seconds of
        // appends can make every following copy slow too. Allow one small
        // catch-up on the next scheduled sync, only after SQLite confirms
        // progress past that head. A pinned reader cannot qualify on a
        // partial copy. A reset to a shorter log cannot qualify either.
        self.follow_up_head
            .is_some_and(|head| state.copied >= head && (1..=DRAIN_TAIL).contains(&state.pending()))
    }

    fn plan(&self, state: Progress, now: Instant) -> Work {
        let due = self.due(now);
        // A Windows checkpoint at 64 MiB can spend its entire budget
        // flushing dirty pages. At that point its head is already copied.
        // Waiting for the independent 128 MiB drain threshold would lose
        // the short interval in which only a small tail remains.
        if !due && self.small_follow_up(state) {
            return Work::Drain(state);
        }
        match state.plan(due) {
            Work::Checkpoint
                if self.turns.is_some() && due && state.frames >= WINDOWS_FIRST_REUSE =>
            {
                Work::Drain(state)
            }
            other => other,
        }
    }

    fn record(&mut self, before: Progress, outcome: Option<Drain>, start: Instant, end: Instant) {
        // Only skip optional reuse attempts. Each turn still runs the usual
        // WAL sync or passive checkpoint, even while a reader stays pinned.
        let elapsed = end.duration_since(start);
        // A turn admitted during cooldown cannot grant another early turn.
        // It runs the same passive copy, preflush, writer and tail checks.
        self.follow_up_head = (self.turns.is_some()
            && self.due(start)
            && before.frames >= WINDOWS_FIRST_REUSE
            && outcome == Some(Drain::Deferred)
            && elapsed >= SYNC_INTERVAL / 2)
            .then_some(before.frames);
        if elapsed >= SLOW_DRAIN || matches!(outcome, None | Some(Drain::Deferred)) {
            self.next_drain = Some(end + RETRY_DELAY);
        }
    }

    pub(super) fn turn(
        &mut self,
        conn: &Connection,
        wal: &Path,
        high_water: u64,
    ) -> Result<&'static str> {
        let work = if high_water < self.initial_frames.max(CHECKPOINT_FRAMES) {
            Work::Sync
        } else {
            match progress(conn) {
                Ok(Some(state)) => self.plan(state, Instant::now()),
                Ok(None) => Work::Sync,
                Err(e) if busy(&e) => Work::Sync,
                Err(e) => {
                    self.follow_up_head = None;
                    sync_file(wal)?;
                    return Err(e.into());
                }
            }
        };
        let result = self.perform(conn, wal, work);
        if std::env::var_os("CRUCYSIAN_WAL_TRAFFIC").is_some()
            && let Ok(Some(head)) = progress(conn)
        {
            eprintln!(
                "wal turn {:?} -> {} frames={} copied={} tail={}",
                work,
                result.as_ref().copied().unwrap_or("error"),
                head.frames,
                head.copied,
                head.pending()
            );
        }
        result
    }

    fn perform(&mut self, conn: &Connection, wal: &Path, work: Work) -> Result<&'static str> {
        // Consume the opportunity even when this sync found a pinned
        // reader, an oversized tail or no usable progress information.
        // Drain turns replace the hint in record(), including on error.
        if !matches!(work, Work::Drain(_)) {
            self.follow_up_head = None;
        }
        match work {
            Work::Sync => {
                sync_file(wal)?;
                Ok("sync")
            }
            Work::Checkpoint => {
                passive(conn, wal)?;
                Ok("checkpoint")
            }
            Work::Drain(before) => {
                let started = Instant::now();
                let follow_up = !self.due(started) && self.small_follow_up(before);
                let outcome = passive(conn, wal).and_then(|drained| {
                    if let Some(turns) = self.turns
                        && reclaim::due(before, self.page_size)
                    {
                        return reclaim::finish(conn, wal, turns, before, self.page_size, started, || {
                            flush_database(conn)
                        });
                    }
                    if !drained {
                        // A transient reader can lag a high-throughput snapshot
                        // by just one transaction. Give a shrinking tail one
                        // passive retry. No writer is gated in either pass.
                        if self.turns.is_some()
                            && !follow_up
                            && before.frames >= PRESSURE_FRAMES
                            && let Some(head) = inspect_head(conn)?
                            && can_retry_partial(before, head, started.elapsed())
                        {
                            let second = Instant::now();
                            if passive(conn, wal)? {
                                return finish_drain(conn, head, second, self.turns);
                            }
                        }
                        return Ok(Drain::Deferred);
                    }
                    if self.turns.is_some() && !follow_up && before.frames >= WINDOWS_FIRST_REUSE {
                        return catch_up(conn, wal, before, started, self.turns);
                    }
                    finish_drain(conn, before, started, self.turns)
                });
                self.record(
                    before,
                    outcome.as_ref().ok().copied(),
                    started,
                    Instant::now(),
                );
                Ok(match outcome? {
                    Drain::Recycled if follow_up => "recycle after slow copy",
                    Drain::Deferred if follow_up => "deferred after slow copy",
                    Drain::Copied => "checkpoint",
                    Drain::Recycled => "recycle",
                    Drain::Deferred => "deferred",
                })
            }
        }
    }
}

fn busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
}

fn progress(conn: &Connection) -> rusqlite::Result<Option<Progress>> {
    // SQLite reads its own shared state, including resets and partial
    // progress made by backups. No need to guess a generation from the
    // size of the WAL file, which usually stays allocated after a reset.
    let (frames, copied) = conn.wal_checkpoint_v2(Some(MAIN_DB), CheckpointMode::NOOP)?;
    Ok((copied >= 0 && frames >= copied).then_some(Progress {
        frames: frames as u64,
        copied: copied as u64,
    }))
}

fn sync_file(path: &Path) -> Result<()> {
    OpenOptions::new().write(true).open(path)?.sync_data()?;
    Ok(())
}

fn passive(conn: &Connection, wal: &Path) -> Result<bool> {
    // A pinned reader or concurrent checkpoint can prevent even the first
    // page from moving. Always flush the committed log in that case.
    match conn.wal_checkpoint_v2(Some(MAIN_DB), CheckpointMode::PASSIVE) {
        Ok((total, done)) if total >= 0 && done == total => Ok(true),
        Ok(_) => {
            sync_file(wal)?;
            Ok(false)
        }
        Err(e) => {
            sync_file(wal)?;
            if busy(&e) { Ok(false) } else { Err(e.into()) }
        }
    }
}

// A successful passive checkpoint can finish with another burst of
// commits behind its original head. Waiting for the next five-second turn
// at that point leaves SQLite extending the file while the disk is busy.
// Take at most one more PASSIVE snapshot. No writer gate is held here.
// Never follow a pinned snapshot or chase unbounded traffic. The fresh
// copy must still pass all restart, preflush and final live-tail checks.
fn catch_up(
    conn: &Connection,
    wal: &Path,
    before: Progress,
    started: Instant,
    turns: Option<&Turns>,
) -> Result<Drain> {
    let head = match progress(conn) {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(Drain::Deferred),
        Err(e) if busy(&e) => return Ok(Drain::Deferred),
        Err(e) => return Err(e.into()),
    };
    if needs_catch_up(before, head, started.elapsed()) {
        let second = Instant::now();
        if !passive(conn, wal)? {
            return Ok(Drain::Deferred);
        }
        return finish_drain(conn, head, second, turns);
    }
    finish_drain(conn, before, started, turns)
}

fn inspect_head(conn: &Connection) -> Result<Option<Progress>> {
    match progress(conn) {
        Ok(state) => Ok(state),
        Err(e) if busy(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn can_retry_partial(before: Progress, head: Progress, elapsed: Duration) -> bool {
    elapsed < SLOW_DRAIN
        && before.pending() >= CHECKPOINT_FRAMES
        && head.frames >= before.frames
        && head.copied > before.copied
        && before.frames.saturating_sub(head.copied) <= RESTART_TAIL
        && (1..=(before.pending() / 4).min(CHECKPOINT_FRAMES)).contains(&head.pending())
}

fn needs_catch_up(before: Progress, head: Progress, elapsed: Duration) -> bool {
    // At high throughput a completed copy can leave more than a restart's
    // budget appended behind it. Allow one *passive* pass over a shrinking
    // tail. This never increases the amount eligible for a writer lock.
    let limit = if before.frames >= PRESSURE_FRAMES && elapsed < SLOW_DRAIN {
        (before.pending() / 4).clamp(DRAIN_TAIL, CHECKPOINT_FRAMES)
    } else {
        DRAIN_TAIL
    };
    head.copied >= before.frames
        && (1..=limit).contains(&head.pending())
        && (head.pending() > RESTART_TAIL / 4 || elapsed >= SYNC_INTERVAL / 2)
}

fn finish_drain(
    conn: &Connection,
    before: Progress,
    started: Instant,
    turns: Option<&Turns>,
) -> Result<Drain> {
    finish_with(conn, before, started, turns, || flush_database(conn))
}

fn flush_database(_conn: &Connection) -> Result<()> {
    // Concurrent appends can leave dirty database pages after PASSIVE.
    // Flush before taking the writer turn. SQLite still does its own syncs.
    // A second open/close on POSIX could release process-wide locks.
    #[cfg(windows)]
    if let Some(path) = _conn.path().filter(|path| !path.is_empty()) {
        sync_file(Path::new(path))?;
    }
    Ok(())
}

fn finish_with(
    conn: &Connection,
    before: Progress,
    started: Instant,
    turns: Option<&Turns>,
    flush: impl FnOnce() -> Result<()>,
) -> Result<Drain> {
    // PASSIVE reports its original head. Writers can append or rewind
    // during either phase. Never use a stale tail to approve a restart.
    let Some(after) = inspect_head(conn)? else {
        return Ok(Drain::Deferred);
    };
    if after.frames < before.frames || after.pending() == 0 {
        return Ok(Drain::Copied);
    }
    if !after.can_restart_after(before, started.elapsed()) {
        return Ok(Drain::Deferred);
    }
    let page_size = if turns.is_some() && after.frames >= PRESSURE_FRAMES * 4 {
        conn.pragma_query_value(Some("main"), "page_size", |r| r.get::<_, u64>(0))
            .unwrap_or_default()
    } else {
        0
    };
    let copying = started.elapsed();
    flush()?;
    if turns.is_some() && started.elapsed().saturating_sub(copying) >= SLOW_DRAIN {
        eprintln!(
            "wal preflush: head {} frames, tail {} frames before flush, passive {} ms, preflush {} ms",
            after.frames,
            after.pending(),
            copying.as_millis(),
            started.elapsed().saturating_sub(copying).as_millis()
        );
    }
    // Continuous appends can win every SQLite busy retry while the log
    // keeps growing. Only coordinate the small tail. The passive copy and
    // the potentially slow preflush above never block a new writer job.
    let idle = if let Some(turns) = turns {
        if started.elapsed() >= SYNC_INTERVAL / 2 {
            return Ok(Drain::Deferred);
        }
        let Some(guard) = turns.idle(RESTART_WAIT) else {
            return Ok(Drain::Deferred);
        };
        Some(guard)
    } else {
        None
    };
    let Some(latest) = inspect_head(conn)? else {
        return Ok(Drain::Deferred);
    };
    if latest.frames < after.frames || latest.pending() == 0 {
        return Ok(Drain::Copied);
    }
    if !latest.final_tail(before, after, started.elapsed(), page_size) {
        return Ok(Drain::Deferred);
    }
    restart(conn, idle, latest, started, copying)
}

fn restart(
    conn: &Connection,
    idle: Option<turn::Idle<'_>>,
    latest: Progress,
    started: Instant,
    copying: Duration,
) -> Result<Drain> {
    let locked = Instant::now();
    let result = conn.wal_checkpoint_v2(Some(MAIN_DB), CheckpointMode::RESTART);
    let restart = locked.elapsed();
    drop(idle);
    if restart >= Duration::from_millis(150) {
        eprintln!(
            "wal reuse: passive {} ms, preflush {} ms, tail {} frames, restart {} ms",
            copying.as_millis(),
            locked
                .duration_since(started)
                .saturating_sub(copying)
                .as_millis(),
            latest.pending(),
            restart.as_millis()
        );
    }
    match result {
        Ok(_) => Ok(Drain::Recycled),
        Err(e) if busy(&e) => {
            // A RESTART which cannot get the lock can still copy most of
            // the log. Report this separately from a reader pinning the
            // original snapshot or a growing tail during the first pass.
            if let Ok(Some(state)) = progress(conn) {
                eprintln!(
                    "wal reuse busy: {} frames, {} pending, {} ms",
                    state.frames,
                    state.pending(),
                    restart.as_millis()
                );
            }
            Ok(Drain::Deferred)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_can_finish_an_ordinary_copy_early_but_never_during_cooldown() {
        let turns = Turns::default();
        let mut m = Maintenance {
            turns: Some(&turns),
            ..Default::default()
        };
        let at = Instant::now();
        let work = |frames, pending| Progress {
            frames,
            copied: frames - pending,
        };
        let ready = work(WINDOWS_FIRST_REUSE, CHECKPOINT_FRAMES);
        assert_eq!(m.plan(ready, at), Work::Drain(ready));
        assert_eq!(
            m.plan(work(WINDOWS_FIRST_REUSE - 1, CHECKPOINT_FRAMES), at),
            Work::Checkpoint
        );
        assert_eq!(
            m.plan(work(WINDOWS_FIRST_REUSE, CHECKPOINT_FRAMES - 1), at),
            Work::Sync
        );
        assert_eq!(Maintenance::default().plan(ready, at), Work::Checkpoint);
        m.record(ready, Some(Drain::Deferred), at, at);
        assert_eq!(m.plan(ready, at), Work::Checkpoint);
        assert_eq!(m.plan(ready, at + RETRY_DELAY), Work::Drain(ready));
    }

    #[test]
    fn short_pages_keep_the_byte_budget_and_fast_passes_never_raise_the_locked_limit() {
        let turns = Turns::default();
        let short = Maintenance::new(&turns, 1024);
        let regular = Maintenance::new(&turns, 4096);
        assert_eq!(short.initial_frames * 1024, regular.initial_frames * 4096);
        let small = Maintenance::new(&turns, 512);
        assert_eq!(small.initial_frames * 512, 64 * 1024 * 1024);
        let before = Progress {
            frames: PRESSURE_FRAMES,
            copied: 0,
        };
        let head = Progress {
            frames: before.frames + 4096,
            copied: before.frames,
        };
        assert!(needs_catch_up(before, head, Duration::from_millis(230)));
        assert!(!head.can_restart_after(before, Duration::ZERO));
        assert!(!needs_catch_up(before, head, SLOW_DRAIN));
        let pinned = Progress {
            copied: before.frames - 1,
            ..head
        };
        assert!(!needs_catch_up(before, pinned, Duration::ZERO));
        let busy = Progress {
            frames: before.frames + CHECKPOINT_FRAMES + 1,
            ..head
        };
        assert!(!needs_catch_up(before, busy, Duration::ZERO));
    }

    #[test]
    fn only_a_small_compact_tail_may_absorb_a_fast_preflush_burst() {
        let before = Progress {
            frames: PRESSURE_FRAMES * 5,
            copied: 0,
        };
        let after = Progress {
            frames: before.frames + 960,
            copied: before.frames,
        };
        let fresh = |extra| Progress {
            frames: before.frames + extra,
            ..after
        };
        let quick = Duration::from_millis(500);
        assert!(fresh(3200).final_tail(before, after, quick, 1024));
        for size in [0, 2048, 4096] {
            assert!(!fresh(3200).final_tail(before, after, quick, size));
        }
        assert!(!fresh(3200).final_tail(before, after, SLOW_DRAIN, 1024));
        assert!(!fresh(4097).final_tail(before, after, quick, 1024));
        assert!(fresh(8192).final_tail(before, after, quick, 512));
        assert!(!fresh(8193).final_tail(before, after, quick, 512));
        assert!(!fresh(8192).final_tail(before, after, SLOW_DRAIN, 512));
        assert!(!fresh(800).final_tail(before, after, quick, 512));
        assert!(!fresh(3200).final_tail(before, fresh(2100), quick, 512));
        let changed = Progress {
            copied: after.copied + 1,
            ..fresh(3200)
        };
        assert!(!changed.final_tail(before, after, quick, 512));
    }

    #[test]
    fn only_a_fast_copy_with_a_short_reader_lag_earns_a_passive_retry() {
        let before = Progress {
            frames: PRESSURE_FRAMES,
            copied: 0,
        };
        let head = Progress {
            frames: before.frames + 3000,
            copied: before.frames - 20,
        };
        assert!(can_retry_partial(before, head, Duration::from_millis(123)));
        assert!(!can_retry_partial(before, head, SLOW_DRAIN));
        assert!(!can_retry_partial(
            before,
            Progress {
                frames: before.frames - 1,
                ..head
            },
            Duration::ZERO
        ));
        assert!(!can_retry_partial(
            before,
            Progress {
                copied: head.copied - RESTART_TAIL,
                ..head
            },
            Duration::ZERO
        ));
        assert!(!can_retry_partial(
            before,
            Progress {
                frames: head.frames + CHECKPOINT_FRAMES,
                ..head
            },
            Duration::ZERO
        ));
        assert!(!can_retry_partial(head, head, Duration::ZERO));
    }

    #[test]
    fn a_second_pass_requires_a_complete_copy_and_a_bounded_live_tail() {
        let before = Progress {
            frames: WINDOWS_FIRST_REUSE,
            copied: 0,
        };
        let tail = |n| Progress {
            frames: before.frames + n,
            copied: before.frames,
        };
        assert!(!needs_catch_up(before, tail(0), SYNC_INTERVAL));
        assert!(!needs_catch_up(before, tail(1), Duration::ZERO));
        assert!(needs_catch_up(before, tail(1), SYNC_INTERVAL));
        assert!(needs_catch_up(before, tail(RESTART_TAIL), Duration::ZERO));
        assert!(needs_catch_up(before, tail(DRAIN_TAIL), SYNC_INTERVAL));
        assert!(!needs_catch_up(before, tail(DRAIN_TAIL + 1), SYNC_INTERVAL));
        assert!(!needs_catch_up(
            before,
            Progress {
                copied: before.frames - 1,
                ..tail(8)
            },
            SYNC_INTERVAL
        ));
        assert!(!needs_catch_up(
            before,
            Progress {
                frames: 2,
                copied: 1
            },
            SYNC_INTERVAL
        ));
    }

    #[test]
    fn catching_up_keeps_a_live_snapshot_and_every_committed_row() -> Result<()> {
        for pinned in [true, false] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("busy.sqlite");
            let wal = dir.path().join("busy.sqlite-wal");
            let writer = super::super::open_configured(&db, 4)?;
            writer.execute_batch(
                "CREATE TABLE batches(id INTEGER PRIMARY KEY); INSERT INTO batches VALUES(1)",
            )?;
            let worker = super::super::open_configured(&db, 4)?;
            worker.busy_timeout(Duration::ZERO)?;
            let reader = super::super::open_reader(&db, 4)?;
            let count = |c: &Connection| {
                c.query_row("SELECT count(*) FROM batches", [], |r| r.get::<_, u64>(0))
            };
            reader.execute_batch("BEGIN")?;
            assert_eq!(count(&reader)?, 1);
            let before = progress(&worker)?.unwrap();
            assert!(passive(&worker, &wal)?);
            for id in 2..=RESTART_TAIL + 2 {
                writer.execute("INSERT INTO batches VALUES(?1)", [id])?;
            }
            let head = progress(&worker)?.unwrap();
            assert!(needs_catch_up(before, head, Duration::ZERO));
            if !pinned {
                reader.execute_batch("COMMIT")?;
            }
            let turns = Turns::default();
            let out = catch_up(&worker, &wal, before, Instant::now(), Some(&turns))?;
            if pinned {
                assert_eq!(out, Drain::Deferred);
                assert_eq!(count(&reader)?, 1);
                reader.execute_batch("COMMIT")?;
            } else {
                assert_eq!(out, Drain::Copied);
                assert_eq!(progress(&worker)?.unwrap().pending(), 0);
            }
            let _turn = turns.job();
            writer.execute_batch("INSERT INTO batches VALUES(0)")?;
            if !pinned {
                assert!(progress(&worker)?.unwrap().frames < head.frames);
            }
            assert_eq!(count(&reader)?, RESTART_TAIL + 3);
        }
        Ok(())
    }

    #[test]
    fn overlapping_writer_cannot_be_reported_as_a_successful_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("writer.sqlite");
        let wal = dir.path().join("writer.sqlite-wal");
        let writer = super::super::open_configured(&db, 4)?;
        writer.execute_batch("CREATE TABLE log(n); INSERT INTO log VALUES(1)")?;
        let worker = Connection::open(&db)?;
        worker.busy_timeout(RESTART_WAIT)?;
        let _: String = worker.pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))?;
        let reader = Connection::open(&db)?;
        reader.execute_batch("BEGIN; SELECT n FROM log")?;
        let before = progress(&worker)?.unwrap();
        assert!(passive(&worker, &wal)?);
        writer.execute_batch(
            "INSERT INTO log VALUES(2); BEGIN IMMEDIATE; INSERT INTO log VALUES(3)",
        )?;
        reader.execute_batch("COMMIT")?;
        assert!(
            progress(&worker)?
                .unwrap()
                .can_restart_after(before, Duration::ZERO)
        );
        assert_eq!(
            finish_drain(&worker, before, Instant::now(), None)?,
            Drain::Deferred
        );
        assert_eq!(
            reader.query_row("SELECT sum(n) FROM log", [], |r| r.get::<_, i64>(0))?,
            3
        );
        writer.execute_batch("COMMIT")?;
        assert!(passive(&worker, &wal)?);
        drop(reader);
        drop(worker);
        drop(writer);
        assert_eq!(
            Connection::open(db)?
                .query_row("SELECT sum(n) FROM log", [], |r| r.get::<_, i64>(0))?,
            6
        );
        Ok(())
    }

    #[test]
    fn concurrent_writes_during_preflush_revoke_a_small_tail_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("concurrent.sqlite");
        let wal = dir.path().join("concurrent.sqlite-wal");
        let writer = super::super::open_configured(&db, 4)?;
        writer.execute_batch(
            "CREATE TABLE events(n INTEGER PRIMARY KEY); INSERT INTO events VALUES(0)",
        )?;
        let worker = Connection::open(&db)?;
        worker.busy_timeout(Duration::ZERO)?;
        let _: String = worker.pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))?;
        let before = progress(&worker)?.unwrap();
        // A reader of the old head keeps the first append in this generation.
        let reader = Connection::open(&db)?;
        reader.execute_batch("BEGIN; SELECT n FROM events")?;
        assert!(passive(&worker, &wal)?);
        writer.execute("INSERT INTO events VALUES (1)", [])?;
        reader.execute_batch("COMMIT")?;
        let after = progress(&worker)?.unwrap();
        assert!(after.can_restart_after(before, Duration::ZERO));
        let absent = dir.path().join("no-such-file");
        assert!(finish_with(&worker, before, Instant::now(), None, || sync_file(&absent)).is_err());
        assert!(!absent.exists());
        assert_eq!(progress(&worker)?, Some(after));
        let turns = Turns::default();
        let current_job = turns.job();
        assert_eq!(
            finish_drain(&worker, before, Instant::now(), Some(&turns))?,
            Drain::Deferred
        );
        assert_eq!(progress(&worker)?, Some(after));
        drop(current_job);
        let outcome = finish_with(&worker, before, Instant::now(), Some(&turns), || {
            let _job = turns.job();
            for n in 2..=RESTART_TAIL + 1 {
                writer.execute("INSERT INTO events VALUES(?1)", [n])?;
            }
            Ok(())
        })?;
        assert_eq!(outcome, Drain::Deferred);
        assert!(progress(&worker)?.unwrap().pending() > RESTART_TAIL);
        assert!(passive(&worker, &wal)?);
        assert_eq!(
            reader.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, u64>(0))?,
            RESTART_TAIL + 2
        );
        Ok(())
    }

    #[test]
    fn partial_checkpoint_preserves_reader_and_recycles_after_release() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("state.sqlite");
        let wal = dir.path().join("state.sqlite-wal");
        let writer = super::super::open_configured(&db, 4)?;
        writer
            .execute_batch("CREATE TABLE log(id INTEGER PRIMARY KEY); INSERT INTO log VALUES(1)")?;
        let reader = Connection::open(&db)?;
        reader.execute_batch("BEGIN")?;
        let count =
            |c: &Connection| c.query_row("SELECT count(*) FROM log", [], |r| r.get::<_, i64>(0));
        assert_eq!(count(&reader)?, 1);
        writer.execute_batch("INSERT INTO log VALUES(2)")?;
        let worker = Connection::open(&db)?;
        worker.busy_timeout(std::time::Duration::ZERO)?;
        let mode: String = worker.pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))?;
        assert_eq!(mode, "wal");
        let frames = || worker.wal_checkpoint_v2(Some(MAIN_DB), CheckpointMode::NOOP);
        let before = frames()?;
        let mut maintenance = Maintenance::default();
        assert!(before.0 > 0 && before.1 == 0);
        assert_eq!(maintenance.turn(&worker, &wal, CHECKPOINT_FRAMES)?, "sync");
        assert_eq!(frames()?, before);
        assert_eq!(
            maintenance.perform(&worker, &wal, Work::Checkpoint)?,
            "checkpoint"
        );
        let (total, copied) = frames()?;
        assert!(copied > 0 && copied < total);
        let drain = Work::Drain(progress(&worker)?.unwrap());
        let missing = dir.path().join("absent-wal");
        assert!(maintenance.perform(&worker, &missing, drain).is_err());
        assert_eq!(maintenance.perform(&worker, &wal, drain)?, "deferred");
        assert_eq!(count(&reader)?, 1);
        assert_eq!(count(&writer)?, 2);
        reader.execute_batch("COMMIT")?;
        // The passive drain can catch up without taking the writer lock.
        assert_eq!(maintenance.perform(&worker, &wal, drain)?, "checkpoint");
        writer.execute_batch("INSERT INTO log VALUES(3)")?;
        assert!(frames()?.0 < total);
        drop(reader);
        drop(worker);
        drop(writer);
        let reopened = Connection::open(db)?;
        assert_eq!(count(&reopened)?, 3);
        Ok(())
    }

    #[test]
    fn restart_checks_writes_after_the_passive_snapshot_and_respects_readers() -> Result<()> {
        for (appended, pinned, expected) in [
            (1, false, Drain::Recycled),
            (1, true, Drain::Deferred),
            (RESTART_TAIL + 1, false, Drain::Deferred),
        ] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("state.sqlite");
            let wal = dir.path().join("state.sqlite-wal");
            let writer = super::super::open_configured(&db, 4)?;
            writer.execute_batch(
                "CREATE TABLE log(id INTEGER PRIMARY KEY); INSERT INTO log VALUES(1)",
            )?;
            let reader = Connection::open(&db)?;
            reader.execute_batch("BEGIN")?;
            let count = |c: &Connection| {
                c.query_row("SELECT count(*) FROM log", [], |r| r.get::<_, u64>(0))
            };
            assert_eq!(count(&reader)?, 1);
            let worker = Connection::open(&db)?;
            worker.busy_timeout(Duration::ZERO)?;
            let _: String =
                worker.pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))?;
            let before = progress(&worker)?.unwrap();
            assert!(passive(&worker, &wal)?);
            // Holding a snapshot at the original head prevents automatic
            // rewind. These commits arrive before the worker's second probe.
            for id in 2..=appended + 1 {
                writer.execute("INSERT INTO log VALUES(?1)", [id])?;
            }
            let after = progress(&worker)?.unwrap();
            assert!(after.pending() >= appended);
            if !pinned {
                reader.execute_batch("COMMIT")?;
            }
            let turns = Turns::default();
            assert_eq!(
                finish_drain(&worker, before, Instant::now(), Some(&turns))?,
                expected
            );
            let _next = turns.job();
            if pinned {
                assert_eq!(count(&reader)?, 1);
                reader.execute_batch("COMMIT")?;
            } else if expected == Drain::Deferred {
                assert_eq!(progress(&worker)?, Some(after));
            } else {
                writer.execute("INSERT INTO log VALUES(0)", [])?;
                assert!(progress(&worker)?.unwrap().frames < after.frames);
            }
            assert_eq!(
                count(&writer)?,
                appended + 1 + u64::from(expected == Drain::Recycled)
            );
        }
        Ok(())
    }

    #[test]
    fn pooled_reader_sees_committed_pages_across_a_log_reset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("shared.sqlite");
        let writer = super::super::open_configured(&db, 4)?;
        writer.execute_batch("CREATE TABLE balance(n INTEGER); INSERT INTO balance VALUES(100)")?;
        let reader = super::super::open_reader(&db, 4)?;
        let value =
            |c: &Connection| c.query_row("SELECT n FROM balance", [], |r| r.get::<_, i64>(0));
        assert_eq!(value(&reader)?, 100);
        assert!(reader.execute_batch("UPDATE balance SET n=200").is_err());
        writer.execute_batch("UPDATE balance SET n=101")?;
        assert_eq!(value(&reader)?, 101);
        writer.wal_checkpoint_v2(Some(MAIN_DB), CheckpointMode::RESTART)?;
        assert_eq!(value(&reader)?, 101);
        writer.execute_batch("UPDATE balance SET n=102")?;
        assert_eq!(value(&reader)?, 102);
        Ok(())
    }

    #[test]
    fn a_failed_file_sync_is_never_acknowledged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let worker = Connection::open_in_memory()?;
        assert!(
            Maintenance::default()
                .turn(&worker, &dir.path().join("absent"), 1)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn previously_copied_frames_do_not_keep_triggering_large_checkpoints() {
        let plan = |frames, copied| Progress { frames, copied }.plan(true);
        assert_eq!(plan(24_900, 24_100), Work::Sync);
        assert_eq!(plan(8_000 + CHECKPOINT_FRAMES - 1, 8_000), Work::Sync);
        assert_eq!(plan(8_000 + CHECKPOINT_FRAMES, 8_000), Work::Checkpoint);
        assert_eq!(plan(CHECKPOINT_FRAMES, 0), Work::Checkpoint);
        assert_eq!(plan(7, 0), Work::Sync);
    }

    #[test]
    fn pressure_prompts_a_drain_even_when_writes_outpace_the_normal_tail() {
        let plan = |frames, pending| {
            Progress {
                frames,
                copied: frames - pending,
            }
            .plan(true)
        };
        assert_eq!(plan(RECYCLE_FRAMES - 1, 1), Work::Sync);
        assert_eq!(plan(RECYCLE_FRAMES, 0), Work::Sync);
        assert!(matches!(plan(RECYCLE_FRAMES, 1), Work::Drain(_)));
        assert!(matches!(plan(RECYCLE_FRAMES, DRAIN_TAIL), Work::Drain(_)));
        assert_eq!(plan(RECYCLE_FRAMES, DRAIN_TAIL + 1), Work::Sync);
        assert_eq!(
            plan(PRESSURE_FRAMES - 1, CHECKPOINT_FRAMES),
            Work::Checkpoint
        );
        assert_eq!(plan(PRESSURE_FRAMES - 1, DRAIN_TAIL + 1), Work::Sync);
        assert!(matches!(
            plan(PRESSURE_FRAMES, DRAIN_TAIL + 1),
            Work::Drain(_)
        ));
        assert!(matches!(
            plan(PRESSURE_FRAMES, CHECKPOINT_FRAMES),
            Work::Drain(_)
        ));
        assert_eq!(plan(PRESSURE_FRAMES, 0), Work::Sync);
    }

    #[test]
    fn restart_requires_progress_time_and_a_small_live_tail() {
        for (frames, limit) in [
            (PRESSURE_FRAMES - 1, RESTART_TAIL),
            (PRESSURE_FRAMES, DRAIN_TAIL),
        ] {
            let before = Progress {
                frames: frames - limit - 1,
                copied: frames - limit - 2,
            };
            let fresh = |pending| Progress {
                frames,
                copied: frames - pending,
            };
            assert!(!fresh(0).can_restart_after(before, Duration::ZERO));
            assert!(fresh(1).can_restart_after(before, Duration::ZERO));
            assert!(fresh(limit).can_restart_after(before, Duration::ZERO));
            assert!(!fresh(limit + 1).can_restart_after(before, Duration::ZERO));
            assert!(!fresh(1).can_restart_after(before, SYNC_INTERVAL / 2));
            assert!(!fresh(1).can_restart_after(fresh(1), Duration::ZERO));
            let reset = Progress {
                frames: frames - 1,
                copied: frames - 2,
            };
            assert!(!reset.can_restart_after(fresh(3), Duration::ZERO));
        }
    }

    #[test]
    fn cooldown_defers_only_reuse_and_expires_even_if_no_commits_arrive() {
        let tail = Progress {
            frames: PRESSURE_FRAMES,
            copied: PRESSURE_FRAMES - 1,
        };
        let batch = Progress {
            frames: PRESSURE_FRAMES,
            copied: PRESSURE_FRAMES - CHECKPOINT_FRAMES,
        };
        let start = Instant::now();
        for (outcome, duration) in [
            (None, Duration::ZERO),
            (Some(Drain::Deferred), Duration::ZERO),
            (Some(Drain::Recycled), SLOW_DRAIN),
        ] {
            let mut worker = Maintenance::default();
            let end = start + duration;
            worker.record(batch, outcome, start, end);
            assert_eq!(worker.plan(tail, end + SYNC_INTERVAL), Work::Sync);
            assert_eq!(worker.plan(batch, end + SYNC_INTERVAL), Work::Checkpoint);
            assert_eq!(worker.plan(tail, end + RETRY_DELAY), Work::Drain(tail));
        }
        let mut worker = Maintenance::default();
        worker.record(tail, Some(Drain::Recycled), start, start);
        assert_eq!(worker.plan(tail, start), Work::Drain(tail));
    }

    #[test]
    fn slow_early_flush_can_finish_once_before_independent_reuse_is_due() {
        let turns = Turns::default();
        let mut worker = Maintenance {
            turns: Some(&turns),
            ..Maintenance::default()
        };
        let before = Progress {
            frames: WINDOWS_FIRST_REUSE,
            copied: WINDOWS_FIRST_REUSE - CHECKPOINT_FRAMES,
        };
        let tail = |extra| Progress {
            frames: before.frames + extra,
            copied: before.frames,
        };
        let start = Instant::now();
        let end = start + SYNC_INTERVAL;
        assert_eq!(worker.plan(before, start), Work::Drain(before));
        worker.record(before, Some(Drain::Deferred), start, end);
        for n in [1, RESTART_TAIL, DRAIN_TAIL] {
            let next = tail(n);
            assert!(next.frames < RECYCLE_FRAMES);
            assert_eq!(next.plan(true), Work::Sync);
            assert_eq!(worker.plan(next, end), Work::Drain(next));
            assert_eq!(worker.plan(next, end + RETRY_DELAY), Work::Sync);
        }
        for changed in [
            tail(0),
            tail(DRAIN_TAIL + 1),
            Progress {
                copied: before.frames - 1,
                ..tail(9)
            },
            Progress {
                frames: 30,
                copied: 20,
            },
        ] {
            assert_eq!(worker.plan(changed, end), Work::Sync);
        }
        // Admission to a second passive snapshot never raises the limit
        // on the actual restart underneath the writer guard.
        assert!(tail(RESTART_TAIL).can_restart_after(before, Duration::ZERO));
        assert!(!tail(RESTART_TAIL + 1).can_restart_after(before, Duration::ZERO));
        worker.record(tail(64), Some(Drain::Deferred), end, end + SYNC_INTERVAL);
        assert_eq!(worker.plan(tail(70), end + SYNC_INTERVAL), Work::Sync);
        let mut other = Maintenance::default();
        other.record(before, Some(Drain::Deferred), start, end);
        assert_eq!(other.plan(tail(64), end), Work::Sync);
    }

    #[test]
    fn a_sync_without_progress_consumes_the_single_follow_up() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("follow.sqlite");
        let wal = dir.path().join("follow.sqlite-wal");
        let writer = super::super::open_configured(&db, 4)?;
        writer.execute_batch(
            "CREATE TABLE sample(id INTEGER PRIMARY KEY); INSERT INTO sample VALUES(7)",
        )?;
        let worker = super::super::open_configured(&db, 4)?;
        let turns = Turns::default();
        let mut maintenance = Maintenance {
            turns: Some(&turns),
            next_drain: Some(Instant::now() + RETRY_DELAY),
            follow_up_head: Some(WINDOWS_FIRST_REUSE),
            ..Maintenance::default()
        };
        assert_eq!(maintenance.turn(&worker, &wal, 1)?, "sync");
        assert_eq!(maintenance.follow_up_head, None);
        assert_eq!(
            worker.query_row("SELECT id FROM sample", [], |r| r.get::<_, u64>(0))?,
            7
        );
        Ok(())
    }

    #[test]
    fn a_slow_copy_under_pressure_gets_one_small_follow_up_after_verified_progress() {
        let turns = Turns::default();
        let mut worker = Maintenance {
            turns: Some(&turns),
            ..Maintenance::default()
        };
        let before = Progress {
            frames: PRESSURE_FRAMES,
            copied: PRESSURE_FRAMES - 1600,
        };
        let tail = Progress {
            frames: before.frames + 320,
            copied: before.frames,
        };
        let start = Instant::now();
        let end = start + SYNC_INTERVAL;
        worker.record(before, Some(Drain::Deferred), start, end);
        // A long reader still pins one old page, or a reset changed the head.
        assert_eq!(
            worker.plan(
                Progress {
                    copied: before.frames - 1,
                    ..tail
                },
                end
            ),
            Work::Sync
        );
        assert_eq!(worker.plan(before, end), Work::Sync);
        let large = Progress {
            frames: before.frames + DRAIN_TAIL + 1,
            ..tail
        };
        assert_eq!(worker.plan(large, end), Work::Sync);
        let batch = Progress {
            frames: before.frames + CHECKPOINT_FRAMES,
            ..tail
        };
        assert_eq!(worker.plan(batch, end), Work::Checkpoint);
        assert_eq!(worker.plan(tail, end), Work::Drain(tail));
        let later = end + SYNC_INTERVAL;
        worker.record(tail, Some(Drain::Deferred), end, later);
        let more = Progress {
            frames: tail.frames + 60,
            copied: tail.frames,
        };
        assert_eq!(worker.plan(more, later), Work::Sync);
        assert_eq!(worker.plan(more, later + RETRY_DELAY), Work::Drain(more));

        // An I/O failure, a lock conflict or a log below the first
        // Windows reuse threshold must back off.
        for (prior, outcome, elapsed) in [
            (before, None, SYNC_INTERVAL),
            (before, Some(Drain::Deferred), Duration::ZERO),
            (
                Progress {
                    frames: WINDOWS_FIRST_REUSE - 1,
                    copied: WINDOWS_FIRST_REUSE - 1601,
                },
                Some(Drain::Deferred),
                SYNC_INTERVAL,
            ),
        ] {
            let mut other = Maintenance {
                turns: Some(&turns),
                ..Maintenance::default()
            };
            other.record(prior, outcome, start, start + elapsed);
            assert_eq!(other.plan(tail, start + elapsed), Work::Sync);
        }
    }
}
