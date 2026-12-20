//! Durable, single-writer SQLite authority. Calls block; invoke them off async runtimes.
//! Writes queue on the one writer thread. Reads run on the caller's thread over a pool
//! of WAL snapshots, so a read never waits for a write and a write never waits for one.
//! The schema stores only explicitly supplied data and does not define game rules.
pub mod account_profile;
mod opening_capital;
#[cfg(test)]
mod login_storm;
pub mod accounts;
pub mod passwords;
pub use passwords::PepperKeyring;
pub mod agent_journal;
pub mod missions;
pub mod aggression;
pub mod alliances;
pub mod aurum_conversion;
pub mod bills;
pub mod bulk_inventory;
pub mod certificate_mutations;
pub mod character_appearance;
pub mod character_certificates;
pub mod character_histories;
pub mod character_jump_clones;
pub mod character_medals;
pub mod character_publication;
pub mod character_recustomization;
pub mod character_runtime;
pub mod character_services;
pub mod character_sheet;
pub mod character_termination;
pub mod characters;
pub mod chat;
pub mod combat;
pub mod combat_checkpoint;
pub mod combat_history;
pub mod contact_bookmarks;
pub mod contracts;
pub mod corporation_lookup;
pub mod corporation_members;
pub mod corporation_transitions;
pub mod developer_ship_reads;
pub mod development_commands;
pub mod docked_capsule;
pub mod docked_inventory;
pub mod docked_relocation;
pub mod docked_ship_transitions;
pub mod customs;
pub mod destruction;
pub mod dogma;
pub mod faction_warfare;
pub mod fitting;
pub mod formal_wars;
pub mod gm_hangar_clear;
pub mod insurance;
pub mod inventory;
pub mod inventory_trash;
pub mod item_feed;
pub mod item_moves;
pub mod market;
pub mod manufacturing;
pub mod item_packaging;
pub mod killrights;
pub mod kills;
pub mod location_lookup;
pub mod mail;
pub mod map_history;
pub mod militia;
pub mod misc_records;
pub mod module_repair;
mod notices;
pub mod name_keys;
pub mod npc_bounties;
mod startup_coverage;
pub mod owner_lookup;
pub mod owner_notes;
pub mod pilot_license;
pub mod player_contracts;
pub mod player_corporations;
pub mod portrait_images;
pub mod public_character;
pub mod public_names;
pub mod redeem;
pub mod reprocessing;
pub mod session_times;
mod writer_memo;
pub mod settings_statistics;
pub mod skills;
pub mod space;
pub mod space_cargo;
pub mod space_events;
pub mod space_mining;
pub mod space_salvage;
pub mod standings;
mod static_import;
#[cfg(feature = "publish")]
mod static_publish;
pub mod static_lease;
pub mod static_snapshot;
pub mod station_offices;
pub mod station_presence;
pub mod station_services;
pub mod trades;
pub mod universe;
#[cfg(windows)]
pub mod volume;
mod wal_sync;

/// Cumulative (main database, journal) bytes successfully submitted by
/// the server process. Excludes sockets, other apps and filesystem metadata.
/// These counters describe software writes. The OS may coalesce them.
pub fn database_write_bytes() -> Option<(u64, u64)> {
    #[cfg(windows)]
    return wal_append::bytes();
    #[cfg(not(windows))]
    None
}
#[cfg(windows)]
mod wal_append;
pub mod wallet_ledger;
pub mod wallet_reads;
pub mod world_reports;
pub use character_publication::CharacterPublicationGuard;
pub use characters::{
    CharacterCustomizationSnapshot, CharacterIdentitySnapshot, CharacterStateSnapshot,
    CreateCharacterCommand, CreatedCharacter, CreationTemplate,
};
pub use static_import::{PublishedStatic, PublishedTable};

