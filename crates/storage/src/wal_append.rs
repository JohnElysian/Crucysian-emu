//! Avoid sparse Windows writes while the journal grows. SQLite writes a page before its
//! 24-byte frame header. At EOF only, supply the hole as explicit zeroes
//! in the first write. The real frame header still goes to disk last.
//! No deferred writes, alternate locks or syncs. Count successful requests
//! to the Windows VFS separately for the main file and the journal.
#![allow(unsafe_code)]
use rusqlite::{Connection, OpenFlags, ffi};
use std::{
    ffi::{c_int, c_void},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};
type File = ffi::sqlite3_file;
type Methods = ffi::sqlite3_io_methods;
type Vfs = ffi::sqlite3_vfs;

const HEADER: usize = 24;
#[cfg(test)]
static INTERRUPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PROFILE: OnceLock<bool> = OnceLock::new();
static READY: OnceLock<bool> = OnceLock::new();
static WAL: OnceLock<(Methods, Methods)> = OnceLock::new();
static MAIN: OnceLock<(Methods, Methods)> = OnceLock::new();
static WAL_BYTES: AtomicU64 = AtomicU64::new(0);
static MAIN_BYTES: AtomicU64 = AtomicU64::new(0);

pub(super) fn bytes() -> Option<(u64, u64)> {
    MAIN.get()?;
    WAL.get()?;
    Some((MAIN_BYTES.load(Relaxed), WAL_BYTES.load(Relaxed)))
}

struct Cost([AtomicU64; 4]);
impl Cost {
    const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; 4])
    }
    fn add(&self, start: Instant, bytes: usize) {
        let us = start.elapsed().as_micros() as u64;
        self.0[0].fetch_add(1, Relaxed);
        self.0[1].fetch_add(us, Relaxed);
        if us > 200 {
            self.0[2].fetch_add(1, Relaxed);
        }
        self.0[3].fetch_add(bytes as u64, Relaxed);
    }
    fn take(&self) -> [u64; 4] {
        self.0.each_ref().map(|n| n.swap(0, Relaxed))
    }
}
static GROW: Cost = Cost::new();
static OVERWRITE: Cost = Cost::new();
static OTHER: Cost = Cost::new();
pub(crate) fn report() {
    if PROFILE.get() == Some(&true) {
        eprintln!(
            "journal grow={:?} reuse={:?} other={:?}",
            GROW.take(),
            OVERWRITE.take(),
            OTHER.take()
        );
    }
}

pub(super) fn open(path: &Path) -> rusqlite::Result<Connection> {
    PROFILE.get_or_init(|| std::env::var_os("CRUCYSIAN_WAL_TRAFFIC").is_some());
    if !*READY.get_or_init(register) {
        return Connection::open(path);
    }
    Connection::open_with_flags_and_vfs(path, OpenFlags::default(), "crucysian-wal")
}

fn register() -> bool {
    // SAFETY: SQLite owns the permanent, bundled win32 VFS. Copy only
    // immutable fields. SQLite may mutate pNext while registering a VFS.
    unsafe {
        let base = ffi::sqlite3_vfs_find(c"win32".as_ptr());
        if base.is_null() || (*base).iVersion != 3 || (*base).xOpen.is_none() {
            return false;
        }
        let shim = Box::new(Vfs {
            pNext: std::ptr::null_mut(),
            zName: c"crucysian-wal".as_ptr(),
            xOpen: Some(open_file),
            iVersion: (*base).iVersion,
            szOsFile: (*base).szOsFile,
            mxPathname: (*base).mxPathname,
            pAppData: (*base).pAppData,
            xDelete: (*base).xDelete,
            xAccess: (*base).xAccess,
            xFullPathname: (*base).xFullPathname,
            xDlOpen: (*base).xDlOpen,
            xDlError: (*base).xDlError,
            xDlSym: (*base).xDlSym,
            xDlClose: (*base).xDlClose,
            xRandomness: (*base).xRandomness,
            xSleep: (*base).xSleep,
            xCurrentTime: (*base).xCurrentTime,
            xGetLastError: (*base).xGetLastError,
            xCurrentTimeInt64: (*base).xCurrentTimeInt64,
            xSetSystemCall: (*base).xSetSystemCall,
            xGetSystemCall: (*base).xGetSystemCall,
            xNextSystemCall: (*base).xNextSystemCall,
        });
        // SQLite retains the registered pointer for the process lifetime.
        let pointer = Box::into_raw(shim);
        if ffi::sqlite3_vfs_register(pointer, 0) == ffi::SQLITE_OK {
            return true;
        }
        drop(Box::from_raw(pointer));
        false
    }
}

