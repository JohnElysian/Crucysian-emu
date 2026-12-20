//! On a busy mechanical volume extending the log while flushing scattered
//! database pages can hold the single writer up for seconds. Leave room for
//! the first cycle before admitting sessions. Only SQLite writes its log.
use crate::{Error, Result, Storage};
use rusqlite::{Connection, MAIN_DB, TransactionBehavior};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const MIN_ACCOUNTS: usize = 64;
// The checkpointer escalates at 192 MiB of 4 KiB pages. Leave an extra
// 64 MiB of appends while that copy completes. This is not a size limit.
const RESERVE_MIB: u64 = 256;
const BATCH_MIB: u64 = 8;
const BUDGET: Duration = Duration::from_secs(12);
// A large roster can fill 64 MiB during admission alone. A mechanical
// volume under load can take 15 s just to allocate that first quarter.
const LARGE_HOST: usize = 512;
const LARGE_BUDGET: Duration = Duration::from_secs(60);

impl Storage {
    /// Called once by the game host before opening its listeners. Setup,
    /// account enrolment, backups and read-only tools do not run this.
    pub fn prepare_write_log(&self, sessions: usize) -> Result<()> {
        let db = &self.shared.path;
        if sessions < MIN_ACCOUNTS || crate::volume::seek_penalty(db) != Some(true) {
            return Ok(());
        }
        let free = db.parent().and_then(|p| fs2::available_space(p).ok());
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        let wal = std::path::PathBuf::from(wal);
        let existing = match std::fs::symlink_metadata(&wal) {
            Ok(info) if info.is_file() => info.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            _ => return Ok(()),
        };
        if !has_room(free, existing) {
            return Ok(());
        }
        self.call(move |conn| {
            if !eligible(conn)? {
                return Ok(());
            }
            let budget = startup_budget(conn, sessions)?;
            let started = Instant::now();
            let written = match reserve(conn, RESERVE_MIB, || started.elapsed() >= budget) {
                Ok(mib) => mib,
                // Contention and a change in free space are not reasons to
                // strand an otherwise usable host. Never carry a failed
                // transaction into the first real request.
                Err(Error::Sql(e))
                    if conn.is_autocommit()
                        && matches!(
                            e.sqlite_error_code(),
                            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DiskFull)
                        ) =>
                {
                    eprintln!("startup: write log reservation skipped: {e}");
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            if written > 0 {
                super::sync_file(&wal)?;
                eprintln!(
                    "startup: write log reserved {written} MiB in {} ms",
                    started.elapsed().as_millis()
                );
            }
            Ok(())
        })
    }
}

fn has_room(free: Option<u64>, existing: u64) -> bool {
    existing < RESERVE_MIB * MIB && free.is_some_and(|bytes| bytes >= 8 * RESERVE_MIB * MIB)
}

fn startup_budget(conn: &Connection, sessions: usize) -> Result<Duration> {
    if sessions >= LARGE_HOST
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts LIMIT 1 OFFSET ?1)",
            [LARGE_HOST - 1],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(LARGE_BUDGET);
    }
    Ok(BUDGET)
}

fn eligible(conn: &Connection) -> Result<bool> {
    if conn.is_readonly(MAIN_DB)?
        || conn.pragma_query_value(None, "page_size", |r| r.get::<_, u64>(0))? != 4096
        || conn.pragma_query_value(None, "journal_size_limit", |r| r.get::<_, i64>(0))? >= 0
    {
        return Ok(false);
    }
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    Ok(journal.eq_ignore_ascii_case("wal")
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts LIMIT 1 OFFSET ?1)
                AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
                               WHERE name='crucysian_log_space' COLLATE NOCASE)",
            [MIN_ACCOUNTS - 1],
            |r| r.get(0),
        )?)
}