use fs2::FileExt;
use rusqlite::{Connection, MAIN_DB, OptionalExtension, TransactionBehavior, params};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};
use thiserror::Error;
use zeroize::Zeroizing;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    SkillRejected(#[from] crucysian_domain::skills::SkillRejection),
    #[error(transparent)]
    InsuranceRejected(#[from] crucysian_domain::insurance::InsuranceRejection),
    #[error(transparent)]
    PackagingRejected(#[from] item_packaging::PackagingRejection),
    #[error(transparent)]
    MoveRejected(#[from] item_moves::MoveRejection),
    #[error(transparent)]
    MilitiaRejected(#[from] militia::MilitiaRejection),
    #[error("database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("manifest: {0}")]
    Manifest(#[from] serde_json::Error),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid input: {0}")]
    Invalid(&'static str),
    #[error("conflict: {0}")]
    Conflict(&'static str),
    #[error("insufficient ISK funds")]
    InsufficientIsk {
        balance_minor: i64,
        amount_minor: i64,
    },
    #[error("dogma transition awaits publication")]
    PendingDogmaTransition,
    /// A fitting plan was made from a data revision that has since moved on; the
    /// caller plans again from the current state.
    #[error("fitting plan is stale")]
    StalePlan,
    #[error("character snapshot publication is busy")]
    PublicationBusy,
    /// The in-memory item index has not read this owner's items yet.
    #[error("item owner not loaded")]
    ItemOwnerUnloaded,
    #[error("record not found")]
    NotFound,
    /// The pilot is in space: a station-only action has no station to act in.
    #[error("character is not docked")]
    NotDocked,
    #[error("owned character has an incomplete legacy profile")]
    IncompleteCharacterProfile,
    #[error("account has an incomplete legacy origin or entitlement profile")]
    IncompleteAccountProfile,
    #[error("password hashing failed")]
    Password,
    #[error("storage worker stopped")]
    WorkerStopped,
    /// A rule refused this, named by the client's own message key.
    #[error("refused: {0}")]
    Refused(&'static str),
    #[error(transparent)]
    BoosterRefused(#[from] skills::BoosterRefusal),
    /// The pilot lacks skills `item` (a type) requires: the first `count` of `skills`.
    #[error("missing skills for type {item}")]
    MissingSkills { item: u32, skills: [u32; 3], count: u8 },
    #[error("outstanding contract limit: {maximum}")]
    ContractLimit { maximum: i64, internal: bool },
    /// Infomorph Psychology allows `max` jump clones and `have` are installed.
    #[error("jump clone limit: {have} of {max}")]
    JumpCloneLimit { have: i64, max: i64 },
    #[error("database integrity check failed: {0}")]
    Integrity(String),
    #[error("database schema version {0} is newer than supported")]
    NewerSchema(i64),
}
pub type Result<T> = std::result::Result<T, Error>;
pub const SCHEMA_VERSION: i64 = 47;
fn id(value: u64) -> Result<i64> {
    if value == 0 {
        return Err(Error::Invalid("ID must be positive"));
    }
    sqlite_integer(value)
}
fn sqlite_integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid("value exceeds SQLite integer range"))
}
/// Player text within the client's own field limit, counted as the client counts
/// (UTF-16 units), so every script gets the same room.
pub(crate) fn fits(text: &str, units: usize, what: &'static str) -> Result<()> {
    if crucysian_domain::text::utf16_len(text) > units {
        return Err(Error::Invalid(what));
    }
    Ok(())
}
/// The client's field limits for player text, in UTF-16 units.
pub mod text_limits {
    /// A bookmark label is cut to 100 and zipped with a tab (`ZipMemo`).
    pub const BOOKMARK_MEMO: usize = 101;
    /// The client's notes edit has no limit; this bounds what one bookmark stores.
    pub const BOOKMARK_NOTE: usize = 10_000;
    pub const BOOKMARK_FOLDER: usize = 20;
    pub const PETITION_SUBJECT: usize = 200;
    pub const PETITION_TEXT: usize = 10_000;
    pub const BULLETIN_TITLE: usize = 100;
    pub const BULLETIN_BODY: usize = 2_000;
    pub const CORPORATION_DESCRIPTION: usize = 4_000;
    pub const CORPORATION_URL: usize = 2_048;
}
fn nonempty(value: &str) -> Result<()> {
    if value.is_empty() {
        Err(Error::Invalid("empty string"))
    } else {
        Ok(())
    }
}
/// The SQL of every literal `prepare_cached` statement in this crate (build.rs).
mod statements {
    include!(concat!(env!("OUT_DIR"), "/statements.rs"));
}
/// What the database authority holds, from `[limits]` in the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    /// Writes waiting for the writer.
    pub writer_queue: usize,
    /// Reader connections.
    pub readers: usize,
    /// Compiled statements kept per connection. Every literal statement goes through
    /// `prepare_cached`; compiling one costs tens of microseconds, and up to a
    /// millisecond on a table with many triggers. All of them stay compiled.
    pub statement_cache: usize,
    /// Pilots being published to clients at once.
    pub publications: usize,
}
impl StorageLimits {
    pub fn from_config(limits: &crucysian_domain::limits::ServerLimits, sessions: usize) -> Self {
        Self {
            writer_queue: limits.writer_queue,
            readers: limits.storage_readers(),
            statement_cache: limits.statement_cache,
            publications: limits.character_publications_for(sessions),
        }
    }
    /// The configuration's defaults with this writer queue (tests and tools).
    pub fn defaults(writer_queue: usize) -> Self {
        Self {
            writer_queue,
            ..Self::from_config(
                &crucysian_domain::limits::ServerLimits::default(),
                crucysian_domain::limits::DEFAULT_MAX_SESSIONS,
            )
        }
    }
}
/// Whether a statement only reads, so a read-only connection can compile it.
fn reads_only(sql: &str) -> bool {
    let head = sql.trim_start().get(..6).unwrap_or_default();
    head.eq_ignore_ascii_case("SELECT") || head.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("WITH"))
}
/// Compile this crate's statements into the connection's cache before any pilot
/// needs them: the writer takes every one, a reader every read. A statement that
/// cannot compile yet (one naming a temporary table made later) is left to its
/// first use. Returns how many were compiled.
fn warm_statements(conn: &Connection, writer: bool) -> usize {
    statements::STATEMENTS
        .iter()
        .filter(|sql| writer || reads_only(sql))
        .filter(|sql| conn.prepare_cached(sql).is_ok())
        .count()
}
#[cfg(test)]
fn open_configured(path: &Path, statement_cache: usize) -> Result<Connection> {
    open_writer(path, statement_cache, false)
}
fn open_writer(path: &Path, statement_cache: usize, compact: bool) -> Result<Connection> {
    #[cfg(windows)]
    let conn = wal_append::open(path)?;
    #[cfg(not(windows))]
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.set_prepared_statement_cache_capacity(statement_cache);
    // Small, scattered mutations dominate an active universe. Establish
    // the page size before entering WAL, only on an empty SSD database.
    // Never rewrite an existing world or change a backup's layout.
    if compact && path.metadata()?.len() == 0 {
        conn.pragma_update(None, "page_size", 512)?;
    }
    // WAL with NORMAL sync sends each commit to the OS. A power cut can
    // lose commits since the last completed flush. Keep the database
    // consistent and do the periodic disk work on the background thread.
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;",
    )?;
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    let synchronous: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
    let foreign_keys: i64 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    if !journal.eq_ignore_ascii_case("wal") || synchronous != SYNCHRONOUS_NORMAL || foreign_keys != 1 {
        return Err(Error::Invalid(
            "SQLite cannot provide WAL, NORMAL synchronous, and foreign keys",
        ));
    }
    // The checkpoint thread moves pages out of the WAL, so a commit never does.
    // The single writer can map pages that it has not cached yet.
    conn.execute_batch(
        "PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=1073741824;",
    )?;
    if conn.pragma_query_value(None, "page_size", |r| r.get::<_, u32>(0))? == 512 {
        conn.pragma_update(None, "cache_size", 8192)?;
    }
    Ok(conn)
}
/// `PRAGMA synchronous` reads back 1 for NORMAL.
const SYNCHRONOUS_NORMAL: i64 = 1;
/// Target interval between flush starts when there are new commits.
/// An overlapping sync or WAL restart can delay a writer on a busy disk.
const SYNC_INTERVAL: Duration = Duration::from_secs(5);
/// A WAL sync or checkpoint at or above this is logged.
const SLOW_WAL_SYNC: Duration = Duration::from_millis(5);
/// Trigger ordinary passive checkpoints on this many outstanding frames.
/// The next writer after a full checkpoint may need to sync the WAL header.
const CHECKPOINT_FRAMES: u64 = 8192;
/// What the writer's commits tell the durability thread, without a lock.
#[derive(Default)]
struct WalProgress {
    /// Windows only. Give the last stage of a checkpoint a turn between jobs.
    turns: wal_sync::Turns,
    /// Frames in the WAL after the last commit (SQLite's WAL hook).
    frames: AtomicU64,
    /// Commits so far; a change means there is something to sync.
    commits: AtomicU64,
    /// Only allocated for a diagnostic run with storage profiling enabled.
    traffic: Option<wal_sync::Traffic>,
}
/// A statement on a writing connection at or above this, triggers included, is logged
/// with its SQL, as `slow call:` is for a whole call: the writer serializes every pilot.
const SLOW_STATEMENT: Duration = Duration::from_millis(2);
/// The longest SQL text a slow-statement line carries.
const SLOW_STATEMENT_TEXT: usize = 240;
thread_local! {
    /// The statements of the storage call running on this thread, kept only while
    /// storage profiling is on: `(time, SQL)` in execution order, triggers included
    /// in the statement that fired them.
    static STATEMENTS: std::cell::RefCell<Option<Vec<(Duration, String)>>> =
        const { std::cell::RefCell::new(None) };
    /// When the outermost running statement started. SQLite's own profile time
    /// has millisecond resolution on Windows, far too coarse for this.
    static STATEMENT_STARTED: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
    /// Named points inside the profiled call (`mark`), with when each was reached.
    static MARKS: std::cell::RefCell<Option<(std::time::Instant, Vec<(&'static str, std::time::Instant)>)>> =
        const { std::cell::RefCell::new(None) };
}
/// The profiled storage call on this thread has reached `phase`: its line then
/// says how long each phase took (from the previous mark, or the call's start).
/// Costs nothing measurable when profiling is off.
pub(crate) fn mark(phase: &'static str) {
    MARKS.with(|marks| {
        if let Some((_, marks)) = marks.borrow_mut().as_mut()
            && marks.len() < PROFILED_STATEMENTS
        {
            marks.push((phase, std::time::Instant::now()));
        }
    });
}
/// The most statements one profiled call keeps; a bulk job runs many thousands.
const PROFILED_STATEMENTS: usize = 4096;
/// How many of a slow call's statements its profile line names, slowest first.
const PROFILE_TOP: usize = 8;
/// The longest SQL text a profile line carries per statement.
const PROFILE_TEXT: usize = 72;
fn one_line(sql: &str, limit: usize) -> String {
    let text: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(limit).collect()
}
/// Start keeping this thread's statements and phase marks for one storage call.
fn begin_statement_profile() {
    STATEMENTS.with(|kept| *kept.borrow_mut() = Some(Vec::new()));
    MARKS.with(|marks| *marks.borrow_mut() = Some((std::time::Instant::now(), Vec::new())));
}
/// What the call ran, as `; SQL a.bc ms in N statements: 0.12 UPDATE ...; ...`.
fn end_statement_profile() -> String {
    let phases = MARKS.with(|marks| marks.borrow_mut().take()).map_or_else(String::new, |(start, marks)| {
        if marks.is_empty() {
            return String::new();
        }
        let mut previous = start;
        let parts: Vec<String> = marks
            .iter()
            .map(|(phase, at)| {
                let part = format!("{phase} {:.2}", ms(*at - previous));
                previous = *at;
                part
            })
            .collect();
        format!("; phases {}", parts.join(", "))
    });
    let Some(mut statements) = STATEMENTS.with(|kept| kept.borrow_mut().take()) else {
        return phases;
    };
    let total: Duration = statements.iter().map(|(took, _)| *took).sum();
    let count = statements.len();
    statements.sort_by(|a, b| b.0.cmp(&a.0));
    let top = statements
        .iter()
        .take(PROFILE_TOP)
        .map(|(took, sql)| format!("{:.2} {sql}", ms(*took)))
        .collect::<Vec<_>>()
        .join("; ");
    format!("{phases}; SQL {:.2} ms in {count} statements: {top}", ms(total))
}
fn log_slow_statements(conn: &mut Connection, writer: bool) -> Result<()> {
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT
            | rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(if writer { profile_writer } else { profile_reader }),
    )?;
    Ok(())
}
fn profile_writer(event: rusqlite::trace::TraceEvent<'_>) {
    profile_statement(event, true);
}
fn profile_reader(event: rusqlite::trace::TraceEvent<'_>) {
    profile_statement(event, false);
}
fn profile_statement(event: rusqlite::trace::TraceEvent<'_>, writer: bool) {
    let statement = match event {
        // A trigger's statements start inside the one that fired it: keep the outermost.
        rusqlite::trace::TraceEvent::Stmt(..) => {
            if STATEMENT_STARTED.get().is_none() {
                STATEMENT_STARTED.set(Some(std::time::Instant::now()));
            }
            return;
        }
        rusqlite::trace::TraceEvent::Profile(statement, _) => statement,
        _ => return,
    };
    let Some(took) = STATEMENT_STARTED.take().map(|started| started.elapsed()) else {
        return;
    };
    if writer && took >= SLOW_STATEMENT {
        eprintln!(
            "slow statement: {:.2} ms: {}",
            ms(took),
            one_line(&statement.sql(), SLOW_STATEMENT_TEXT)
        );
    }
    STATEMENTS.with(|kept| {
        if let Some(kept) = kept.borrow_mut().as_mut()
            && kept.len() < PROFILED_STATEMENTS
        {
            kept.push((took, one_line(&statement.sql(), PROFILE_TEXT)));
        }
    });
}
/// A read-only WAL snapshot connection. It holds no lock between transactions.
fn open_reader(path: &Path, statement_cache: usize) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.set_prepared_statement_cache_capacity(statement_cache);
    conn.execute_batch(
        "PRAGMA query_only=ON; PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY;",
    )?;
    // On Windows, let SQLite keep the individual pages in the reader cache.
    // This avoids repeatedly opening file mappings after WAL changes while
    // the drive is still flushing recently checkpointed database pages.
    conn.execute_batch(if cfg!(windows) {
        "PRAGMA mmap_size=0;"
    } else {
        "PRAGMA mmap_size=1073741824;"
    })?;
    let mut conn = conn;
    log_slow_statements(&mut conn, false)?;
    Ok(conn)
}
#[derive(Default)]
struct ReaderState {
    idle: Vec<Connection>,
    open: usize,
    closed: bool,
}
struct Readers {
    path: PathBuf,
    capacity: usize,
    statement_cache: usize,
    state: Mutex<ReaderState>,
    returned: std::sync::Condvar,
}
impl Readers {
    fn new(path: PathBuf, limits: StorageLimits) -> Self {
        Self {
            path,
            capacity: limits.readers,
            statement_cache: limits.statement_cache,
            state: Mutex::new(ReaderState::default()),
            returned: std::sync::Condvar::new(),
        }
    }
    fn acquire(&self) -> Result<ReaderLease<'_>> {
        let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
        loop {
            if state.closed {
                return Err(Error::WorkerStopped);
            }
            if let Some(conn) = state.idle.pop() {
                return Ok(ReaderLease {
                    readers: self,
                    conn: Some(conn),
                });
            }
            if state.open < self.capacity {
                state.open += 1;
                drop(state);
                return match open_reader(&self.path, self.statement_cache) {
                    Ok(conn) => Ok(ReaderLease {
                        readers: self,
                        conn: Some(conn),
                    }),
                    Err(error) => {
                        if let Ok(mut state) = self.state.lock() {
                            state.open -= 1;
                        }
                        self.returned.notify_one();
                        Err(error)
                    }
                };
            }
            state = self
                .returned
                .wait(state)
                .map_err(|_| Error::WorkerStopped)?;
        }
    }
    /// Open every reader the pool may use now, so no request pays to open one.
    /// Open every reader, all at once on their own threads, each with the schema
    /// loaded (about 14 ms on this universe, otherwise paid by its first query) and
    /// every read statement compiled. A longer startup is better than
    /// any in-game wait. Returns how many statements each reader compiled.
    fn prewarm(&self) -> Result<usize> {
        let wanted = {
            let state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
            if state.closed {
                return Ok(0);
            }
            self.capacity.saturating_sub(state.open)
        };
        let opened: Vec<Result<(Connection, usize)>> = thread::scope(|scope| {
            let workers: Vec<_> = (0..wanted)
                .map(|_| {
                    scope.spawn(|| {
                        let conn = open_reader(&self.path, self.statement_cache)?;
                        let warmed = warm_statements(&conn, false);
                        Ok((conn, warmed))
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap_or(Err(Error::WorkerStopped)))
                .collect()
        });
        let mut warmed = 0;
        for result in opened {
            let (conn, count) = result?;
            warmed = warmed.max(count);
            let mut state = self.state.lock().map_err(|_| Error::WorkerStopped)?;
            if state.closed || state.open >= self.capacity {
                continue;
            }
            state.open += 1;
            state.idle.push(conn);
            drop(state);
            self.returned.notify_one();
        }
        Ok(warmed)
    }
    /// Refuse new reads, wait out the ones running and close every connection, so
    /// the writer's final checkpoint has no reader in its way.
    fn close(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.closed = true;
        state.open -= state.idle.len();
        state.idle.clear();
        while state.open > 0 {
            match self.returned.wait(state) {
                Ok(next) => state = next,
                Err(_) => return,
            }
        }
    }
}
struct ReaderLease<'a> {
    readers: &'a Readers,
    conn: Option<Connection>,
}
impl Drop for ReaderLease<'_> {
    fn drop(&mut self) {
        // A panic mid-read may leave a transaction open, so that connection closes.
        let conn = self.conn.take().filter(|_| !thread::panicking());
        if let Ok(mut state) = self.readers.state.lock() {
            match conn {
                Some(conn) if !state.closed => state.idle.push(conn),
                _ => state.open -= 1,
            }
        }
        self.readers.returned.notify_all();
    }
}
/// Flush recent commits off the writer thread and let SQLite copy pending
/// pages in batches. Only request reuse of a large log with a small tail.
struct Checkpointer {
    stop: Arc<(Mutex<bool>, std::sync::Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Checkpointer {
    fn start(path: PathBuf, progress: Arc<WalProgress>) -> Result<Self> {
        let stop = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let signal = Arc::clone(&stop);
        #[cfg(windows)]
        let conn = wal_append::open(&path)?;
        #[cfg(not(windows))]
        let conn = Connection::open(&path)?;
        // Only the durability worker uses this short wait. Under a steady
        // write load the old 10 ms budget could expire between consecutive
        // commits, repeatedly leaving SQLite to fall back to a passive copy.
        conn.busy_timeout(wal_sync::RESTART_WAIT)?;
        // Open the main database before asking SQLite for its live WAL state.
        let _: String = conn.pragma_query_value(Some("main"), "journal_mode", |r| r.get(0))?;
        let page_size: u64 = conn.pragma_query_value(Some("main"), "page_size", |r| r.get(0))?;
        let mut wal = path.into_os_string();
        wal.push("-wal");
        let wal = PathBuf::from(wal);
        let thread = thread::Builder::new()
            .name("crucysian-checkpoint".into())
            .spawn(move || {
                let (lock, wake) = &*signal;
                let Ok(mut stopped) = lock.lock() else { return };
                let mut synced = 0;
                let mut maintenance = wal_sync::Maintenance::new(&progress.turns, page_size);
                let mut delay = SYNC_INTERVAL;
                loop {
                    // Windows can wake this condition variable spuriously.
                    // Only shutdown may shorten the interval. Flushing on an
                    // unrelated wake can turn a busy log into a sync per commit.
                    let Ok((next, _)) = wake.wait_timeout_while(stopped, delay, |stop| !*stop) else {
                        return;
                    };
                    delay = SYNC_INTERVAL;
                    stopped = next;
                    if *stopped {
                        return;
                    }
                    let commits = progress.commits.load(Ordering::Acquire);
                    if commits == synced {
                        continue;
                    }
                    let started = std::time::Instant::now();
                    let frames = progress.frames.load(Ordering::Acquire);
                    let what = match maintenance.turn(&conn, &wal, frames) {
                        Ok(action) => action,
                        Err(error) => {
                            // Never mark a failed sync as complete. Even if
                            // nobody commits again the next turn must retry.
                            eprintln!("wal maintenance failed: {error}");
                            continue;
                        }
                    };
                    // A commit landing on a sync waits for it, and the one writer serves
                    // every pilot: say when one is long enough to be felt.
                    let took = started.elapsed();
                    #[cfg(windows)]
                    wal_append::report();
                    delay = SYNC_INTERVAL.saturating_sub(took);
                    if took >= SLOW_WAL_SYNC {
                        eprintln!("slow wal {what}: {:.2} ms", ms(took));
                    }
                    synced = commits;
                    if let Some(traffic) = &progress.traffic {
                        traffic.report_if_due();
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
    fn stop(&mut self) {
        if let Ok(mut stopped) = self.stop.0.lock() {
            *stopped = true;
        }
        self.stop.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn reserve_backup(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    Ok(())
}
fn check(conn: &Connection) -> Result<()> {
    let result: String = conn.prepare_cached("PRAGMA integrity_check")?.query_row([], |r| r.get(0))?;
    if result != "ok" {
        return Err(Error::Integrity(result));
    }
    let mut stmt = conn.prepare_cached("PRAGMA foreign_key_check")?;
    if stmt.query([])?.next()?.is_some() {
        return Err(Error::Integrity("foreign key violation".into()));
    }
    Ok(())
}
fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::NewerSchema(version));
    }
    if version == SCHEMA_VERSION {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        inventory_trash::ensure_pending_index(&tx)?;
        tx.commit()?;
        return Ok(());
    }
    // 44 has sealed journal origins. 45 has Security tickets, which move
    // into the shared agent ledger without changing progress or balances.
    if matches!(version, 44..=46) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if version < 46 {
            missions::migrate(&tx)?;
        }
        missions::migrate_installations(&tx)?;
        inventory_trash::ensure_pending_index(&tx)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        return Ok(());
    }
    if version != 0 {
        return Err(Error::Conflict(
            "this development database predates the current schema; build a new one",
        ));
    }
    // Every step shares one transaction, so a failure leaves the file unchanged.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        tx.execute_batch(r#"
        CREATE TABLE accounts(id INTEGER PRIMARY KEY CHECK(id>0), username TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL);
        CREATE TABLE account_roles(account_id INTEGER PRIMARY KEY REFERENCES accounts(id), roles INTEGER NOT NULL CHECK(roles>0));
        CREATE TABLE account_access(account_id INTEGER PRIMARY KEY REFERENCES accounts(id), access INTEGER NOT NULL CHECK(access IN (1,2)), reason TEXT NOT NULL CHECK(length(reason)<=255), changed_filetime INTEGER NOT NULL CHECK(changed_filetime>0), actor_account_id INTEGER NOT NULL REFERENCES accounts(id));
        CREATE TABLE characters(id INTEGER PRIMARY KEY CHECK(id>0), account_id INTEGER NOT NULL REFERENCES accounts(id), name TEXT NOT NULL UNIQUE, delete_prepare_time INTEGER CHECK(delete_prepare_time IS NULL OR delete_prepare_time >= 0));
        CREATE INDEX characters_account_selection ON characters(account_id,id);
        CREATE UNIQUE INDEX characters_name_nocase ON characters(name COLLATE NOCASE);
        CREATE TABLE static_table_registry(source_name TEXT PRIMARY KEY, table_name TEXT NOT NULL UNIQUE, row_count INTEGER NOT NULL CHECK(row_count>=0));
        CREATE TABLE static_publication(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation INTEGER NOT NULL, sqlite_sha256 TEXT NOT NULL, manifest_sha256 TEXT NOT NULL, manifest_json TEXT NOT NULL);
        CREATE TABLE items(id INTEGER PRIMARY KEY CHECK(id>0), type_id INTEGER NOT NULL CHECK(type_id>0), owner_id INTEGER NOT NULL CHECK(owner_id>0), location_id INTEGER NOT NULL CHECK(location_id>0), quantity INTEGER NOT NULL CHECK(quantity>0));
        CREATE TABLE item_moves(op TEXT PRIMARY KEY, item_id INTEGER NOT NULL REFERENCES items(id), from_owner INTEGER NOT NULL CHECK(from_owner>0), from_location INTEGER NOT NULL CHECK(from_location>0), to_owner INTEGER NOT NULL CHECK(to_owner>0), to_location INTEGER NOT NULL CHECK(to_location>0));
        CREATE TABLE wallets(id INTEGER PRIMARY KEY CHECK(id>0), balance INTEGER NOT NULL DEFAULT 0, allow_negative INTEGER NOT NULL CHECK(allow_negative IN (0,1)), CHECK(allow_negative=1 OR balance>=0));
        CREATE TABLE wallet_transfers(op TEXT PRIMARY KEY, source INTEGER NOT NULL REFERENCES wallets(id), destination INTEGER NOT NULL REFERENCES wallets(id), amount INTEGER NOT NULL CHECK(amount>0), CHECK(source<>destination));
        CREATE TABLE wallet_entries(op TEXT NOT NULL REFERENCES wallet_transfers(op), wallet_id INTEGER NOT NULL REFERENCES wallets(id), delta INTEGER NOT NULL CHECK(delta<>0), PRIMARY KEY(op,wallet_id));
        CREATE TABLE static_generation(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation INTEGER NOT NULL CHECK(generation>=0));
        INSERT INTO static_generation VALUES(1,0);
        CREATE TABLE static_records(kind TEXT NOT NULL, record_key TEXT NOT NULL, payload BLOB NOT NULL, PRIMARY KEY(kind,record_key));
        "#)?;
    }
    // Each domain creates its own tables, in dependency order.
    characters::migrate(&tx)?;
    inventory::migrate(&tx)?;
    character_runtime::migrate(&tx)?;
    character_runtime::migrate_item_container_revisions(&tx)?;
    account_profile::migrate(&tx)?;
    skills::migrate(&tx)?;
    character_services::migrate(&tx)?;
    character_sheet::migrate(&tx)?;
    chat::migrate(&tx)?;
    dogma::migrate(&tx)?;
    development_commands::migrate(&tx)?;
    standings::migrate(&tx)?;
    agent_journal::migrate(&tx)?;
    missions::migrate(&tx)?;
    missions::migrate_installations(&tx)?;
    universe::migrate(&tx)?;
    killrights::migrate(&tx)?;
    formal_wars::migrate(&tx)?;
    redeem::migrate(&tx)?;
    station_offices::migrate(&tx)?;
    contact_bookmarks::migrate(&tx)?;
    contracts::migrate(&tx)?;
    settings_statistics::migrate(&tx)?;
    faction_warfare::migrate(&tx)?;
    world_reports::migrate(&tx)?;
    portrait_images::migrate(&tx)?;
    account_profile::migrate_subscription(&tx)?;
    wallet_reads::migrate(&tx)?;
    corporation_members::migrate(&tx)?;
    character_certificates::migrate(&tx)?;
    bulk_inventory::migrate(&tx)?;
    inventory_trash::migrate(&tx)?;
    inventory_trash::ensure_pending_index(&tx)?;
    docked_ship_transitions::migrate(&tx)?;
    reprocessing::migrate(&tx)?;
    map_history::migrate(&tx)?;
    character_recustomization::migrate(&tx)?;
    wallet_reads::migrate_aur_journal(&tx)?;
    chat::migrate_metadata(&tx)?;
    combat_history::migrate(&tx)?;
    aggression::migrate(&tx)?;
    mail::migrate(&tx)?;
    chat::migrate_named_channels(&tx)?;
    character_histories::migrate(&tx)?;
    character_medals::migrate(&tx)?;
    certificate_mutations::migrate(&tx)?;
    skills::migrate_player_mutations(&tx)?;
    skills::migrate_boosters(&tx)?;
    session_times::migrate(&tx)?;
    character_sheet::migrate_notes(&tx)?;
    character_jump_clones::migrate(&tx)?;
    docked_relocation::migrate(&tx)?;
    mail::migrate_v22(&tx)?;
    contact_bookmarks::migrate_v22(&tx)?;
    wallet_ledger::migrate_v22(&tx)?;
    insurance::migrate(&tx)?;
    wallet_ledger::migrate_insurance_journal(&tx)?;
    character_publication::migrate_shared_reads(&tx)?;
    wallet_ledger::migrate_service_journal(&tx)?;
    station_services::migrate(&tx)?;
    owner_notes::migrate(&tx)?;
    character_termination::migrate(&tx)?;
    corporation_transitions::migrate(&tx)?;
    militia::migrate(&tx)?;
    player_corporations::migrate(&tx)?;
    alliances::migrate(&tx)?;
    misc_records::migrate(&tx)?;
    player_contracts::migrate(&tx)?;
    trades::migrate(&tx)?;
    bills::migrate(&tx)?;
    space::migrate(&tx)?;
    fitting::migrate(&tx)?;
    destruction::migrate(&tx)?;
    fitting::migrate_weapon_banks(&tx)?;
    combat::migrate(&tx)?;
    combat_checkpoint::migrate(&tx)?;
    space_cargo::migrate(&tx)?;
    space::migrate_tr(&tx)?;
    docked_relocation::migrate_runtime_guard(&tx)?;
    space_mining::migrate(&tx)?;
    npc_bounties::migrate(&tx)?;
    space_events::migrate(&tx)?;
    market::migrate(&tx)?;
    module_repair::migrate(&tx)?;
    notices::migrate(&tx)?;
    tx.execute_batch(name_keys::SCHEMA)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}
const SLOW_STORAGE: Duration = Duration::from_micros(500);
/// Storage work at or above this is logged while profiling. A measurement on a small
/// universe lowers it with `CRUCYSIAN_PROFILE_STORAGE_MICROS` (0 logs every call),
/// which also turns profiling on for whatever opens the universe.
fn slow_storage() -> Duration {
    static LIMIT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("CRUCYSIAN_PROFILE_STORAGE_MICROS")
            .ok()
            .and_then(|value| value.parse().ok())
            .map_or(SLOW_STORAGE, Duration::from_micros)
    })
}
fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
type Job = Box<dyn FnOnce(&mut Connection) + Send + 'static>;
struct Lifecycle {
    sender: Option<SyncSender<Job>>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}
/// What one storage call site has cost while a ledger ran.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SiteCost {
    /// On the one writer (true) or on a reader.
    pub writer: bool,
    /// The storage function that asked, as `file:line`; a publication fence taken
    /// between writer jobs is "publication reserve".
    pub site: String,
    pub jobs: u64,
    /// Writer jobs that changed no row: reads and checks that waited in the
    /// writer's queue and held it for nothing.
    pub unchanged: u64,
    pub run: Duration,
    /// Time queued behind other writer jobs, or waiting for a free reader.
    pub waited: Duration,
}
/// Costs per call site, kept only while a ledger runs (a benchmark, a diagnosis):
/// every call then takes this one lock, so it is not left on in normal play.
#[derive(Default)]
struct Ledger {
    on: AtomicBool,
    sites: Mutex<std::collections::HashMap<(bool, &'static str, u32), SiteCost>>,
}
/// The ledger's name for a fence taken on the writer (it has no call site).
const LEDGER_RESERVE: &str = "publication reserve";
struct Shared {
    ledger: Ledger,
    profile_storage: AtomicBool,
    measure_wal: bool,
    lifecycle: Mutex<Lifecycle>,
    path: PathBuf,
    static_leases: Arc<AtomicUsize>,
    character_publications: Arc<character_publication::PublicationReleases>,
    dogma_evaluator: Mutex<Option<std::sync::Weak<dyn dogma::DogmaTransitionEvaluator>>>,
    item_projection: Arc<item_feed::ItemProjection>,
    roster_generation: Arc<corporation_lookup::RosterGeneration>,
    readers: Readers,
    checkpointer: Mutex<Option<Checkpointer>>,
}
impl Shared {
    /// Add one finished call to the running ledger.
    fn note(
        &self,
        writer: bool,
        file: &'static str,
        line: u32,
        run: Duration,
        waited: Duration,
        changed: bool,
    ) {
        if let Ok(mut sites) = self.ledger.sites.lock() {
            let cost = sites.entry((writer, file, line)).or_default();
            cost.jobs += 1;
            cost.unchanged += u64::from(writer && !changed);
            cost.run += run;
            cost.waited += waited;
        }
    }
    /// Everything except the writer, which must outlive all of it.
    fn stop_background(&self) {
        self.readers.close();
        if let Ok(mut checkpointer) = self.checkpointer.lock()
            && let Some(mut running) = checkpointer.take()
        {
            running.stop();
        }
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        self.stop_background();
        // Dropping the final handle also drains accepted jobs and releases the lock.
        let state = self.lifecycle.get_mut().unwrap_or_else(|e| e.into_inner());
        drop(state.sender.take());
        if let Some(worker) = state.worker.take() {
            let _ = worker.join();
        }
    }
}
#[derive(Clone)]
pub struct Storage {
    shared: Arc<Shared>,
}
fn checkpoint(conn: &Connection) -> Result<()> {
    let (busy, _log, _checkpointed): (i64, i64, i64) =
        conn.prepare_cached("PRAGMA wal_checkpoint(FULL)")?.query_row([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if busy != 0 {
        return Err(Error::Conflict("checkpoint blocked by another connection"));
    }
    Ok(())
}
impl Storage {
    /// True only for handles sharing the same authority and writer lifecycle.
    /// A reopened database is a different authority, even at the same path.
    pub fn same_authority(&self, other: &Storage) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Starts a dedicated bounded writer. Successful mutations return only after commit.
    /// A process-wide and cross-process lock prevents a second authority for this path.
    /// Open with the configuration's default limits and this writer queue
    /// (tests and tools; the server uses `open_with`).
    pub fn open(path: impl AsRef<Path>, queue_capacity: usize) -> Result<Self> {
        Self::open_with(path, StorageLimits::defaults(queue_capacity))
    }
    pub fn open_with(path: impl AsRef<Path>, limits: StorageLimits) -> Result<Self> {
        Self::open_authority(path.as_ref(), limits, false)
    }
    /// Open an existing authority to read only (opt-in tools and tests against the
    /// working universe, which a running server may hold): every connection is
    /// read-only, nothing is migrated or checkpointed and no authority lock is
    /// taken, so any write fails in SQLite. The schema must already be current.
    pub fn open_read_only(path: impl AsRef<Path>, limits: StorageLimits) -> Result<Self> {
        Self::open_authority(path.as_ref(), limits, true)
    }
    fn open_authority(path: &Path, limits: StorageLimits, read_only: bool) -> Result<Self> {
        let queue_capacity = limits.writer_queue;
        if queue_capacity == 0 || limits.readers == 0 || limits.statement_cache == 0
            || limits.publications == 0
        {
            return Err(Error::Invalid("storage limits must be positive"));
        }
        let lock = if read_only {
            None
        } else {
            drop(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(path)?,
            );
            let mut lock_path = std::fs::canonicalize(path)?.into_os_string();
            lock_path.push(".crucysian.lock");
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(PathBuf::from(lock_path))?;
            lock.try_lock_exclusive().map_err(|e| {
                if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                    Error::Conflict("authority already open")
                } else {
                    Error::Io(e)
                }
            })?;
            Some(lock)
        };
        let path = std::fs::canonicalize(path)?;
        #[cfg(windows)]
        let compact = !read_only && path.metadata()?.len() == 0
            && crate::volume::seek_penalty(&path) == Some(false);
        #[cfg(not(windows))]
        let compact = false;
        let (sender, receiver) = mpsc::sync_channel::<Job>(queue_capacity);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let character_publications =
            Arc::new(character_publication::PublicationReleases::new(limits.publications));
        let worker_publications = Arc::clone(&character_publications);
        let profile = std::env::var_os("CRUCYSIAN_PROFILE_STORAGE_MICROS").is_some();
        // WAL attribution does not need per-statement SQL capture. Keep
        // long duration measurements cheap enough to use on a busy host.
        let measure_wal = profile || std::env::var_os("CRUCYSIAN_WAL_TRAFFIC").is_some();
        let wal_progress = Arc::new(WalProgress {
            traffic: (measure_wal && !read_only).then(wal_sync::Traffic::default),
            ..Default::default()
        });
        let commit_progress = Arc::clone(&wal_progress);
        let job_progress = Arc::clone(&wal_progress);
        let item_projection = Arc::new(item_feed::ItemProjection::default());
        let writer_projection = Arc::clone(&item_projection);
        let roster_generation = Arc::new(corporation_lookup::RosterGeneration::default());
        let writer_rosters = Arc::clone(&roster_generation);
        let shared_path = path.clone();
        let worker = thread::Builder::new()
            .name("crucysian-sqlite".into())
            .spawn(move || {
                let _lock = lock;
                let opened = if read_only {
                    open_reader(&path, limits.statement_cache).and_then(|c| {
                        let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
                        if version != SCHEMA_VERSION {
                            return Err(Error::Conflict("a read-only authority must already be at the current schema"));
                        }
                        Ok(c)
                    })
                } else { open_writer(&path, limits.statement_cache, compact).and_then(|mut c| {
                    character_publication::install_fence_function(
                        &c,
                        Arc::clone(&worker_publications),
                    )?;
                    migrate(&mut c)?;
                    combat_checkpoint::reconcile_spent_slots(&mut c)?;
                    c.execute_batch(startup_coverage::SCHEMA)?;
                    // Profile live work only: schema setup is one-time and not a pilot's wait.
                    log_slow_statements(&mut c, true)?;
                    // Each commit tells the durability thread what it left in the WAL.
                    c.wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, frames: std::ffi::c_int| {
                        let frames = frames.max(0) as u64;
                        if let Some(traffic) = &commit_progress.traffic {
                            traffic.commit(commit_progress.frames.load(Ordering::Relaxed), frames);
                        }
                        commit_progress.frames.store(frames, Ordering::Release);
                        commit_progress.commits.fetch_add(1, Ordering::AcqRel);
                        Ok(())
                    }))?;
                    item_feed::install_writer_hooks(&mut c, &writer_projection, &writer_rosters)?;
                    Ok(c)
                }) };
                match opened {
                    Ok(mut conn) => {
                        if ready_tx.send(Ok(())).is_err() {
                            return Ok(());
                        }
                        while let Ok(job) = receiver.recv() {
                            let _job = (cfg!(windows) && !read_only).then(|| job_progress.turns.job());
                            // After anything that may have written: the pilots it
                            // changed are quiet again (character_publication.rs).
                            worker_publications.drain(&mut conn)?;
                            worker_publications.settle();
                            job(&mut conn);
                            writer_rosters.settle();
                            worker_publications.settle();
                            worker_publications.drain(&mut conn)?;
                            writer_rosters.settle();
                            worker_publications.settle();
                        }
                        worker_publications.drain(&mut conn)?;
                        if read_only { Ok(()) } else { checkpoint(&conn) }
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        Ok(())
                    }
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shared: Arc::new(Shared {
                    ledger: Ledger::default(),
                    profile_storage: AtomicBool::new(profile),
                    measure_wal: measure_wal && !read_only,
                    lifecycle: Mutex::new(Lifecycle {
                        sender: Some(sender),
                        worker: Some(worker),
                    }),
                    readers: Readers::new(shared_path.clone(), limits),
                    checkpointer: Mutex::new(if read_only {
                        None
                    } else {
                        Some(Checkpointer::start(shared_path.clone(), wal_progress)?)
                    }),
                    path: shared_path,
                    static_leases: Arc::new(AtomicUsize::new(0)),
                    character_publications,
                    dogma_evaluator: Mutex::new(None),
                    item_projection,
                    roster_generation,
                }),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err(Error::WorkerStopped)
            }
        }
    }
    /// Before serving players: the writer compiles every statement and each reader
    /// loads the schema and compiles every read, so no pilot's first call of a kind
    /// pays for compiling it. Returns (writer statements, statements per reader).
    pub fn warm_statements(&self) -> Result<(usize, usize)> {
        let writer = self.call(|conn| Ok(warm_statements(conn, true)))?;
        let reader = self.shared.readers.prewarm()?;
        Ok((writer, reader))
    }
    /// Tests elsewhere in the workspace run SQL where publication fences live: on the
    /// writer, between jobs, exactly as every mutation does.
    #[cfg(feature = "test-support")]
    pub fn execute_on_writer(&self, sql: &'static str, params: Vec<i64>) -> Result<usize> {
        self.call(move |conn| Ok(conn.execute(sql, rusqlite::params_from_iter(params))?))
    }
    /// Log storage work that reaches SLOW_STORAGE, with the storage function that
    /// asked for it, once the server is serving players (startup work is excluded).
    pub fn profile_storage_calls(&self) {
        self.shared.profile_storage.store(true, Ordering::Release);
    }
    /// Start counting what every storage call site costs (see `SiteCost`), from zero.
    pub fn start_ledger(&self) {
        if let Ok(mut sites) = self.shared.ledger.sites.lock() {
            sites.clear();
        }
        self.shared.ledger.on.store(true, Ordering::Release);
    }
    /// The ledger so far, costliest first (writer sites before reader sites), and
    /// start again from zero.
    pub fn take_ledger(&self) -> Vec<SiteCost> {
        let Ok(mut sites) = self.shared.ledger.sites.lock() else {
            return Vec::new();
        };
        let mut costs: Vec<SiteCost> = sites
            .drain()
            .map(|((writer, file, line), cost)| SiteCost {
                writer,
                site: if file == LEDGER_RESERVE {
                    file.to_owned()
                } else {
                    format!("{file}:{line}")
                },
                ..cost
            })
            .collect();
        costs.sort_by(|a, b| b.writer.cmp(&a.writer).then(b.run.cmp(&a.run)));
        costs
    }
    #[track_caller]
    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let site = std::panic::Location::caller();
        let queued = std::time::Instant::now();
        let (tx, rx) = mpsc::sync_channel(1);
        let projection = Arc::clone(&self.shared.item_projection);
        let measure_wal = self.shared.measure_wal;
        let profiled = self.shared.profile_storage.load(Ordering::Acquire);
        let ledger = self.shared.ledger.on.load(Ordering::Acquire);
        {
            // Serialize queue acceptance against shutdown, including a blocked bounded send.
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
                    let started = std::time::Instant::now();
                    if profiled {
                        begin_statement_profile();
                    }
                    if measure_wal {
                        wal_sync::Traffic::site(site.file(), site.line());
                    }
                    let rows_before = conn.total_changes();
                    let result = f(conn);
                    let ran = started.elapsed();
                    if measure_wal {
                        wal_sync::Traffic::between_jobs();
                    }
                    let changed = conn.total_changes() != rows_before;
                    let statements = end_statement_profile();
                    // The projection must hold this commit before its caller knows.
                    projection.sync(conn);
                    let _ = tx.send((
                        result,
                        started - queued,
                        ran,
                        started.elapsed() - ran,
                        statements,
                        changed,
                    ));
                }))
                .map_err(|_| Error::WorkerStopped)?;
        }
        let (result, waited, ran, synced, statements, changed) =
            rx.recv().map_err(|_| Error::WorkerStopped)?;
        if ledger {
            self.shared
                .note(true, site.file(), site.line(), ran, waited, changed);
        }
        if profiled {
            let total = queued.elapsed();
            if total >= slow_storage() {
                eprintln!(
                    "slow storage: writer {:.2} ms at {}:{} (queue {:.2}, run {:.2}, item feed {:.2}, reply {:.2} ms{statements})",
                    ms(total),
                    site.file(),
                    site.line(),
                    ms(waited),
                    ms(ran),
                    ms(synced),
                    ms(total.saturating_sub(waited + ran + synced))
                );
            }
        }
        result.map_err(dogma::map_pending_fence)
    }
    /// Run a read on the calling thread over its own WAL snapshot. It sees every
    /// commit acknowledged before it started and cannot write: the connection is
    /// read-only, so a write here fails rather than racing the writer thread.
    /// A read that reports settled skills. It runs on a reader, where `body` returns
    /// `None` if settlement has work to write; only then does it run on the writer.
    #[track_caller]
    fn read_settled<T: Send + 'static>(
        &self,
        body: impl Fn(&rusqlite::Transaction<'_>, skills::Settlement) -> Result<Option<T>>
        + Send
        + Sync
        + 'static,
    ) -> Result<T> {
        self.read_settled_then(body, || {})
    }
    /// `read_settled`, running `before_writer` on this thread when the read must go
    /// to the writer (to rehearse the settlement it will make).
    #[track_caller]
    fn read_settled_then<T: Send + 'static>(
        &self,
        body: impl Fn(&rusqlite::Transaction<'_>, skills::Settlement) -> Result<Option<T>>
        + Send
        + Sync
        + 'static,
        before_writer: impl FnOnce(),
    ) -> Result<T> {
        let body = Arc::new(body);
        let reader = Arc::clone(&body);
        let read = self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let result = reader(&tx, skills::Settlement::Read)?;
            tx.commit()?;
            Ok(result)
        })?;
        if let Some(result) = read {
            return Ok(result);
        }
        before_writer();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = body(&tx, skills::Settlement::Write)?
                .ok_or_else(|| Error::Integrity("settlement left no snapshot".into()))?;
            tx.commit()?;
            Ok(result)
        })
    }
    #[track_caller]
    fn read<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let site = std::panic::Location::caller();
        let asked = std::time::Instant::now();
        let mut lease = self.shared.readers.acquire()?;
        let started = std::time::Instant::now();
        let conn = lease.conn.as_mut().ok_or(Error::WorkerStopped)?;
        let profiled = self.shared.profile_storage.load(Ordering::Acquire);
        if profiled {
            begin_statement_profile();
        }
        let result = f(conn).map_err(dogma::map_pending_fence);
        if self.shared.ledger.on.load(Ordering::Acquire) {
            self.shared.note(
                false,
                site.file(),
                site.line(),
                started.elapsed(),
                started - asked,
                false,
            );
        }
        if profiled {
            let statements = end_statement_profile();
            let total = asked.elapsed();
            if total >= slow_storage() {
                eprintln!(
                    "slow storage: reader {:.2} ms at {}:{} (waited for a reader {:.2} ms{statements})",
                    ms(total),
                    site.file(),
                    site.line(),
                    ms(started - asked)
                );
            }
        }
        result
    }
    /// Drain all accepted work, checkpoint, join the worker, and close all clones.
    /// This blocks; call outside async runtime threads. Repeated shutdown is harmless.
    /// Shut down once in-flight work has let go: when the server closes, a worker
    /// can still hold a static lease or a character publication for a moment after
    /// the listeners stop. Waits at most `limit`, then reports what is still held.
    pub fn shutdown_when_released(&self, limit: Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + limit;
        while (self.shared.static_leases.load(Ordering::SeqCst) != 0
            || self.shared.character_publications.live() != 0)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        self.shutdown()
    }
    pub fn shutdown(&self) -> Result<()> {
        let mut state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        if self.shared.static_leases.load(Ordering::SeqCst) != 0 {
            return Err(Error::Conflict("static publication lease still active"));
        }
        // Refuses while a fence is live, and from here grants no more.
        self.shared.character_publications.close()?;
        self.shared.stop_background();
        drop(state.sender.take());
        match state.worker.take() {
            Some(worker) => worker.join().map_err(|_| Error::WorkerStopped)?,
            None => Ok(()),
        }
    }
    /// Read every page of the database and check its integrity and foreign keys.
    /// Its cost grows with the file, so it is an operator step, never startup's.
    pub fn verify(&self) -> Result<()> {
        self.call(|c| check(c))
    }
    /// Complete a full WAL checkpoint, returning an error if another reader blocks it.
    pub fn flush(&self) -> Result<()> {
        self.call(|c| checkpoint(c))
    }
    /// Report the active schema and static generation. Cheap at any size: the full
    /// integrity check reads the whole file, so it runs only when asked (`verify`).
    pub fn status(&self) -> Result<Status> {
        self.call(|c| {
            let schema_version = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
            let generation: i64 = c.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
                |r| r.get(0),
            )?;
            Ok(Status {
                schema_version,
                static_generation: generation as u64,
            })
        })
    }
    /// Passwords are stored as peppered, account-bound Argon2id hashes (passwords.rs).
    pub fn create_account(
        &self,
        account_id: u64,
        username: String,
        password: String,
        keyring: &PepperKeyring,
    ) -> Result<()> {
        self.create_account_with_policy(
            account_id,
            username,
            password,
            account_profile::NewAccountPolicy::LocalNonexpiring,
            keyring,
        )
    }

    /// Explicit creation policy for a genuinely new production or local account.
    pub fn create_account_with_policy(
        &self,
        account_id: u64,
        username: String,
        password: String,
        policy: account_profile::NewAccountPolicy,
        keyring: &PepperKeyring,
    ) -> Result<()> {
        policy.validate()?;
        let password = Zeroizing::new(password);
        let account_id = id(account_id)?;
        nonempty(&username)?;
        nonempty(&password)?;
        let hash = passwords::hash(keyring, &username, &password)?;
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.prepare_cached("INSERT INTO accounts(id,username,password_hash) VALUES(?1,?2,?3)")?.execute(params![account_id, username, hash],
            )?;
            if !name_keys::claim(&tx, name_keys::NameKind::Account, &username, account_id)? {
                return Err(Error::Conflict("account name already exists"));
            }
            account_profile::initialize_new_with_policy(&tx, account_id, policy)?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn verify_password(
        &self,
        username: String,
        password: String,
        keyring: &PepperKeyring,
    ) -> Result<bool> {
        let password = Zeroizing::new(password);
        let stored: Option<(String, String)> = self.read(move |c| {
            Ok(c.prepare_cached("SELECT a.username,a.password_hash FROM name_keys k JOIN accounts a ON a.id=k.owner_id WHERE k.kind=?1 AND k.name_key=?2")?.query_row(params![name_keys::NameKind::Account as i64, crucysian_domain::text::name_key(&username)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })?;
        Ok(match stored {
            Some((_, h)) if h == accounts::DEVELOPMENT_PASSWORD_MARKER => false,
            Some((name, h)) => matches!(
                passwords::verify(keyring, &name, &h, &password),
                passwords::Verified::Valid { .. }
            ),
            None => false,
        })
    }
    pub fn create_character(&self, character_id: u64, account_id: u64, name: String) -> Result<()> {
        let (character_id, account_id) = (id(character_id)?, id(account_id)?);
        nonempty(&name)?;
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            characters::StaticIdCheck::load(&tx)?.ensure_available(&tx, character_id)?;
            tx.prepare_cached("INSERT INTO characters(id,account_id,name) VALUES(?1,?2,?3)")?.execute(params![character_id, account_id, name],
            )?;
            if !name_keys::claim(&tx, name_keys::NameKind::Character, &name, character_id)? {
                return Err(Error::Conflict("character name already exists"));
            }
            tx.commit()?;
            Ok(())
        })
    }
    pub fn characters(&self, account_id: u64) -> Result<Vec<Character>> {
        let account_id = id(account_id)?;
        self.read(move |c| {
            let mut s =
                c.prepare_cached("SELECT id,name FROM characters WHERE account_id=?1 ORDER BY id")?;
            let rows = s.query_map([account_id], |r| {
                Ok(Character {
                    id: r.get::<_, i64>(0)? as u64,
                    account_id: account_id as u64,
                    name: r.get(1)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }
    /// Whether a character already answers to this name, in any letter case or
    /// script (`name_keys`). Advisory: character creation checks again inside its
    /// write transaction. Calls block and must run off async/simulation threads.
    pub fn character_name_exists(&self, name: String) -> Result<bool> {
        if name.is_empty() || name.len() > 1024 || name.as_bytes().contains(&0) {
            return Err(Error::Invalid("invalid character name lookup"));
        }
        self.read(move |c| {
            Ok(name_keys::owner(c, name_keys::NameKind::Character, &name)?.is_some())
        })
    }
    /// Account-scoped selection, ordered by ID. More than three persisted rows
    /// is an error; never hide an existing character by truncating a result.
    /// Runs on the storage worker and must be called off async/simulation threads.
    pub fn characters_for_selection(&self, account_id: u64) -> Result<Vec<SelectionCharacter>> {
        let account_id = id(account_id)?;
        self.read(move |c| {
            let mut statement = c.prepare_cached("SELECT id, CASE WHEN length(CAST(name AS BLOB)) BETWEEN 1 AND 1024 THEN name END, delete_prepare_time FROM characters c WHERE account_id=?1 AND NOT EXISTS(SELECT 1 FROM character_terminations t WHERE t.character_id=c.id) ORDER BY id LIMIT 4")?;
            let mut rows = statement.query([account_id])?;
            let mut result = Vec::with_capacity(3);
            while let Some(row) = rows.next()? {
                if result.len() == 3 {
                    return Err(Error::Integrity("account exceeds character selection capacity".into()));
                }
                let name: Option<String> = row.get(1)?;
                let character_id: i64 = row.get(0)?;
                let timestamp: Option<i64> = row.get(2)?;
                if character_id <= 0 || timestamp.is_some_and(|t| t < 0) {
                    return Err(Error::Integrity("invalid character selection record".into()));
                }
                result.push(SelectionCharacter {
                    id: character_id as u64,
                    name: name.ok_or(Error::Invalid("character selection name length"))?,
                    delete_prepare_time: timestamp.map(|t| t as u64),
                });
            }
            Ok(result)
        })
    }
    /// Persist the account-owned pending-deletion timestamp. `None` records
    /// that no deletion is pending; this does not itself delete a character.
    pub fn set_character_delete_prepare_time(
        &self,
        account_id: u64,
        character_id: u64,
        time: Option<u64>,
    ) -> Result<()> {
        let account_id = id(account_id)?;
        let character_id = id(character_id)?;
        let time = time.map(sqlite_integer).transpose()?;
        self.call(move |c| {
            if c.prepare_cached("UPDATE characters SET delete_prepare_time=?1 WHERE account_id=?2 AND id=?3")?.execute(params![time, account_id, character_id],
            )? != 1
            {
                return Err(Error::NotFound);
            }
            Ok(())
        })
    }
    pub fn create_item(&self, item: Item) -> Result<()> {
        let (item_id, type_id, owner, location, quantity) = (
            id(item.id)?,
            id(item.type_id)?,
            id(item.owner_id)?,
            id(item.location_id)?,
            id(item.quantity)?,
        );
        if quantity == 0 {
            return Err(Error::Invalid("zero quantity"));
        }
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            characters::StaticIdCheck::load(&tx)?.ensure_available(&tx, item_id)?;
            tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![item_id, type_id, owner, location, quantity],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn item(&self, item_id: u64) -> Result<Option<Item>> {
        let item_id = id(item_id)?;
        self.read(move |c| {
            Ok(c.prepare_cached("SELECT type_id,owner_id,location_id,quantity FROM items WHERE id=?1")?.query_row([item_id],
                |r| {
                    Ok(Item {
                        id: item_id as u64,
                        type_id: r.get::<_, i64>(0)? as u64,
                        owner_id: r.get::<_, i64>(1)? as u64,
                        location_id: r.get::<_, i64>(2)? as u64,
                        quantity: r.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .optional()?)
        })
    }
    /// Move an entire stack using compare-and-swap ownership/location and a stable operation key.
    pub fn move_item(&self, operation: String, item_id: u64, from: Place, to: Place) -> Result<()> {
        nonempty(&operation)?;
        let (item_id, fo, fl, to_owner, tl) = (
            id(item_id)?,
            id(from.owner_id)?,
            id(from.location_id)?,
            id(to.owner_id)?,
            id(to.location_id)?,
        );
        let effective_filetime = if fo != to_owner || (tl == 10 && fl != 10) {
            Some(
                crucysian_domain::clock::filetime_now()
                    .map_err(|_| Error::Invalid("item move clock unavailable"))?,
            )
        } else {
            None
        };
        self.call(move |c| { let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let old: Option<(i64,i64,i64,i64,i64)> = tx.prepare_cached("SELECT item_id,from_owner,from_location,to_owner,to_location FROM item_moves WHERE op=?1")?.query_row([&operation], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
            if let Some(old) = old { if tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM item_move_metadata WHERE op=?1)")?.query_row([&operation], |r| r.get::<_, bool>(0))? || old != (item_id,fo,fl,to_owner,tl) { return Err(Error::Conflict("operation key reused")); } return Ok(()); }
            if let Some(at) = effective_filetime {
                let matched: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id=?1 AND owner_id=?2 AND location_id=?3)")?.query_row(params![item_id,fo,fl], |r| r.get(0))?;
                if !matched { return Err(Error::Conflict("item missing or moved")); }
                insurance::invalidate_for_item_lifecycle(&tx, item_id as u64, fo as u64, at)?;
            }
            let n = tx.prepare_cached("UPDATE items SET owner_id=?1,location_id=?2 WHERE id=?3 AND owner_id=?4 AND location_id=?5")?.execute(params![to_owner,tl,item_id,fo,fl])?;
            if n != 1 { return Err(Error::Conflict("item missing or moved")); }
            tx.prepare_cached("INSERT INTO item_moves VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![operation,item_id,fo,fl,to_owner,tl])?; tx.commit()?; Ok(()) })
    }
    pub fn create_wallet(&self, wallet_id: u64, allow_negative: bool) -> Result<()> {
        let wallet_id = id(wallet_id)?;
        self.call(move |c| {
            c.prepare_cached("INSERT INTO wallets(id,allow_negative) VALUES(?1,?2)")?.execute(params![wallet_id, allow_negative],
            )?;
            Ok(())
        })
    }
    pub fn wallet_balance(&self, wallet_id: u64) -> Result<i64> {
        let wallet_id = id(wallet_id)?;
        self.read(move |c| {
            c.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([wallet_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::NotFound)
        })
    }
    /// Transfers integer minor units; each transfer creates two balanced ledger entries.
    #[cfg(test)]
    pub fn transfer(
        &self,
        operation: String,
        source: u64,
        destination: u64,
        amount: i64,
    ) -> Result<()> {
        nonempty(&operation)?;
        let (source, destination) = (id(source)?, id(destination)?);
        if amount <= 0 || source == destination {
            return Err(Error::Invalid(
                "transfer must be positive and between distinct wallets",
            ));
        }
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let old: Option<(i64, i64, i64)> = tx
                .prepare_cached("SELECT source,destination,amount FROM wallet_transfers WHERE op=?1")?.query_row([&operation],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some(old) = old {
                if old != (source, destination, amount) {
                    return Err(Error::Conflict("operation key reused"));
                }
                return Ok(());
            }
            let (balance, allow_negative): (i64, bool) = tx
                .prepare_cached("SELECT balance,allow_negative FROM wallets WHERE id=?1")?.query_row([source],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(Error::NotFound)?;
            let target: i64 = tx
                .prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([destination],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Error::NotFound)?;
            let new_source = balance
                .checked_sub(amount)
                .ok_or(Error::Invalid("balance overflow"))?;
            let new_target = target
                .checked_add(amount)
                .ok_or(Error::Invalid("balance overflow"))?;
            if !allow_negative && new_source < 0 {
                return Err(Error::Conflict("insufficient funds"));
            }
            tx.prepare_cached("UPDATE wallets SET balance=?1 WHERE id=?2")?.execute(params![new_source, source],
            )?;
            tx.prepare_cached("UPDATE wallets SET balance=?1 WHERE id=?2")?.execute(params![new_target, destination],
            )?;
            tx.prepare_cached("INSERT INTO wallet_transfers VALUES(?1,?2,?3,?4)")?.execute(params![operation, source, destination, amount],
            )?;
            tx.prepare_cached("INSERT INTO wallet_entries VALUES(?1,?2,?3),(?1,?4,?5)")?.execute(params![operation, source, -amount, destination, amount],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
    /// Atomically replaces static records and advances a caller-specified generation. Player tables are untouched.
    pub fn replace_static(
        &self,
        expected: u64,
        generation: u64,
        records: Vec<StaticRecord>,
    ) -> Result<()> {
        let (expected, generation) = (sqlite_integer(expected)?, sqlite_integer(generation)?);
        if generation <= expected {
            return Err(Error::Invalid("generation must increase"));
        }
        for r in &records {
            nonempty(&r.kind)?;
            nonempty(&r.key)?;
        }
        let leases = Arc::clone(&self.shared.static_leases);
        self.call(move |c| {
            if leases.load(Ordering::SeqCst) != 0 {
                return Err(Error::Conflict("static publication is leased"));
            }
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: i64 = tx.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
                |r| r.get(0),
            )?;
            if current != expected {
                return Err(Error::Conflict("static generation changed"));
            }
            static_import::clear_published_tables(&tx)?;
            tx.prepare_cached("DELETE FROM static_records")?.execute([])?;
            {
                let mut stmt = tx.prepare_cached("INSERT INTO static_records VALUES(?1,?2,?3)")?;
                for r in records {
                    stmt.execute(params![r.kind, r.key, r.payload])?;
                }
            }
            tx.prepare_cached("UPDATE static_generation SET generation=?1 WHERE singleton=1")?.execute([generation],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn static_generation(&self) -> Result<u64> {
        self.call(|c| {
            Ok(c.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
                |r| r.get::<_, i64>(0),
            )? as u64)
        })
    }
    pub fn static_record(&self, kind: String, key: String) -> Result<Option<Vec<u8>>> {
        self.call(move |c| {
            Ok(c.prepare_cached("SELECT payload FROM static_records WHERE kind=?1 AND record_key=?2")?.query_row(params![kind, key],
                |r| r.get(0),
            )
            .optional()?)
        })
    }
    /// Create and verify a consistent backup, failing if the destination already exists.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref().to_path_buf();
        self.call(move |c| {
            reserve_backup(&destination)?;
            c.backup(
                MAIN_DB,
                &destination,
                None::<fn(rusqlite::backup::Progress)>,
            )?;
            let copy = Connection::open_with_flags(
                &destination,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            check(&copy)
        })
    }
    /// Verifies a backup without modifying it. Restore by opening a verified backup as a new authority file while the server is stopped.
    pub fn check_backup(path: impl AsRef<Path>) -> Result<()> {
        let c = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        check(&c)?;
        let v: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if !(1..=SCHEMA_VERSION).contains(&v) {
            return Err(Error::Integrity(format!("unsupported backup schema {v}")));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub schema_version: i64,
    pub static_generation: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Character {
    pub id: u64,
    pub account_id: u64,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionCharacter {
    pub id: u64,
    pub name: String,
    pub delete_prepare_time: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: u64,
    pub type_id: u64,
    pub owner_id: u64,
    pub location_id: u64,
    pub quantity: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub owner_id: u64,
    pub location_id: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticRecord {
    pub kind: String,
    pub key: String,
    pub payload: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    /// Timing on the real disk, run by hand: the first commit after a quiet moment
    /// must not pay a WAL restart's header sync (it did, about 9 ms, every time the
    /// durability thread had moved the WAL into the database).
    #[test]
    #[ignore = "timing on the real disk; takes about 20 s"]
    fn a_commit_after_a_quiet_moment_never_waits_on_the_disk() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("quiet.sqlite"), 4)?;
        db.call(|c| {
            c.execute_batch("CREATE TABLE quiet(x INTEGER)")?;
            Ok(())
        })?;
        let mut times = Vec::new();
        for round in 0..3_i64 {
            thread::sleep(SYNC_INTERVAL + Duration::from_millis(700));
            let started = std::time::Instant::now();
            db.call(move |c| {
                c.prepare_cached("INSERT INTO quiet VALUES(?1)")?.execute([round])?;
                Ok(())
            })?;
            times.push(started.elapsed());
        }
        db.shutdown()?;
        println!("commits after quiet moments: {times:?}");
        assert!(times.iter().all(|t| *t < Duration::from_millis(3)), "{times:?}");
        Ok(())
    }
    /// Opt-in: a fresh database with the same services must have exactly the working schema.
    /// Set CRUCYSIAN_SCHEMA_COMPARE to the working database (opened read-only).
    #[test]
    #[ignore = "needs CRUCYSIAN_SCHEMA_COMPARE pointing at the working database"]
    fn fresh_schema_matches_working_database() -> Result<()> {
        let working = std::env::var("CRUCYSIAN_SCHEMA_COMPARE")
            .map_err(|_| Error::Invalid("set CRUCYSIAN_SCHEMA_COMPARE"))?;
        let dir = tempdir()?;
        let fresh = dir.path().join("fresh.sqlite");
        Storage::open(&fresh, 2)?.shutdown()?;
        let schema = |path: &Path| -> Result<std::collections::BTreeMap<String, String>> {
            let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut statement = conn.prepare_cached("SELECT type||' '||name, sql FROM sqlite_master WHERE sql IS NOT NULL
                 AND name NOT LIKE 'static\\_%' ESCAPE '\\' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                 AND name NOT LIKE 'protect\\_static\\_%' ESCAPE '\\'")?;
            let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = std::collections::BTreeMap::new();
            for row in rows {
                let (key, sql) = row?;
                out.insert(key, sql.split_whitespace().collect::<String>().replace('"', "").to_lowercase());
            }
            Ok(out)
        };
        let working = schema(Path::new(&working))?;
        // These services install independent schemas when first used. Apply
        // the canonical SQL only to the empty fixture. Keep every table,
        // trigger and index in the comparison, including partial installs.
        {
            let clean = Connection::open(&fresh)?;
            for (table, sql) in [
                ("table market_orders", market_common::SCHEMA_SQL),
                ("table market_seed_state", market_common::crucible::SEED_SCHEMA),
                ("table manufacturing_jobs", include_str!("manufacturing/schema.sql")),
                ("table account_opening_capital", opening_capital::SCHEMA),
            ] {
                if working.contains_key(table) {
                    clean.execute_batch(sql)?;
                }
            }
        }
        let fresh = schema(&fresh)?;
        let mut differences = Vec::new();
        for key in fresh.keys().chain(working.keys()).collect::<std::collections::BTreeSet<_>>() {
            match (fresh.get(key), working.get(key)) {
                (Some(a), Some(b)) if a == b => {}
                (a, b) => differences.push(format!("{key}\n  fresh:   {a:?}\n  working: {b:?}")),
            }
        }
        assert!(differences.is_empty(), "{} differences:\n{}", differences.len(), differences.join("\n"));
        Ok(())
    }
    fn place(owner_id: u64, location_id: u64) -> Place {
        Place {
            owner_id,
            location_id,
        }
    }
    #[test]
    fn committed_state_survives_restart_and_backup_restore() -> Result<()> {
        let keyring = crate::PepperKeyring::generate()?;
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let backup = dir.path().join("backup.sqlite");
        let db = Storage::open(&path, 4)?;
        db.create_account(1, "pilot".into(), "a strong password".into(), &keyring)?;
        assert!(db.verify_password("pilot".into(), "a strong password".into(), &keyring)?);
        assert!(!db.verify_password("pilot".into(), "incorrect".into(), &keyring)?);
        db.create_character(7, 1, "Pilot".into())?;
        db.create_wallet(1, true)?;
        db.create_wallet(2, false)?;
        db.transfer("fund".into(), 1, 2, 125)?;
        db.backup(&backup)?;
        Storage::check_backup(&backup)?;
        drop(db);
        let reopened = Storage::open(&path, 4)?;
        assert_eq!(reopened.wallet_balance(2)?, 125);
        assert_eq!(reopened.characters(1)?[0].id, 7);
        let restored = Storage::open(&backup, 4)?;
        assert_eq!(restored.wallet_balance(2)?, 125);
        assert_eq!(restored.characters(1)?[0].name, "Pilot");
        Ok(())
    }
    #[test]
    fn transfers_are_atomic_and_retry_safe() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("db"), 2)?;
        db.create_wallet(1, true)?;
        db.create_wallet(2, false)?;
        db.create_wallet(3, false)?;
        db.transfer("issue".into(), 1, 2, 50)?;
        db.transfer("pay".into(), 2, 3, 30)?;
        db.transfer("pay".into(), 2, 3, 30)?;
        assert!(matches!(
            db.transfer("pay".into(), 2, 3, 31),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            db.transfer("fail".into(), 2, 3, 21),
            Err(Error::Conflict(_))
        ));
        assert_eq!(db.wallet_balance(2)?, 20);
        assert_eq!(db.wallet_balance(3)?, 30);
        // Force failure after balance updates and confirm the whole transaction rolls back.
        db.call(|c| {
            c.execute_batch("CREATE TRIGGER fail_ledger BEFORE INSERT ON wallet_entries BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
            Ok(())
        })?;
        assert!(db.transfer("rollback".into(), 2, 3, 5).is_err());
        assert_eq!(db.wallet_balance(2)?, 20);
        assert_eq!(db.wallet_balance(3)?, 30);
        db.call(|c| {
            c.execute_batch("DROP TRIGGER fail_ledger")?;
            Ok(())
        })?;
        db.transfer("rollback".into(), 2, 3, 5)?;
        assert_eq!(db.wallet_balance(2)?, 15);
        assert_eq!(db.wallet_balance(3)?, 35);
        db.create_item(Item {
            id: 4,
            type_id: 5,
            owner_id: 2,
            location_id: 8,
            quantity: 3,
        })?;
        db.move_item("move".into(), 4, place(2, 8), place(3, 9))?;
        db.move_item("move".into(), 4, place(2, 8), place(3, 9))?;
        assert!(matches!(
            db.move_item("move".into(), 4, place(2, 8), place(3, 10)),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            db.move_item("stale".into(), 4, place(2, 8), place(3, 10)),
            Err(Error::Conflict(_))
        ));
        assert_eq!(db.item(4)?.unwrap().location_id, 9);
        Ok(())
    }
    #[test]
    fn failed_static_import_rolls_back_without_touching_player_data() -> Result<()> {
        let dir = tempdir()?;
        let db = Storage::open(dir.path().join("db"), 2)?;
        db.create_item(Item {
            id: 1,
            type_id: 9,
            owner_id: 2,
            location_id: 3,
            quantity: 4,
        })?;
        let record = StaticRecord {
            kind: "type".into(),
            key: "9".into(),
            payload: vec![1],
        };
        db.replace_static(0, 1, vec![record.clone()])?;
        assert!(
            db.replace_static(1, 2, vec![record.clone(), record])
                .is_err()
        );
        assert_eq!(db.static_generation()?, 1);
        assert_eq!(db.static_record("type".into(), "9".into())?, Some(vec![1]));
        assert_eq!(db.item(1)?.unwrap().quantity, 4);
        Ok(())
    }
    #[test]
    fn authority_lock_positive_ids_and_shutdown() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = Storage::open(&path, 2)?;
        let clone = db.clone();
        let other = Storage::open(dir.path().join("other.sqlite"), 2)?;
        assert!(db.same_authority(&clone));
        assert!(!db.same_authority(&other));
        other.shutdown()?;
        assert!(matches!(Storage::open(&path, 2), Err(Error::Conflict(_))));
        assert!(matches!(db.create_wallet(0, false), Err(Error::Invalid(_))));
        assert!(matches!(
            db.create_wallet(i64::MAX as u64 + 1, false),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            db.create_item(Item {
                id: 1,
                type_id: 0,
                owner_id: 1,
                location_id: 1,
                quantity: 1
            }),
            Err(Error::Invalid(_))
        ));
        db.create_wallet(1, true)?;
        db.create_wallet(2, false)?;
        db.transfer("initial".into(), 1, 2, 12)?;
        assert_eq!(db.status()?.schema_version, SCHEMA_VERSION);
        db.flush()?;
        db.shutdown()?;
        assert!(matches!(
            clone.create_wallet(3, false),
            Err(Error::WorkerStopped)
        ));
        clone.shutdown()?;
        let reopened = Storage::open(&path, 2)?;
        assert_eq!(reopened.wallet_balance(2)?, 12);
        reopened.shutdown()?;
        Ok(())
    }
    #[test]
    fn shutdown_drains_jobs_already_accepted() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("queue.sqlite");
        let db = Storage::open(&path, 2)?;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_db = db.clone();
        let first = thread::spawn(move || {
            worker_db.call(move |c| {
                started_tx.send(()).map_err(|_| Error::WorkerStopped)?;
                release_rx.recv().map_err(|_| Error::WorkerStopped)?;
                c.prepare_cached("INSERT INTO wallets(id,allow_negative) VALUES(11,0)")?.execute([])?;
                Ok(())
            })
        });
        started_rx.recv().map_err(|_| Error::WorkerStopped)?;
        {
            let state = db
                .shared
                .lifecycle
                .lock()
                .map_err(|_| Error::WorkerStopped)?;
            state
                .sender
                .as_ref()
                .ok_or(Error::WorkerStopped)?
                .send(Box::new(|c| {
                    c.execute("INSERT INTO wallets(id,allow_negative) VALUES(12,0)", [])
                        .unwrap();
                }))
                .map_err(|_| Error::WorkerStopped)?;
        }
        let shutdown_db = db.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let shutdown = thread::spawn(move || {
            let result = shutdown_db.shutdown();
            let _ = done_tx.send(());
            result
        });
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release_tx.send(()).map_err(|_| Error::WorkerStopped)?;
        first.join().map_err(|_| Error::WorkerStopped)??;
        shutdown.join().map_err(|_| Error::WorkerStopped)??;
        let reopened = Storage::open(&path, 2)?;
        assert_eq!(reopened.wallet_balance(11)?, 0);
        assert_eq!(reopened.wallet_balance(12)?, 0);
        reopened.shutdown()?;
        Ok(())
    }
}
