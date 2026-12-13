//! Local LogServer and LogLite collection, with a shared bounded live output.
mod hybrid;
mod loglite;
mod shared;
use serde_json::{Value, json};
use shared::{Device, Frame};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const LOG_FILES: usize = 4;
const RELIABLE_WAIT: Duration = Duration::from_secs(2);

/// Same-volume rename with no replacement. A failed archive never truncates
/// the existing slot. The filesystem operation cannot atomically defend
/// against a hostile same-user process changing ancestor paths.
fn archive_existing(dir: &Path, slot: usize, session: &str, generation: u64) -> io::Result<()> {
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
    let source = dir.join(format!("clientlogs-{slot}.ndjson"));
    let metadata = match fs::symlink_metadata(&source) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !metadata.is_file()
        || metadata.file_attributes() & 0x400 != 0
        || metadata.len() > MAX_LOG_BYTES
    {
        return Err(io::Error::other("invalid existing log segment"));
    }
    let history = dir.join("history");
    match fs::create_dir(&history) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let history_meta = fs::symlink_metadata(&history)?;
    if !history_meta.is_dir() || history_meta.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other("invalid history directory"));
    }
    let destination = history.join(format!(
        "clientlogs-archive-{session}-{generation}-slot-{slot}.ndjson"
    ));
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(existing: *const u16, new_name: *const u16) -> i32;
    }
    // SAFETY: both buffers are NUL-terminated and remain valid for this call;
    // MoveFileW refuses an existing destination and stays on the same volume.
    if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