unsafe extern "C" fn open_file(
    _shim: *mut Vfs,
    name: ffi::sqlite3_filename,
    file: *mut File,
    flags: c_int,
    result_flags: *mut c_int,
) -> c_int {
    // SAFETY: the allocated file is the size required by win32. Keep
    // the original file object in place. Substitute only xWrite on the
    // database and WAL handles before returning them to SQLite.
    unsafe {
        let base = ffi::sqlite3_vfs_find(c"win32".as_ptr());
        (*file).pMethods = std::ptr::null();
        if base.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        let Some(open) = (*base).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        let rc = open(base, name, file, flags, result_flags);
        if rc == ffi::SQLITE_OK
            && flags & (ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_DB) != 0
            && !(*file).pMethods.is_null()
            && (*(*file).pMethods).iVersion == 3
        {
            let native = *(*file).pMethods;
            let journal = flags & ffi::SQLITE_OPEN_WAL != 0;
            let methods = if journal { &WAL } else { &MAIN };
            let (_, shim) = methods.get_or_init(|| {
                (
                    native,
                    Methods {
                        xWrite: Some(if journal { write } else { count_main_write }),
                        ..native
                    },
                )
            });
            (*file).pMethods = shim;
        }
        rc
    }
}

unsafe extern "C" fn count_main_write(
    file: *mut File,
    data: *const c_void,
    amount: c_int,
    offset: i64,
) -> c_int {
    let Some(write) = MAIN.get().and_then(|(native, _)| native.xWrite) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    // SAFETY: the handle, buffer and extent are passed through unmodified.
    let rc = unsafe { write(file, data, amount, offset) };
    if rc == ffi::SQLITE_OK {
        MAIN_BYTES.fetch_add(amount as u64, Relaxed);
    }
    rc
}