// Spill ordinary, uncommitted pages into the WAL. There is deliberately no
// commit path. SQLite ignores the spill on crash recovery and reuses the
// space on the next writes. WITHOUT ROWID leaves last_insert_rowid alone.
fn reserve(conn: &mut Connection, mib: u64, expired: impl Fn() -> bool) -> Result<u64> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE main.crucysian_log_space(id INTEGER PRIMARY KEY, data BLOB) WITHOUT ROWID",
    )?;
    let mut done = 0;
    {
        let mut insert =
            tx.prepare("INSERT INTO main.crucysian_log_space VALUES(?1,zeroblob(1048576))")?;
        while done < mib && !expired() {
            for _ in 0..BATCH_MIB.min(mib - done) {
                insert.execute([done])?;
                done += 1;
            }
            tx.cache_flush()?;
        }
    }
    tx.rollback()?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, path::Path};

    fn fixture(path: &Path) -> Result<Connection> {
        let conn = crate::open_configured(path, 4)?;
        conn.execute_batch(
            "CREATE TABLE accounts(id INTEGER PRIMARY KEY);
             INSERT INTO accounts VALUES (812);
             CREATE TABLE history(id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO history VALUES(91,'Arlek')",
        )?;
        Ok(conn)
    }

    fn intact(conn: &Connection) -> Result<()> {
        assert!(conn.is_autocommit());
        let ok: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        assert_eq!(ok, "ok");
        assert!(conn.query_row(
            "SELECT (SELECT count(*) FROM accounts)=1
                AND (SELECT name FROM history WHERE id=91)='Arlek'
                AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='crucysian_log_space')",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn small_volumes_existing_space_and_small_universes_are_skipped() -> Result<()> {
        let floor = 8 * RESERVE_MIB * MIB;
        assert!(!has_room(None, 0));
        assert!(!has_room(Some(floor - 1), 0));
        assert!(!has_room(Some(floor), RESERVE_MIB * MIB));
        assert!(has_room(Some(floor), 0));
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.db");
        let conn = fixture(&path)?;
        for i in 1..MIN_ACCOUNTS {
            assert!(!eligible(&conn)?);
            conn.execute("INSERT INTO accounts VALUES(?1)", [i])?;
        }
        assert!(eligible(&conn)?);
        let reader = crate::open_reader(&path, 4)?;
        assert!(!eligible(&reader)?);
        conn.execute_batch("CREATE TABLE Crucysian_Log_Space(retained TEXT)")?;
        assert!(!eligible(&conn)?);
        conn.execute_batch("DROP TABLE Crucysian_Log_Space")?;
        conn.pragma_update(None, "journal_size_limit", 0)?;
        assert!(!eligible(&conn)?);
        Ok(())
    }

    #[test]
    fn extended_budget_requires_both_accounts_and_session_capacity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("budget.db"))?;
        db.execute(
            "WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?1)
             INSERT INTO accounts SELECT i FROM ids",
            [LARGE_HOST - 2],
        )?;
        assert_eq!(startup_budget(&db, LARGE_HOST)?, BUDGET);
        db.execute("INSERT INTO accounts VALUES(?1)", [LARGE_HOST])?;
        assert_eq!(startup_budget(&db, LARGE_HOST - 1)?, BUDGET);
        assert_eq!(startup_budget(&db, LARGE_HOST)?, LARGE_BUDGET);
        Ok(())
    }

    #[test]
    fn next_commits_reuse_the_log_without_publishing_temporary_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("reserve.db");
        let wal = dir.path().join("reserve.db-wal");
        let mut writer = fixture(&path)?;
        let before = super::super::progress(&writer)?;
        let schema: i64 = writer.pragma_query_value(None, "schema_version", |r| r.get(0))?;
        let row = writer.last_insert_rowid();
        let mut reader = crate::open_reader(&path, 4)?;
        let view = reader.transaction()?;
        let count = |db: &Connection| {
            db.query_row("SELECT count(*) FROM history", [], |r| r.get::<_, i64>(0))
        };
        assert_eq!(count(&view)?, 1);
        assert_eq!(reserve(&mut writer, 10, || false)?, 10);
        assert_eq!(before, super::super::progress(&writer)?);
        assert_eq!(writer.last_insert_rowid(), row);
        assert_eq!(
            writer.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?,
            schema
        );
        super::super::sync_file(&wal)?;
        let room = wal.metadata()?.len();
        assert!(room >= 10 * MIB);
        intact(&writer)?;
        writer.execute_batch("INSERT INTO history(name) VALUES(zeroblob(1048576))")?;
        assert_eq!(count(&view)?, 1);
        assert_eq!(count(&writer)?, 2);
        assert_eq!(room, wal.metadata()?.len());
        view.commit()?;
        assert_eq!(count(&reader)?, 2);
        drop(reader);
        drop(writer);
        let after = crate::open_configured(&path, 4)?;
        assert_eq!(count(&after)?, 2);
        intact(&after)
    }

    #[test]
    fn timeout_and_sqlite_full_leave_the_next_writer_usable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = fixture(&dir.path().join("limited.db"))?;
        let expired = Cell::new(false);
        assert_eq!(reserve(&mut db, 32, || expired.replace(true))?, BATCH_MIB);
        intact(&db)?;
        db.pragma_update(None, "max_page_count", 16)?;
        let Err(Error::Sql(error)) = reserve(&mut db, 1, || false) else {
            panic!("expected a page limit")
        };
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DiskFull)
        );
        intact(&db)?;
        db.execute("INSERT INTO history(name) VALUES('Hek')", [])?;
        intact(&db)
    }

    #[test]
    fn abrupt_exit_mid_spill_preserves_the_previous_commit() -> Result<()> {
        const CHILD: &str = "CRUCYSIAN_TEST_SPILL_DIR";
        if let Some(dir) = std::env::var_os(CHILD) {
            let path = Path::new(&dir).join("spill-test.db");
            // Only initialise a brand new test file. Exit after SQLite
            // spills the first batch but before any rollback or close.
            std::fs::File::create_new(&path)?;
            let mut db = fixture(&path)?;
            let first = Cell::new(true);
            reserve(&mut db, BATCH_MIB * 2, || {
                if !first.replace(false) {
                    std::process::exit(73);
                }
                false
            })?;
            panic!("did not interrupt the write");
        }
        let dir = tempfile::tempdir()?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "wal_sync::reserve::tests::abrupt_exit_mid_spill_preserves_the_previous_commit",
            ])
            .env(CHILD, dir.path())
            .output()?;
        assert_eq!(child.status.code(), Some(73), "{child:?}");
        assert!(dir.path().join("spill-test.db-wal").metadata()?.len() >= BATCH_MIB * MIB);
        let db = crate::open_configured(&dir.path().join("spill-test.db"), 4)?;
        intact(&db)?;
        db.execute("INSERT INTO history(name) VALUES('Ryddinjorn')", [])?;
        intact(&db)
    }
}