struct Target(windows_sys::Win32::Foundation::HANDLE);
impl Target {
    fn open(pid: u32) -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
    fn exited(&self) -> io::Result<bool> {
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        match unsafe { WaitForSingleObject(self.0, 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
impl Drop for Target {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}
#[derive(Default)]
struct Stats {
    clients: AtomicU64,
    legacy_clients: AtomicU64,
    records: AtomicU64,
    dropped: AtomicU64,
    file_dropped: AtomicU64,
    live_dropped: AtomicU64,
    live_pending: AtomicU64,
    filtered: AtomicU64,
    malformed: AtomicU64,
    file_error: AtomicBool,
    live_error: AtomicBool,
    file_generation: AtomicU64,
    file_slot: AtomicU64,
}
enum Records {
    Legacy(Vec<Frame>),
    LogLite(Vec<loglite::Frame>),
}
impl Records {
    fn len(&self) -> usize {
        match self {
            Self::Legacy(frames) => frames.len(),
            Self::LogLite(frames) => frames.len(),
        }
    }
}
enum Batch {
    Frames(Records, String, u64),
    Status(&'static str, Option<String>),
    #[cfg(feature = "fixture")]
    FailFormatter,
}
struct Output {
    lines: Vec<Vec<u8>>,
    records: u64,
    terminal: Option<(&'static str, Option<String>)>,
}

fn field(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|x| *x == 0).unwrap_or(bytes.len())]
}
fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(H[(b >> 4) as usize] as char);
        out.push(H[(b & 15) as usize] as char);
    }
    out
}
fn text(bytes: &[u8]) -> (String, Option<String>) {
    let bytes = field(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_owned(), None),
        Err(_) => (
            String::from_utf8_lossy(bytes).into_owned(),
            Some(hex(bytes)),
        ),
    }
}
fn number(b: &[u8]) -> u32 {
    u32::from_le_bytes(b.try_into().unwrap())
}
// Mask common labeled secrets while retaining the surrounding diagnostic text.
// This deliberately does not claim to identify every possible secret format.
fn redact(mut input: String) -> (String, bool) {
    let mut changed = false;
    for label in ["password", "passwd", "authorization", "token", "secret"] {
        let mut start = 0;
        while start < input.len() {
            let folded = input.to_ascii_lowercase();
            let Some(found) = folded[start..].find(label) else {
                break;
            };
            let end = start + found + label.len();
            let suffix = &input[end..];
            let skip = suffix
                .bytes()
                .take_while(|b| matches!(b, b' ' | b'\t' | b'\"' | b'\'' | b':' | b'='))
                .count();
            if skip == 0 || !suffix[..skip].bytes().any(|b| b == b':' || b == b'=') {
                start = end;
                continue;
            }
            let value_start = end + skip;
            let quote = suffix.as_bytes()[..skip]
                .last()
                .copied()
                .filter(|b| matches!(b, b'\"' | b'\''));
            let length = input[value_start..]
                .bytes()
                .take_while(|b| {
                    if let Some(quote) = quote {
                        *b != quote && !matches!(b, b'\r' | b'\n')
                    } else if label == "authorization" {
                        !matches!(b, b'\r' | b'\n' | b',' | b'\"' | b'\'')
                    } else {
                        !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'\"' | b'\'')
                    }
                })
                .count();
            if length == 0 {
                start = value_start;
                continue;
            }
            let value_end = value_start + length;
            // Byte boundaries are safe because ASCII delimiters cannot occur in
            // UTF-8 continuation bytes; replace the entire original token.
            input.replace_range(value_start..value_end, "[redacted]");
            changed = true;
            start = value_start + "[redacted]".len();
        }
    }
    (input, changed)
}
fn timestamp() -> String {
    use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetSystemTime};
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        GetSystemTime(&mut t);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}
fn serialize_frame(frame: Frame, seq: u64, received: &str, session: &str) -> Value {
    let r = &frame.bytes;
    let kind = number(&r[16..20]);
    let pid = frame.pid();
    let channel = frame.channel.map(|c| {
        let a = text(&c[..33]);
        let b = text(&c[33..]);
        (format!("{}/{}", a.0, b.0), a.1, b.1)
    });
    let mut v = json!({"v":1,"type":"record","session_id":session,"seq":seq,"received_utc":received,"pid":pid,"kind":kind,
        "native_counter_ticks":u64::from_le_bytes(r[8..16].try_into().unwrap()),
        "level":if kind==2 {Some(number(&r[24..28]))} else {None},"channel":channel.as_ref().map(|c| &c.0),"message":Value::Null});
    if let Some((_, a, b)) = channel
        && (a.is_some() || b.is_some())
    {
        v["channel_raw_hex"] = json!([a, b]);
    }
    if kind == 2 {
        let (message, raw) = text(&r[28..284]);
        let (message, masked) = redact(message);
        v["message"] = json!(message);
        if let Some(raw) = raw
            && !masked
        {
            v["message_raw_hex"] = json!(raw);
        }
        if masked {
            v["redacted"] = json!(true);
        }
    }
    v
}
fn serialize_loglite_frame(
    frame: loglite::Frame,
    seq: u64,
    received: &str,
    session: &str,
) -> Value {
    let level = match frame.severity {
        0 => Some(1),
        1 => Some(32),
        2 => Some(2),
        3 => Some(4),
        _ => None,
    };
    let (module, _) = text(&frame.module);
    let (channel, _) = text(&frame.channel);
    let channel = if module.is_empty() || channel.is_empty() {
        module + &channel
    } else {
        format!("{module}/{channel}")
    };
    let (message, raw) = text(&frame.message);
    let (mut message, masked) = redact(message);
    if frame.truncated {
        message.push_str("\n[LogLite event exceeds the capture limit]");
    }
    let mut v = json!({"v":1,"type":"record","session_id":session,"seq":seq,"received_utc":received,"pid":frame.pid,
        "kind":2,"source":"loglite","connection_id":frame.connection,"native_unix_ms":frame.unix_ms,
        "native_severity":frame.severity,"level":level,"channel":channel,"message":message});
    if let Some(raw) = raw
        && !masked
    {
        v["message_raw_hex"] = json!(raw);
    }
    if masked {
        v["redacted"] = json!(true);
    }
    if frame.truncated {
        v["message_truncated"] = json!(true);
    }
    v
}
fn status(state: &str, message: Option<String>, s: &Stats, session: &str) -> Value {
    json!({"v":1,"type":"status","session_id":session,"state":state,"clients":s.clients.load(Ordering::Relaxed),"legacy_clients":s.legacy_clients.load(Ordering::Relaxed),"records":s.records.load(Ordering::Relaxed),"dropped":s.dropped.load(Ordering::Relaxed),"file_dropped":s.file_dropped.load(Ordering::Relaxed),"live_dropped":s.live_dropped.load(Ordering::Relaxed),"live_pending":s.live_pending.load(Ordering::Relaxed),"file_error":s.file_error.load(Ordering::Relaxed),"live_error":s.live_error.load(Ordering::Relaxed),"file_generation":s.file_generation.load(Ordering::Relaxed),"file_slot":s.file_slot.load(Ordering::Relaxed),"filtered":s.filtered.load(Ordering::Relaxed),"malformed":s.malformed.load(Ordering::Relaxed),"message":message})
}
struct Rolling {
    dir: PathBuf,
    slot: usize,
    len: u64,
    file: BufWriter<File>,
    stats: Arc<Stats>,
    session: String,
}
impl Rolling {
    fn open(dir: PathBuf, stats: Arc<Stats>, session: &str) -> io::Result<Self> {
        Self::open_at(dir, stats, session, 0)
    }
    fn open_at(dir: PathBuf, stats: Arc<Stats>, session: &str, slot: usize) -> io::Result<Self> {
        if slot >= LOG_FILES {
            return Err(io::Error::other("invalid log slot"));
        }
        for slot in 0..LOG_FILES {
            let candidate = dir.join(format!("clientlogs-{slot}.ndjson"));
            match fs::symlink_metadata(candidate) {
                Ok(metadata) if !metadata.is_file() || metadata.len() > MAX_LOG_BYTES => {
                    return Err(io::Error::other("invalid or oversized existing log file"));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let path = dir.join(format!("clientlogs-{slot}.ndjson"));
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            dir,
            slot,
            len,
            file: BufWriter::new(file),
            stats,
            session: session.to_owned(),
        })
    }
    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        if self.len.saturating_add(line.len() as u64 + 1) > MAX_LOG_BYTES {
            self.file.flush()?;
            let next_slot = (self.slot + 1) % LOG_FILES;
            let generation = self
                .stats
                .file_generation
                .load(Ordering::Relaxed)
                .checked_add(1)
                .ok_or_else(|| io::Error::other("log generation exhausted"))?;
            archive_existing(&self.dir, next_slot, &self.session, generation)?;
            self.slot = next_slot;
            self.file = BufWriter::new(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(self.dir.join(format!("clientlogs-{}.ndjson", self.slot)))?,
            );
            self.len = 0;
            self.stats
                .file_slot
                .store(self.slot as u64, Ordering::Relaxed);
            self.stats
                .file_generation
                .store(generation, Ordering::Relaxed);
            let marker = serde_json::to_vec(&status("rotated", None, &self.stats, &self.session))?;
            if marker.len() as u64 + line.len() as u64 + 2 > MAX_LOG_BYTES {
                return Err(io::Error::other("log line exceeds rotation budget"));
            }
            self.file.write_all(&marker)?;
            self.file.write_all(b"\n")?;
            self.len = marker.len() as u64 + 1;
        }
        self.file.write_all(line)?;
        self.file.write_all(b"\n")?;
        self.len += line.len() as u64 + 1;
        Ok(())
    }
}
fn send(tx: &SyncSender<Batch>, batch: Batch, stats: &Stats) {
    match tx.try_send(batch) {
        Ok(()) => {}
        Err(TrySendError::Full(Batch::Frames(f, _, _)))
        | Err(TrySendError::Disconnected(Batch::Frames(f, _, _))) => {
            stats.dropped.fetch_add(f.len() as u64, Ordering::Relaxed);
        }
        Err(_) => {}
    }
}
fn send_bounded<T>(tx: &SyncSender<T>, mut value: T, timeout: Duration) -> Result<(), T> {
    let deadline = Instant::now() + timeout;
    loop {
        match tx.try_send(value) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(value)) => return Err(value),
            Err(TrySendError::Full(returned)) => value = returned,
        }
        if Instant::now() >= deadline {
            return Err(value);
        }
        thread::sleep(Duration::from_millis(1));
    }
}
fn send_policy(tx: &SyncSender<Batch>, batch: Batch, stats: &Stats, reliable: bool) {
    if !reliable {
        send(tx, batch, stats);
        return;
    }
    // Never wait for downstream I/O on the native mapping drain thread.
    // Once saturated, account for every rejected frame and keep draining so
    // the producer is not held behind a stalled viewer.
    if let Err(error) = tx.try_send(batch) {
        let batch = match error {
            TrySendError::Full(batch) | TrySendError::Disconnected(batch) => batch,
        };
        if let Batch::Frames(frames, _, _) = batch {
            stats
                .dropped
                .fetch_add(frames.len() as u64, Ordering::Relaxed);
        }
        stats.live_error.store(true, Ordering::Release);
    }
}
fn send_frames(tx: &SyncSender<Batch>, frames: Records, stats: &Stats, reliable: bool) {
    let first = stats
        .records
        .fetch_add(frames.len() as u64, Ordering::Relaxed)
        + 1;
    send_policy(
        tx,
        Batch::Frames(frames, timestamp(), first),
        stats,
        reliable,
    );
}