unsafe extern "C" fn write(
    file: *mut File,
    data: *const c_void,
    amount: c_int,
    offset: i64,
) -> c_int {
    let Some((native, _)) = WAL.get() else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    let Some(write) = native.xWrite else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    let start = (PROFILE.get() == Some(&true)).then(Instant::now);
    if let Some(at)=start { crate::space::cost::frame(at); }
    let mut cost = &OTHER;
    // SAFETY: this is the original file and buffer supplied by SQLite.
    // Only extend a new region while SQLite holds the WAL writer lock.
    // Reuse, split writes and unknown layouts pass straight through.
    // The native operation is synchronous and never retains our buffer.
    unsafe {
        if matches!(amount, 512 | 1024 | 4096)
            && offset >= 56
            && (offset - 56) % (i64::from(amount) + 24) == 0
            && let Some(size) = native.xFileSize
        {
            let mut eof = 0;
            if size(file, &mut eof) == ffi::SQLITE_OK {
                if eof == offset - HEADER as i64 {
                    let mut append = [0_u8; 4096 + HEADER];
                    std::ptr::copy_nonoverlapping(
                        data.cast::<u8>(),
                        append.as_mut_ptr().add(HEADER),
                        amount as usize,
                    );
                    let rc = write(file, append.as_ptr().cast(), amount + HEADER as c_int, eof);
                    if rc == ffi::SQLITE_OK {
                        WAL_BYTES.fetch_add(amount as u64 + HEADER as u64, Relaxed);
                    }
                    #[cfg(test)]
                    if rc == ffi::SQLITE_OK && INTERRUPT.load(Relaxed) {
                        std::process::exit(75);
                    }
                    if let Some(start) = start {
                        GROW.add(start, amount as usize + HEADER);
                    }
                    return rc;
                }
                cost = &OVERWRITE;
            }
        }
        let rc = write(file, data, amount, offset);
        if rc == ffi::SQLITE_OK {
            WAL_BYTES.fetch_add(amount as u64, Relaxed);
        }
        if let Some(start) = start {
            cost.add(start, amount as usize);
        }
        rc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Result;

    #[test]
    fn journal_and_checkpoint_writes_are_counted_separately() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("writes.sqlite");
        let db = crate::open_writer(&path, 4, true)?;
        db.execute_batch("CREATE TABLE goods(n INTEGER); PRAGMA wal_checkpoint(TRUNCATE)")?;
        let initial = bytes().expect("writer counts are available");
        db.execute_batch("INSERT INTO goods VALUES(57)")?;
        let committed = bytes().unwrap();
        // Totals are process wide. Parallel test databases may also have written.
        assert!(committed.1 >= initial.1 + 32 + 24 + 512);
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        assert!(bytes().unwrap().0 >= committed.0 + 512);
        Ok(())
    }

    #[test]
    fn compact_layout_only_applies_when_creating_an_empty_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for compact in [false, true] {
            let path = dir.path().join(format!("world-{compact}.sqlite"));
            let conn = crate::open_writer(&path, 4, compact)?;
            conn.execute_batch("CREATE TABLE goods(n INTEGER); INSERT INTO goods VALUES(57)")?;
            let page =
                |c: &Connection| c.pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0));
            let size = page(&conn)?;
            assert_eq!(size, if compact { 512 } else { 4096 });
            drop(conn);
            let reopened = crate::open_writer(&path, 4, !compact)?;
            assert_eq!(page(&reopened)?, size);
            assert_eq!(
                reopened.query_row("SELECT n FROM goods", [], |r| r.get::<_, i64>(0))?,
                57
            );
        }
        Ok(())
    }

    #[test]
    fn extension_is_transparent_to_the_native_reader_across_rollbacks_and_restarts() -> Result<()> {
        for page in [512, 1024, 4096] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("test.sqlite");
            let writer = open(&path)?;
            writer.pragma_update(None, "page_size", page)?;
            writer.execute_batch(
                "PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;
                PRAGMA wal_autocheckpoint=0; CREATE TABLE goods(id INTEGER PRIMARY KEY, value BLOB);
                INSERT INTO goods VALUES(1,zeroblob(37))",
            )?;
            assert!(WAL.get().is_some());
            let reader = Connection::open(&path)?;
            let total = |db: &Connection| -> rusqlite::Result<i64> {
                db.query_row("SELECT SUM(length(value)) FROM goods", [], |row| row.get(0))
            };
            reader.execute_batch("BEGIN")?;
            assert_eq!(total(&reader)?, 37);
            writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO goods VALUES(2,zeroblob(90000));
                SAVEPOINT stage; UPDATE goods SET value=zeroblob(100000); ROLLBACK TO stage; COMMIT")?;
            assert_eq!(total(&reader)?, 37);
            reader.execute_batch("COMMIT")?;
            assert_eq!(total(&reader)?, 90037);
            writer.execute_batch("BEGIN IMMEDIATE;UPDATE goods SET value=zeroblob(333333)")?;
            writer.cache_flush()?;
            writer.execute_batch(
                "ROLLBACK;PRAGMA wal_checkpoint(RESTART);
                UPDATE goods SET value=zeroblob(127) WHERE id=1;
                PRAGMA wal_checkpoint(TRUNCATE);
                INSERT INTO goods VALUES(3,zeroblob(25600))",
            )?;
            assert_eq!(total(&reader)?, 115727);
            drop(reader);
            drop(writer);
            let plain = Connection::open(&path)?;
            assert_eq!(total(&plain)?, 115727);
            assert_eq!(
                plain.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
                "ok"
            );
        }
        Ok(())
    }

    #[test]
    fn native_recovery_reads_commits_but_ignores_an_interrupted_new_frame() -> Result<()> {
        const CHILD: &str = "CRUCYSIAN_TEST_APPEND_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = std::path::PathBuf::from(path);
            std::fs::File::create_new(&path)?;
            let writer = open(&path)?;
            writer.execute_batch(
                "PRAGMA page_size=512; PRAGMA journal_mode=WAL;
                PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=0;
                CREATE TABLE inventory(id INTEGER PRIMARY KEY, qty INTEGER, body BLOB);
                INSERT INTO inventory VALUES(1, 36, zeroblob(16384))",
            )?;
            // Interrupt an actual append *between* the page and its header.
            INTERRUPT.store(true, Relaxed);
            writer.execute_batch("UPDATE inventory SET qty=0,body=zeroblob(48000) WHERE id=1")?;
            panic!("No append intercepted");
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("abrupt.sqlite");
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "wal_append::tests::native_recovery_reads_commits_but_ignores_an_interrupted_new_frame"])
            .env(CHILD, &path)
            .status()?;
        assert_eq!(child.code(), Some(75));
        let plain = Connection::open(&path)?;
        assert_eq!(
            plain.query_row("SELECT qty FROM inventory", [], |r| r.get::<_, u32>(0))?,
            36
        );
        assert_eq!(
            plain.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        plain.execute_batch("UPDATE inventory SET qty=37; PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}
