//! Sustained compact-page traffic can outgrow the optional restart window
//! every turn. Flush dirty pages while the writer continues, then catch up
//! to the new head before accepting one small, coordinated SQLite restart.
use super::*;

// This is a trigger on live frames, not a promised file size. A long
// snapshot must be allowed to finish before SQLite can reuse its pages.
const RECLAIM_BYTES: u64 = 256 * 1024 * 1024;

pub(super) fn due(before: Progress, page_size: u64) -> bool {
    matches!(page_size, 512 | 1024) && before.frames >= RECLAIM_BYTES.div_ceil(page_size + 24)
}

pub(super) fn finish(
    conn: &Connection,
    wal: &Path,
    turns: &Turns,
    before: Progress,
    page_size: u64,
    started: Instant,
    mut flush: impl FnMut() -> Result<()>,
) -> Result<Drain> {
    let Some(copied) = inspect_head(conn)? else {
        return Ok(Drain::Deferred);
    };
    if copied.frames < before.frames || copied.pending() == 0 {
        return Ok(Drain::Copied);
    }
    if copied.copied <= before.copied {
        return Ok(Drain::Deferred);
    }
    let copying = started.elapsed();
    flush()?;
    let Some(mut head) = inspect_head(conn)? else {
        return Ok(Drain::Deferred);
    };
    if head.frames < copied.frames || head.pending() == 0 {
        return Ok(Drain::Copied);
    }
    let limit = COMPACT_COPY_BYTES / page_size;
    // Bulk copy, then at most one small catch-up if the second preflush
    // itself overran the locked budget. A final preflush here would keep
    // chasing a moving head forever. SQLite still performs its own sync.
    for pass in 0..2 {
        let target = if pass == 0 { RESTART_TAIL } else { limit };
        if head.pending() <= target && head.copied >= before.frames {
            break;
        }
        let prior = head;
        let complete = passive(conn, wal)?;
        let Some(fresh) = inspect_head(conn)? else {
            return Ok(Drain::Deferred);
        };
        if std::env::var_os("CRUCYSIAN_WAL_TRAFFIC").is_some() {
            eprintln!(
                "wal catch-up {} complete={complete} head={} advanced={} lag={} tail={}",
                pass + 1,
                prior.frames,
                fresh.copied.saturating_sub(prior.copied),
                prior.frames.saturating_sub(fresh.copied),
                fresh.pending()
            );
        }
        if fresh.frames < prior.frames || fresh.pending() == 0 {
            return Ok(Drain::Copied);
        }
        // PASSIVE can report incomplete because a reader was just one
        // commit behind. Only use demonstrable forward progress. RESTART
        // is still subject to SQLite's reader locks and busy timeout.
        if fresh.copied <= prior.copied || prior.frames.saturating_sub(fresh.copied) > limit {
            return Ok(Drain::Deferred);
        }
        head = fresh;
        if pass == 0 {
            flush()?;
            let Some(current) = inspect_head(conn)? else {
                return Ok(Drain::Deferred);
            };
            if current.frames < head.frames || current.pending() == 0 {
                return Ok(Drain::Copied);
            }
            if current.copied != head.copied {
                return Ok(Drain::Deferred);
            }
            head = current;
        }
    }
    let Some(idle) = turns.idle(RESTART_WAIT) else {
        return Ok(Drain::Deferred);
    };
    let Some(latest) = inspect_head(conn)? else {
        return Ok(Drain::Deferred);
    };
    if latest.frames < head.frames || latest.pending() == 0 {
        return Ok(Drain::Copied);
    }
    // An old reader or an exceptionally long second flush can still make
    // reuse unsafe or expensive. Preserve that reader and retry next turn.
    if latest.copied != head.copied || latest.pending() > limit {
        return Ok(Drain::Deferred);
    }
    restart(conn, Some(idle), latest, started, copying)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_live_compact_log_can_trigger_reclaim() {
        for size in [512, 1024] {
            let frames = RECLAIM_BYTES.div_ceil(size + 24);
            assert!(due(
                Progress {
                    frames,
                    copied: frames - 1
                },
                size
            ));
            assert!(!due(
                Progress {
                    frames: frames - 1,
                    copied: 0
                },
                size
            ));
        }
        assert!(!due(
            Progress {
                frames: 9_000_000,
                copied: 0
            },
            4096
        ));
    }

    #[test]
    fn a_short_reader_lag_and_another_burst_during_preflush_can_both_clear() -> Result<()> {
        for burst in [false, true] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("moving.sqlite");
            let wal = dir.path().join("moving.sqlite-wal");
            let writer = super::super::super::open_writer(&db, 4, true)?;
            writer.execute_batch(
                "CREATE TABLE events(n INTEGER PRIMARY KEY, payload BLOB);
                                  INSERT INTO events VALUES(1,NULL)",
            )?;
            let worker = Connection::open(&db)?;
            worker.busy_timeout(Duration::ZERO)?;
            worker.execute_batch("SELECT n FROM events")?;
            let reader = Connection::open(&db)?;
            reader.execute_batch("BEGIN; SELECT n FROM events")?;
            let before = progress(&worker)?.unwrap();
            assert!(passive(&worker, &wal)?);
            writer.execute_batch("INSERT INTO events VALUES(2,NULL)")?;
            reader.execute_batch("COMMIT")?;
            let turns = Turns::default();
            let mut flushes = 0;
            let append = || {
                writer.execute_batch(
                    "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL
                 SELECT n+1 FROM seq WHERE n<10000)
                 INSERT INTO events(payload) SELECT zeroblob(410) FROM seq",
                )
            };
            let result = finish(&worker, &wal, &turns, before, 512, Instant::now(), || {
                let _job = turns.job();
                flushes += 1;
                match flushes {
                    1 => {
                        append()?;
                        reader.execute_batch("BEGIN; SELECT n FROM events LIMIT 1")?;
                        writer.execute_batch("INSERT INTO events(payload) VALUES(NULL)")?;
                    }
                    2 => {
                        assert_eq!(
                            reader.query_row("SELECT count(*) FROM events", [], |r| r
                                .get::<_, i64>(0))?,
                            10_002
                        );
                        reader.execute_batch("COMMIT")?;
                        if burst {
                            append()?;
                            assert!(
                                progress(&worker)?.unwrap().pending() > COMPACT_COPY_BYTES / 512
                            );
                        }
                    }
                    _ => panic!("unbounded preflush"),
                }
                Ok(())
            })?;
            assert_eq!(flushes, 2);
            assert_eq!(
                result,
                if burst {
                    Drain::Copied
                } else {
                    Drain::Recycled
                }
            );
            writer.execute_batch("INSERT INTO events(payload) VALUES(NULL)")?;
            assert!(progress(&worker)?.unwrap().frames < 100);
            drop(reader);
            drop(worker);
            drop(writer);
            let reopened = Connection::open(db)?;
            assert_eq!(
                reopened.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))?,
                if burst { 20_004 } else { 10_004 }
            );
            assert_eq!(
                reopened.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                "ok"
            );
        }
        Ok(())
    }

    #[test]
    fn repeated_preflush_bursts_rewind_without_invalidating_a_reader() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("pressure.sqlite");
        let wal = dir.path().join("pressure.sqlite-wal");
        let writer = super::super::super::open_writer(&db, 4, true)?;
        let worker = Connection::open(&db)?;
        worker.busy_timeout(Duration::ZERO)?;
        let reader = Connection::open(&db)?;
        let turns = Turns::default();
        writer.execute_batch("CREATE TABLE changes(n INTEGER PRIMARY KEY, payload BLOB)")?;
        worker.execute_batch("SELECT n FROM changes")?;
        let mut expected = 0;
        for pin in [false, true, false] {
            writer.execute_batch("INSERT INTO changes(payload) VALUES(NULL)")?;
            expected += 1;
            reader.execute_batch("BEGIN; SELECT n FROM changes LIMIT 1")?;
            let before = progress(&worker)?.unwrap();
            assert!(passive(&worker, &wal)?);
            writer.execute_batch("INSERT INTO changes(payload) VALUES(NULL)")?;
            if !pin {
                reader.execute_batch("COMMIT")?;
            }
            let mut passes = 0;
            let outcome = finish(&worker, &wal, &turns, before, 512, Instant::now(), || {
                // A real append between the copy and the last head check.
                // More than the entire 4 MiB locked copy allowance.
                let _job = turns.job();
                passes += 1;
                if passes == 1 {
                    writer.execute_batch(
                        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL
                         SELECT n+1 FROM seq WHERE n<16000)
                         INSERT INTO changes(payload) SELECT zeroblob(410) FROM seq",
                    )?;
                    assert!(progress(&worker)?.unwrap().pending() > 15_800);
                }
                Ok(())
            })?;
            if pin {
                assert_eq!(outcome, Drain::Deferred);
                assert_eq!(
                    reader.query_row("SELECT count(*) FROM changes", [], |r| r.get::<_, i64>(0))?,
                    expected
                );
                reader.execute_batch("COMMIT")?;
                assert!(passive(&worker, &wal)?);
            } else {
                assert!(matches!(outcome, Drain::Copied | Drain::Recycled));
            }
            assert_eq!(passes, 1);
            writer.execute_batch("INSERT INTO changes(payload) VALUES(NULL)")?;
            expected += 16_002;
            assert!(progress(&worker)?.unwrap().frames < 100);
        }
        drop(reader);
        drop(worker);
        drop(writer);
        let reopened = Connection::open(db)?;
        assert_eq!(
            reopened.query_row("SELECT count(*) FROM changes", [], |r| r.get::<_, i64>(0))?,
            expected
        );
        assert_eq!(
            reopened.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        Ok(())
    }
}