fn serialize_records<T>(
    frames: Vec<T>,
    first: u64,
    received: &str,
    session: &str,
    serialize: impl Fn(T, u64, &str, &str) -> Value,
) -> io::Result<Vec<Vec<u8>>> {
    frames
        .into_iter()
        .enumerate()
        .map(|(index, frame)| {
            let sequence = first
                .checked_add(index as u64)
                .ok_or_else(|| io::Error::other("sequence overflow"))?;
            Ok(serde_json::to_vec(&serialize(
                frame, sequence, received, session,
            ))?)
        })
        .collect()
}
fn fanout(tx: &SyncSender<Arc<Output>>, output: &Arc<Output>, drops: &AtomicU64) {
    if tx.try_send(Arc::clone(output)).is_err() {
        drops.fetch_add(output.records, Ordering::Relaxed);
    }
}
fn fanout_live(tx: &SyncSender<Arc<Output>>, output: &Arc<Output>, stats: &Stats) {
    stats
        .live_pending
        .fetch_add(output.records, Ordering::Relaxed);
    if tx.try_send(Arc::clone(output)).is_err() {
        stats
            .live_pending
            .fetch_sub(output.records, Ordering::Relaxed);
        stats
            .live_dropped
            .fetch_add(output.records, Ordering::Relaxed);
    }
}
fn fanout_reliable(
    tx: &SyncSender<Arc<Output>>,
    output: &Arc<Output>,
    drops: &AtomicU64,
    error: &AtomicBool,
) {
    if error.load(Ordering::Acquire) || send_bounded(tx, Arc::clone(output), RELIABLE_WAIT).is_err()
    {
        drops.fetch_add(output.records, Ordering::Relaxed);
        error.store(true, Ordering::Release);
    }
}
fn fanout_live_reliable(tx: &SyncSender<Arc<Output>>, output: &Arc<Output>, stats: &Stats) {
    stats
        .live_pending
        .fetch_add(output.records, Ordering::Relaxed);
    if stats.live_error.load(Ordering::Acquire)
        || send_bounded(tx, Arc::clone(output), RELIABLE_WAIT).is_err()
    {
        stats
            .live_pending
            .fetch_sub(output.records, Ordering::Relaxed);
        stats
            .live_dropped
            .fetch_add(output.records, Ordering::Relaxed);
        stats.live_error.store(true, Ordering::Release);
    }
}
fn write_live<W: Write>(
    mut out: W,
    rx: mpsc::Receiver<Arc<Output>>,
    stats: &Stats,
    session: &str,
    ack: &SyncSender<()>,
) {
    let mut failed = false;
    while let Ok(output) = rx.recv() {
        if !failed {
            let result = (|| -> io::Result<()> {
                if let Some((state, message)) = &output.terminal {
                    let line = serde_json::to_vec(&status(state, message.clone(), stats, session))?;
                    out.write_all(&line)?;
                    out.write_all(b"\n")?;
                } else {
                    for line in &output.lines {
                        out.write_all(line)?;
                        out.write_all(b"\n")?;
                    }
                }
                out.flush()
            })();
            if result.is_err() {
                failed = true;
                stats.live_error.store(true, Ordering::Release);
            } else if output.terminal.is_some() {
                let _ = ack.try_send(());
            }
        }
        if failed {
            stats
                .live_dropped
                .fetch_add(output.records, Ordering::Relaxed);
        }
        stats
            .live_pending
            .fetch_sub(output.records, Ordering::Relaxed);
    }
}
fn send_final(tx: &SyncSender<Batch>, mut batch: Batch) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match tx.try_send(batch) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::other("log writer stopped"));
            }
            Err(TrySendError::Full(value)) => batch = value,
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "log output queue remained full during shutdown",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
fn private_dir(path: &Path) -> io::Result<PathBuf> {
    let root = env::current_dir()?.join("_local").canonicalize()?;
    let path = path.canonicalize()?;
    if !path.starts_with(root) || !path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log directory must already exist within _local",
        ));
    }
    Ok(path)
}
fn running_status(failure: Option<&io::Error>, stopping: bool) -> Batch {
    match failure {
        Some(error) => Batch::Status("degraded", Some(error.to_string())),
        None if stopping => Batch::Status(
            "ready",
            Some("Waiting for the client to exit before stopping logging".into()),
        ),
        None => Batch::Status("ready", None),
    }
}

