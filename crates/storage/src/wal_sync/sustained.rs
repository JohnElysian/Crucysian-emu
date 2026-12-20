//! End-to-end disk exercise. A real Windows checkpointer and writer share
//! the normal job gate. No test-side checkpoint assists recovery.
use super::super::{Checkpointer, WalProgress, check, open_writer};
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[test]
#[ignore = "real Windows SSD traffic, 100 seconds and about 1 GiB of writes"]
fn automatic_reuse_under_continuous_small_commits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("continuous.sqlite");
    let wal = dir.path().join("continuous.sqlite-wal");
    let mut writer = open_writer(&db, 16, true)?;
    let events = Arc::new(WalProgress::default());
    let observed = events.clone();
    writer.wal_hook(Some(
        move |_: &mut rusqlite::hooks::Wal, frames: std::ffi::c_int| {
            observed
                .frames
                .store(frames.max(0) as u64, Ordering::Release);
            observed.commits.fetch_add(1, Ordering::AcqRel);
            Ok(())
        },
    ))?;
    writer.execute_batch(
        "CREATE TABLE slots(id INTEGER PRIMARY KEY, revisions INTEGER, payload BLOB);
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<65536)
         INSERT INTO slots SELECT n,0,zeroblob(400) FROM seq;",
    )?;
    let reader = Connection::open(&db)?;
    reader.execute_batch("BEGIN; SELECT * FROM slots LIMIT 1")?;
    let mut worker = Checkpointer::start(db.clone(), events.clone())?;
    let start = Instant::now();
    // Keep admitting short snapshots even after the long reader exits.
    // A single perfectly timed PASSIVE copy must not be a prerequisite for
    // automatic reuse. These readers have independent SQLite connections
    // and can release their snapshots while a writer waits for its turn.
    let done = Arc::new(AtomicBool::new(false));
    let readers = [5, 9].map(|ms| {
        let path = db.clone();
        let done = Arc::clone(&done);
        std::thread::spawn(move || -> Result<u64> {
            let c = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut snapshots = 0;
            while !done.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(105) {
                c.execute_batch("BEGIN; SELECT revisions FROM slots WHERE id=1")?;
                std::thread::sleep(Duration::from_millis(ms));
                c.execute_batch("COMMIT")?;
                snapshots += 1;
            }
            Ok(snapshots)
        })
    });
    let mut pinned = true;
    let mut state = 0x6522_92d1_u32;
    let mut commits = 0u64;
    let mut rewinds = 0;
    let mut high = 0;
    let mut previous = 0;
    let mut max_wait = Duration::ZERO;
    let mut next = start;
    let mut log = start;
    let result = (|| -> Result<()> {
        while start.elapsed() < Duration::from_secs(100) {
            // 32 dirty pages every 2 ms, above the observed 2,000-pilot
            // arrival rate. The reader pins more than 256 MiB at first.
            if pinned && start.elapsed() >= Duration::from_secs(32) {
                assert_eq!(
                    reader.query_row("SELECT sum(revisions) FROM slots", [], |r| r
                        .get::<_, u64>(0))?,
                    0
                );
                reader.execute_batch("COMMIT")?;
                pinned = false;
            }
            let arrival = Instant::now();
            {
                let _job = events.turns.job();
                max_wait = max_wait.max(arrival.elapsed());
                let tx = writer.transaction()?;
                {
                    let mut stmt =
                        tx.prepare_cached("UPDATE slots SET revisions=revisions+1 WHERE id=?1")?;
                    for _ in 0..32 {
                        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                        stmt.execute([i64::from(state >> 16) + 1])?;
                    }
                }
                tx.commit()?;
            }
            let frames = events.frames.load(Ordering::Acquire);
            if frames < previous {
                assert!(!pinned);
                rewinds += 1;
            }
            high = high.max(frames);
            previous = frames;
            commits += 1;
            if Instant::now() >= log {
                eprintln!(
                    "{}s commits={commits} frames={frames} peak={high} rewinds={rewinds} pinned={pinned} max_wait_ms={}",
                    start.elapsed().as_secs(),
                    max_wait.as_millis()
                );
                log += Duration::from_secs(5);
            }
            next += Duration::from_millis(2);
            if let Some(remaining) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(remaining);
            }
        }
        Ok(())
    })();
    done.store(true, Ordering::Release);
    worker.stop();
    for other in readers {
        let snapshots = other.join().expect("reader terminated")?;
        eprintln!("short reader snapshots={snapshots}");
        assert!(snapshots > 3000);
    }
    result?;
    let bytes = wal.metadata()?.len();
    drop(reader);
    drop(writer);
    let reopened = Connection::open(db)?;
    check(&reopened)?;
    let total = reopened.query_row("SELECT sum(revisions) FROM slots", [], |r| {
        r.get::<_, u64>(0)
    })?;
    eprintln!(
        "commits={commits} revisions={total} peak_frames={high} wal_bytes={bytes} rewinds={rewinds} max_wait_ms={}",
        max_wait.as_millis()
    );
    assert_eq!(total, commits * 32);
    assert!(commits >= 45_000 && high > 500_000);
    assert!(rewinds >= 2 && bytes < 512 * 1024 * 1024);
    Ok(())
}