fn run(session: &str, terminal_queued: &mut bool, listen: bool) -> io::Result<()> {
    let mut args = env::args().skip(1);
    let mut pids = Vec::new();
    let mut dir = None;
    let mut reliable_live = false;
    #[allow(unused_mut)]
    let mut device_name = String::from("EVE");
    #[cfg(feature = "fixture")]
    let mut fail_formatter = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pid" => {
                let v = args.next().ok_or_else(|| io::Error::other("missing pid"))?;
                let id = v
                    .parse::<u32>()
                    .map_err(|_| io::Error::other("invalid pid"))?;
                if id == 0 || pids.len() >= 32 {
                    return Err(io::Error::other("invalid pid list"));
                }
                if !pids.contains(&id) {
                    pids.push(id)
                }
            }
            "--log-dir" => {
                dir = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| io::Error::other("missing log directory"))?,
                ))
            }
            "--reliable-live" => {
                if reliable_live {
                    return Err(io::Error::other("duplicate reliable-live option"));
                }
                reliable_live = true;
            }
            #[cfg(feature = "fixture")]
            "--fixture-device" => {
                let name = args
                    .next()
                    .ok_or_else(|| io::Error::other("missing fixture device"))?;
                if !name.starts_with("CrucysianTest") {
                    return Err(io::Error::other(
                        "fixture device must use CrucysianTest prefix",
                    ));
                }
                device_name = name;
            }
            #[cfg(feature = "fixture")]
            "--fixture-fail-formatter" => {
                fail_formatter = true;
            }
            _ => return Err(io::Error::other("unknown argument")),
        }
    }
    if listen && (!pids.is_empty() || dir.is_some()) {
        return Err(io::Error::other(
            "the live listener takes no process list or recording path",
        ));
    }
    if !listen && pids.is_empty() {
        return Err(io::Error::other(
            "at least one authorized --pid is required",
        ));
    }
    // Recording is explicit. A live session must never create or rotate files.
    let dir = dir
        .map(|path| private_dir(&path))
        .transpose()
        .map_err(|e| io::Error::new(e.kind(), format!("private log directory: {e}")))?;
    let targets = pids
        .iter()
        .copied()
        .map(Target::open)
        .collect::<io::Result<Vec<_>>>();
    let targets =
        targets.map_err(|e| io::Error::new(e.kind(), format!("target process monitor: {e}")));
    let targets = targets?;
    let stats = Arc::new(Stats::default());
    let correction_dir = dir.clone();
    let rolling = dir
        .map(|dir| Rolling::open(dir, Arc::clone(&stats), session))
        .transpose()
        .map_err(|e| io::Error::new(e.kind(), format!("private log file: {e}")))?;
    let device = (!listen)
        .then(|| Device::create(&device_name))
        .transpose()
        .map_err(|e| io::Error::new(e.kind(), format!("log mapping and synchronization: {e}")));
    let device = device?;
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_requested = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<Batch>(8);
    let (live_tx, live_rx) = mpsc::sync_channel::<Arc<Output>>(32);
    let (file_tx, file_writer) = if let Some(mut rolling) = rolling {
        let (file_tx, file_rx) = mpsc::sync_channel::<Arc<Output>>(8);
        let file_stats = Arc::clone(&stats);
        let file_session = session.to_owned();
        let file_writer = thread::spawn(move || {
            let mut failed = false;
            while let Ok(output) = file_rx.recv() {
                if !failed {
                    let result = (|| -> io::Result<()> {
                        if let Some((state, message)) = &output.terminal {
                            let line = serde_json::to_vec(&status(
                                state,
                                message.clone(),
                                &file_stats,
                                &file_session,
                            ))?;
                            rolling.write(&line)?;
                        } else {
                            for line in &output.lines {
                                rolling.write(line)?;
                            }
                        }
                        rolling.file.flush()
                    })();
                    if result.is_err() {
                        failed = true;
                        file_stats.file_error.store(true, Ordering::Release);
                    }
                }
                if failed {
                    file_stats
                        .file_dropped
                        .fetch_add(output.records, Ordering::Relaxed);
                }
            }
        });
        (Some(file_tx), Some(file_writer))
    } else {
        (None, None)
    };
    let live_stats = Arc::clone(&stats);
    let live_session = session.to_owned();
    let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
    let live_writer = thread::spawn(move || {
        let stdout = io::stdout();
        write_live(
            BufWriter::new(stdout.lock()),
            live_rx,
            &live_stats,
            &live_session,
            &ack_tx,
        );
    });
    let writer_stats = Arc::clone(&stats);
    let writer_stopped = Arc::clone(&stopped);
    let writer_session = session.to_owned();
    let writer = thread::spawn(move || -> io::Result<()> {
        let result = (|| -> io::Result<()> {
            while let Ok(batch) = rx.recv() {
                let (output, terminal) = match batch {
                    #[cfg(feature = "fixture")]
                    Batch::FailFormatter => {
                        return Err(io::Error::other("synthetic formatter failure"));
                    }
                    Batch::Frames(frames, received, first) => {
                        let count = frames.len() as u64;
                        let lines = match frames {
                            Records::Legacy(frames) => serialize_records(
                                frames,
                                first,
                                &received,
                                &writer_session,
                                serialize_frame,
                            )?,
                            Records::LogLite(frames) => serialize_records(
                                frames,
                                first,
                                &received,
                                &writer_session,
                                serialize_loglite_frame,
                            )?,
                        };
                        (
                            Arc::new(Output {
                                lines,
                                records: count,
                                terminal: None,
                            }),
                            false,
                        )
                    }
                    Batch::Status(state, message) => {
                        let line = serde_json::to_vec(&status(
                            state,
                            message.clone(),
                            &writer_stats,
                            &writer_session,
                        ))?;
                        (
                            Arc::new(Output {
                                lines: vec![line],
                                records: 0,
                                terminal: matches!(state, "stopped" | "error")
                                    .then_some((state, message)),
                            }),
                            matches!(state, "stopped" | "error"),
                        )
                    }
                };
                if terminal {
                    // Finish durable output even if the viewer is stalled.
                    if let Some(file_tx) = &file_tx
                        && send_bounded(file_tx, Arc::clone(&output), RELIABLE_WAIT).is_err()
                    {
                        writer_stats.file_error.store(true, Ordering::Release);
                    }
                    let deadline = Instant::now() + Duration::from_secs(8);
                    loop {
                        match live_tx.try_send(Arc::clone(&output)) {
                            Ok(()) => break,
                            Err(TrySendError::Disconnected(_)) => {
                                writer_stats.live_error.store(true, Ordering::Release);
                                break;
                            }
                            Err(TrySendError::Full(_)) => {}
                        }
                        if Instant::now() >= deadline {
                            writer_stats.live_error.store(true, Ordering::Release);
                            let correction=Arc::new(Output { lines:vec![],records:0,terminal:Some(("stopped",Some("Live output did not drain before shutdown; pending delivery is uncertain".into()))) });
                            if let Some(file_tx) = &file_tx
                                && send_bounded(file_tx, correction, RELIABLE_WAIT).is_err()
                            {
                                writer_stats.file_error.store(true, Ordering::Release);
                            }
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                } else {
                    if reliable_live {
                        if let Some(file_tx) = &file_tx {
                            fanout_reliable(
                                file_tx,
                                &output,
                                &writer_stats.file_dropped,
                                &writer_stats.file_error,
                            );
                        }
                        fanout_live_reliable(&live_tx, &output, &writer_stats);
                    } else {
                        if let Some(file_tx) = &file_tx {
                            fanout(file_tx, &output, &writer_stats.file_dropped);
                        }
                        fanout_live(&live_tx, &output, &writer_stats);
                    }
                }
            }
            Ok(())
        })();
        writer_stopped.store(true, Ordering::Release);
        result
    });
    let stop = Arc::clone(&stop_requested);
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let mut bounded = (&mut input).take(1025);
            match bounded.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > 1024 => break,
                Ok(_)
                    if serde_json::from_slice::<Value>(&line)
                        .ok()
                        .is_some_and(|v| v["v"] == 1 && v["type"] == "stop") =>
                {
                    stop.store(true, Ordering::Release);
                    return;
                }
                _ => {}
            }
        }
        stop.store(true, Ordering::Release);
    });
    let mut failure = None;
    if let Some(device) = device {
        stats.clients.store(targets.len() as u64, Ordering::Relaxed);
        stats
            .legacy_clients
            .store(targets.len() as u64, Ordering::Relaxed);
        send_policy(&tx, Batch::Status("ready", None), &stats, reliable_live);
        #[cfg(feature = "fixture")]
        if fail_formatter {
            send_policy(&tx, Batch::FailFormatter, &stats, reliable_live);
        }
        let mut last = Instant::now();
        let mut warned = false;
        let mut reported_degraded = false;
        loop {
            let mut live = 0;
            for target in &targets {
                match target.exited() {
                    Ok(exited) => live += u64::from(!exited),
                    Err(e) => {
                        live += 1;
                        if failure.is_none() {
                            failure = Some(e);
                        }
                    }
                }
            }
            stats.clients.store(live, Ordering::Relaxed);
            stats.legacy_clients.store(live, Ordering::Relaxed);
            if live == 0 {
                break;
            }
            if (stopped.load(Ordering::Acquire) || writer.is_finished()) && failure.is_none() {
                failure = Some(io::Error::other(
                    "formatter stopped; draining and discarding until targets exit",
                ));
            }
            if stats.file_error.load(Ordering::Acquire) && failure.is_none() {
                failure = Some(io::Error::other(
                    "private log output failed; continuing to drain",
                ));
            }
            if reliable_live && stats.live_error.load(Ordering::Acquire) && failure.is_none() {
                failure = Some(io::Error::other(
                    "live log delivery failed or exceeded its bounded capacity",
                ));
            }
            if let Some(error) = failure.as_ref()
                && !reported_degraded
            {
                send_policy(
                    &tx,
                    Batch::Status("degraded", Some(error.to_string())),
                    &stats,
                    reliable_live,
                );
                reported_degraded = true;
            }
            if stop_requested.load(Ordering::Acquire) && !warned {
                send_policy(
                    &tx,
                    running_status(failure.as_ref(), true),
                    &stats,
                    reliable_live,
                );
                warned = true;
            }
            if let Err(e) = device.wait(100) {
                if failure.is_none() {
                    failure = Some(e);
                }
                thread::sleep(Duration::from_millis(100));
            }
            match device.drain(&pids) {
                Ok((frames, filtered, unknown)) => {
                    stats.filtered.fetch_add(filtered, Ordering::Relaxed);
                    stats.malformed.fetch_add(unknown, Ordering::Relaxed);
                    if !frames.is_empty() {
                        send_frames(&tx, Records::Legacy(frames), &stats, reliable_live)
                    }
                }
                Err(e) => {
                    if failure.is_none() {
                        failure = Some(e);
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            if last.elapsed() >= Duration::from_secs(1) {
                send_policy(
                    &tx,
                    running_status(failure.as_ref(), false),
                    &stats,
                    reliable_live,
                );
                last = Instant::now();
            }
        }
        if let Ok((frames, filtered, unknown)) = device.drain(&pids) {
            stats.filtered.fetch_add(filtered, Ordering::Relaxed);
            stats.malformed.fetch_add(unknown, Ordering::Relaxed);
            if !frames.is_empty() {
                send_frames(&tx, Records::Legacy(frames), &stats, reliable_live)
            }
        }
    } else {
        failure = hybrid::run(&device_name, &tx, &stats, &stop_requested, &stopped).err();
    }
    let terminal = if let Some(ref e) = failure {
        Batch::Status("error", Some(e.to_string()))
    } else {
        Batch::Status("stopped", None)
    };
    if send_final(&tx, terminal).is_err() {
        std::process::exit(1);
    }
    *terminal_queued = true;
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !writer.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if !writer.is_finished() {
        std::process::exit(1);
    }
    writer
        .join()
        .map_err(|_| io::Error::other("log writer failed"))??;
    if let Some(file_writer) = file_writer {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !file_writer.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if !file_writer.is_finished() {
            std::process::exit(1);
        }
        file_writer
            .join()
            .map_err(|_| io::Error::other("file writer failed"))?;
    }
    // Give a responsive viewer its final status without waiting indefinitely.
    let live_deadline = Instant::now() + Duration::from_secs(8);
    while !live_writer.is_finished() && Instant::now() < live_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if live_writer.is_finished() {
        let _ = live_writer.join();
    }
    if ack_rx.try_recv().is_err() {
        stats.live_error.store(true, Ordering::Release);
        let slot = stats.file_slot.load(Ordering::Relaxed) as usize;
        // In file capture mode the live pipe is best effort. Require a flushed
        // uncertainty marker before accepting the capture. --reliable-live still
        // fails on any live_error below, as does a missing sole output here.
        let dir = correction_dir
            .ok_or_else(|| io::Error::other("live terminal output was not acknowledged"))?;
        let mut file = Rolling::open_at(dir, Arc::clone(&stats), session, slot)?;
        let line = serde_json::to_vec(&status(
            "stopped",
            Some("Live terminal output was not acknowledged; delivery is uncertain".into()),
            &stats,
            session,
        ))?;
        file.write(&line)?;
        file.file.flush()?;
    }
    if stats.file_error.load(Ordering::Acquire) {
        return Err(io::Error::other("private log file output failed"));
    }
    if reliable_live && stats.live_error.load(Ordering::Acquire) {
        return Err(io::Error::other(
            "live log delivery failed or exceeded its bounded capacity",
        ));
    }
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(())
}
pub fn run_cli(listen: bool) {
    let session = format!(
        "{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let mut terminal_queued = false;
    if let Err(e) = run(&session, &mut terminal_queued, listen) {
        if terminal_queued {
            std::process::exit(1);
        }
        let status = json!({"v":1,"type":"status","session_id":session,"state":"error","records":0,"dropped":0,"filtered":0,"malformed":0,"message":e.to_string()});
        // A connected but stalled pipe must not trap process shutdown.
        thread::spawn(move || {
            println!("{status}");
        });
        thread::sleep(Duration::from_millis(20));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn degraded_status_stays_degraded_during_heartbeat_and_stop() {
        let error = io::Error::other("capture failed");
        for stopping in [false, true] {
            assert!(matches!(
                running_status(Some(&error), stopping),
                Batch::Status("degraded", Some(_))
            ));
        }
        assert!(matches!(
            running_status(None, false),
            Batch::Status("ready", None)
        ));
    }
    #[test]
    fn message_offsets_and_redaction_preserve_diagnostics() {
        let mut bytes = [0; shared::RECORD_BYTES];
        bytes[16..20].copy_from_slice(&2u32.to_le_bytes());
        bytes[8..16].copy_from_slice(&123456789u64.to_le_bytes());
        bytes[24..28].copy_from_slice(&4u32.to_le_bytes());
        bytes[0x11c..0x120].copy_from_slice(&123u32.to_le_bytes());
        let message = b"login password=hunter2 failed";
        bytes[28..28 + message.len()].copy_from_slice(message);
        let record = serialize_frame(
            Frame {
                bytes,
                channel: None,
            },
            7,
            "2026-11-01T00:00:00.000Z",
            "fixture-session",
        );
        assert_eq!(record["pid"], 123);
        assert_eq!(record["native_counter_ticks"], 123456789u64);
        assert_eq!(record["level"], 4);
        assert_eq!(record["message"], "login password=[redacted] failed");
        assert_eq!(record["redacted"], true);
        assert!(record.get("message_raw_hex").is_none());
        assert_eq!(
            redact("password='two words' failed".into()).0,
            "password='[redacted]' failed"
        );
        assert_eq!(
            redact("Authorization: Bearer secret-value".into()).0,
            "Authorization: [redacted]"
        );
    }
    #[test]
    fn full_live_subscriber_does_not_block_file_and_counts_drops() {
        let (file_tx, file_rx) = mpsc::sync_channel(2);
        let (live_tx, _live_rx) = mpsc::sync_channel(1);
        let stats = Stats::default();
        for seq in [1, 2] {
            let output = Arc::new(Output {
                lines: vec![format!("{{\"seq\":{seq}}}").into_bytes()],
                records: 1,
                terminal: None,
            });
            fanout(&file_tx, &output, &stats.file_dropped);
            fanout(&live_tx, &output, &stats.live_dropped);
        }
        assert_eq!(file_rx.try_recv().unwrap().lines[0], b"{\"seq\":1}");
        assert_eq!(file_rx.try_recv().unwrap().lines[0], b"{\"seq\":2}");
        assert_eq!(stats.file_dropped.load(Ordering::Relaxed), 0);
        assert_eq!(stats.live_dropped.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn upstream_queue_loss_is_counted_and_leaves_sequence_gap() {
        let (tx, rx) = mpsc::sync_channel(1);
        let stats = Stats::default();
        let frame = || Frame {
            bytes: [0; shared::RECORD_BYTES],
            channel: None,
        };
        send_frames(&tx, Records::Legacy(vec![frame()]), &stats, false);
        send_frames(&tx, Records::Legacy(vec![frame()]), &stats, false);
        assert!(matches!(rx.try_recv(), Ok(Batch::Frames(_, _, 1))));
        send_frames(&tx, Records::Legacy(vec![frame()]), &stats, false);
        assert!(matches!(rx.try_recv(), Ok(Batch::Frames(_, _, 3))));
        assert_eq!(stats.records.load(Ordering::Relaxed), 3);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn rotation_writes_a_session_scoped_marker_before_next_record() -> io::Result<()> {
        let dir = PathBuf::from(format!(
            "../../_local/clientlogs-rotation-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        let stats = Arc::new(Stats::default());
        let mut rolling = Rolling::open(dir.clone(), Arc::clone(&stats), "test-session")?;
        rolling.len = MAX_LOG_BYTES;
        rolling.write(br#"{"type":"record","seq":1}"#)?;
        rolling.file.flush()?;
        let text = fs::read_to_string(dir.join("clientlogs-1.ndjson"))?;
        let mut lines = text.lines();
        let marker: Value = serde_json::from_str(lines.next().unwrap())?;
        assert_eq!(marker["state"], "rotated");
        assert_eq!(marker["session_id"], "test-session");
        assert_eq!(marker["file_generation"], 1);
        assert_eq!(marker["file_slot"], 1);
        assert_eq!(lines.next(), Some("{\"type\":\"record\",\"seq\":1}"));
        Ok(())
    }
    #[test]
    fn rotation_preserves_reused_slot_and_never_overwrites_history() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "crucysian-archive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let stats = Arc::new(Stats::default());
        let mut rolling = Rolling::open(dir.clone(), stats, "archive-test")?;
        rolling.write(br#"{"type":"record","seq":1}"#)?;
        for seq in 2..=5 {
            rolling.len = MAX_LOG_BYTES;
            rolling.write(format!(r#"{{"type":"record","seq":{seq}}}"#).as_bytes())?;
        }
        let archive = dir.join("history/clientlogs-archive-archive-test-4-slot-0.ndjson");
        assert_eq!(
            fs::read_to_string(&archive)?,
            "{\"type\":\"record\",\"seq\":1}\n"
        );
        let conflict = dir.join("history/clientlogs-archive-archive-test-5-slot-1.ndjson");
        fs::write(&conflict, b"existing")?;
        rolling.len = MAX_LOG_BYTES;
        assert!(rolling.write(br#"{"type":"record","seq":6}"#).is_err());
        assert_eq!(fs::read(&conflict)?, b"existing");
        assert!(dir.join("clientlogs-1.ndjson").exists());
        drop(rolling);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn reliable_queue_waits_for_capacity_and_reports_timeout() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(1).unwrap();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            assert_eq!(rx.recv().unwrap(), 1);
            assert_eq!(rx.recv().unwrap(), 2);
        });
        assert!(send_bounded(&tx, 2, Duration::from_secs(1)).is_ok());
        worker.join().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        tx.send(1).unwrap();
        assert_eq!(send_bounded(&tx, 2, Duration::from_millis(10)), Err(2));
    }
    #[test]
    fn terminal_ack_requires_successful_stdout_write_and_flush() {
        struct Stalled {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            first: bool,
        }
        impl Write for Stalled {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.first {
                    self.first = false;
                    self.started.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::sync_channel(2);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let stats = Arc::new(Stats::default());
        let worker_stats = Arc::clone(&stats);
        let worker = thread::spawn(move || {
            write_live(
                Stalled {
                    started: started_tx,
                    release: release_rx,
                    first: true,
                },
                rx,
                &worker_stats,
                "session",
                &ack_tx,
            )
        });
        assert!(
            tx.send(Arc::new(Output {
                lines: vec![],
                records: 0,
                terminal: Some(("stopped", None))
            }))
            .is_ok()
        );
        started_rx.recv().unwrap();
        assert!(matches!(ack_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release_tx.send(()).unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(tx);
        worker.join().unwrap();
    }
}
