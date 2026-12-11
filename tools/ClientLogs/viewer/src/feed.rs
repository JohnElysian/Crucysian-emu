//! Live client records. If the original Client Logs is open, its current-user
//! inspection pipe is mirrored (read-only, as `ReadLive.ps1` does). Otherwise
//! this window runs the same Rust listener itself and reads its NDJSON feed,
//! exactly as the original viewer does. Nothing is written to disk.
use serde_json::Value;
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

pub const FEED_PIPE_PREFIX: &str = "CrucysianLogsFeed-";
/// The Rust listener the viewer runs, relative to the Emulator root: built from
/// source, or ready-made in bin (a copy from the public repo ships it there).
pub const LISTENER_BUILT: &str = "tools/ClientLogs/target/release/ClientLogsListener.exe";
pub const LISTENER_READY: &str = "bin/ClientLogsListener.exe";
/// The logger answers at most 1,024 records (and 1 MiB) per request.
pub const RECORDS_PER_REQUEST: u32 = 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BUSY_RETRY: Duration = Duration::from_millis(25);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(4);
/// Start-up probe: covers the logger's ~100 ms pipe re-creation gap.
const PROBE_MISSES: u32 = 8;
/// About two seconds of consecutive failures before a mirror counts as gone.
const OFFLINE_AFTER_MISSES: u32 = 80;
const LISTENER_BATCH: usize = 512;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Level {
    Error,
    Warning,
    Info,
    Notice,
    Other,
}

impl Level {
    pub const ALL: [Level; 5] = [Level::Error, Level::Warning, Level::Info, Level::Notice, Level::Other];

    /// Same mapping as the native feed: 1 Info, 2 Warning, 4 Error, 32 Notice.
    pub fn from_code(code: Option<u64>) -> Self {
        match code {
            Some(1) => Level::Info,
            Some(2) => Level::Warning,
            Some(4) => Level::Error,
            Some(32) => Level::Notice,
            _ => Level::Other,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "Error",
            Level::Warning => "Warning",
            Level::Info => "Info",
            Level::Notice => "Notice",
            Level::Other => "Other",
        }
    }
    pub fn plural(self) -> &'static str {
        match self {
            Level::Error => "Errors",
            Level::Warning => "Warnings",
            Level::Info => "Info",
            Level::Notice => "Notices",
            Level::Other => "Other",
        }
    }
    pub fn index(self) -> usize {
        self as usize
    }
}

pub struct Record {
    pub seq: u64,
    pub pid: u32,
    pub kind: u32,
    pub level: Level,
    pub level_code: Option<u64>,
    pub unix_ms: i64,
    pub received: String,
    pub channel: String,
    pub message: String,
    pub raw_hex: String,
    pub line: String,
}

fn text(fields: &Value, key: &str) -> String {
    fields.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

/// Decodes one feed line; `None` for status/framing lines or invalid records.
pub fn parse_record(line: &str) -> Option<Record> {
    let fields: Value = serde_json::from_str(line).ok()?;
    if fields.get("v")?.as_u64()? != 1 || fields.get("type")?.as_str()? != "record" {
        return None;
    }
    let seq = fields.get("seq")?.as_u64()?;
    let pid = u32::try_from(fields.get("pid")?.as_u64()?).ok()?;
    let kind = fields.get("kind").and_then(Value::as_u64).unwrap_or(0) as u32;
    if seq == 0 || pid == 0 {
        return None;
    }
    let level_code = fields.get("level").and_then(Value::as_u64);
    let received = text(&fields, "received_utc");
    let mut raw_hex = text(&fields, "message_raw_hex");
    if raw_hex.is_empty() {
        raw_hex = text(&fields, "raw_hex");
    }
    let mut channel = text(&fields, "channel");
    if channel.is_empty() {
        channel = "\u{2014}".into();
    }
    let mut message = text(&fields, "message");
    if message.is_empty() {
        message = if raw_hex.is_empty() { format!("Event {kind}") } else { format!("Event {kind} \u{b7} raw data") };
    }
    Some(Record {
        seq,
        pid,
        kind,
        level: Level::from_code(level_code),
        level_code,
        unix_ms: parse_utc_ms(&received).unwrap_or(0),
        received,
        channel,
        message,
        raw_hex,
        line: line.to_owned(),
    })
}

/// `2026-11-02T05:28:20.392Z` (the collector's fixed format) to Unix ms.
pub fn parse_utc_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut ms = 0i64;
    if b.get(19) == Some(&b'.') {
        let digits: String = s[20..].chars().take_while(char::is_ascii_digit).take(3).collect();
        ms = digits.parse::<i64>().ok()? * 10i64.pow(3 - digits.len() as u32);
    }
    // Days from civil (Howard Hinnant), proleptic Gregorian.
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + ms)
}

#[derive(Clone, Debug, PartialEq)]
pub enum SourceState {
    /// Looking for a feed (start-up, or between sources).
    Searching,
    /// Mirroring the open Client Logs; `syncing` while catching up.
    Mirroring { syncing: bool },
    /// This window runs the listener itself; `clients` as it reports them.
    Listening { clients: u64 },
    /// No feed: the listener could not start or stopped (plain reason).
    Unavailable(String),
}

/// What the listener reports about its own delivery.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Health {
    /// Records the collector could not take from a client.
    pub dropped: u64,
    /// Records collected but not delivered live.
    pub live_dropped: u64,
    pub malformed: u64,
    /// Legacy (LogServer) clients attached; they block a clean quit.
    pub legacy_clients: u64,
    /// An input the listener is retrying (plain text from the listener).
    pub issue: Option<String>,
}

pub enum FeedMsg {
    /// A (new) logger session; everything before it is a different session.
    Session(String),
    Records(Vec<Record>),
    State(SourceState),
    Health(Health),
}

struct Feed<W: Fn()> {
    tx: mpsc::Sender<FeedMsg>,
    wake: W,
    state: Option<SourceState>,
}

impl<W: Fn()> Feed<W> {
    /// False once the window has gone (the feed thread then stops).
    fn send(&self, message: FeedMsg) -> bool {
        let ok = self.tx.send(message).is_ok();
        (self.wake)();
        ok
    }
    fn state(&mut self, next: SourceState) -> bool {
        if self.state.as_ref() == Some(&next) {
            return true;
        }
        self.state = Some(next.clone());
        self.send(FeedMsg::State(next))
    }
}

enum Ended {
    WindowClosed,
    SourceGone,
    /// Another logger holds both inputs; mirror it instead.
    OwnedElsewhere,
}

/// Pause before re-probing when another logger already owns the inputs;
/// doubles up to the cap while mirroring keeps failing (no listener churn).
const OWNED_ELSEWHERE_RETRY: Duration = Duration::from_millis(600);
const OWNED_ELSEWHERE_MAX: Duration = Duration::from_secs(10);

struct Response {
    session: String,
    next: u64,
    more: bool,
    lines: Vec<String>,
}

fn request(path: &str, since: u64) -> std::io::Result<Response> {
    let mut pipe = OpenOptions::new().read(true).write(true).open(path)?;
    let body = format!("{{\"since\":{since},\"limit\":{RECORDS_PER_REQUEST},\"oldest\":true}}\n");
    pipe.write_all(body.as_bytes())?;
    pipe.flush()?;
    let reader = BufReader::with_capacity(256 * 1024, pipe);
    let mut response = Response { session: String::new(), next: since, more: false, lines: Vec::new() };
    let mut complete = false;
    for line in reader.lines() {
        // The server may close or disconnect its end straight after the
        // answer; once `feed_end` has arrived that is a normal finish.
        let line = match line {
            Ok(line) => line,
            Err(_) if complete => break,
            Err(error) => return Err(error),
        };
        if line.contains("\"type\":\"record\"") {
            response.lines.push(line);
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
        match frame.get("type").and_then(Value::as_str) {
            Some("feed_start") => response.session = text(&frame, "session_id"),
            Some("feed_end") => {
                response.next = frame.get("next_seq").and_then(Value::as_u64).unwrap_or(since);
                response.more = frame.get("more").and_then(Value::as_bool).unwrap_or(false);
                complete = true;
            }
            _ => {}
        }
    }
    if !complete {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "live feed answer was incomplete"));
    }
    Ok(response)
}

fn mirror<W: Fn()>(feed: &mut Feed<W>, path: &str) -> Ended {
    let mut session = String::new();
    let mut since = 0u64;
    let mut misses = 0u32;
    let mut connected = false;
    loop {
        match request(path, since) {
            Ok(response) => {
                misses = 0;
                connected = true;
                if response.session != session {
                    session = response.session.clone();
                    since = 0;
                    if !feed.send(FeedMsg::Session(session.clone())) {
                        return Ended::WindowClosed;
                    }
                    continue;
                }
                since = response.next.max(since);
                // Records first: the catch-up batch must arrive before the
                // state that marks later records as live arrivals.
                if !response.lines.is_empty() {
                    let records: Vec<Record> = response.lines.iter().filter_map(|l| parse_record(l)).collect();
                    if !feed.send(FeedMsg::Records(records)) {
                        return Ended::WindowClosed;
                    }
                }
                if !feed.state(SourceState::Mirroring { syncing: response.more }) {
                    return Ended::WindowClosed;
                }
                if !response.more {
                    thread::sleep(POLL_INTERVAL);
                }
            }
            Err(error) if error.raw_os_error() == Some(crate::winsys::ERROR_PIPE_BUSY) => thread::sleep(BUSY_RETRY),
            // The logger re-creates its single pipe instance after each
            // answer; brief absences are normal, long ones mean it closed.
            Err(_) if misses < if connected { OFFLINE_AFTER_MISSES } else { PROBE_MISSES } => {
                misses += 1;
                thread::sleep(BUSY_RETRY);
            }
            Err(_) => return Ended::SourceGone,
        }
    }
}

fn listen<W: Fn()>(feed: &mut Feed<W>, root: &Path) -> Ended {
    let exe = crate::winsys::listener_in(root);
    if !exe.is_file() {
        let ok = feed.state(SourceState::Unavailable("The listener isn't built yet. Open Client Logs.bat once.".into()));
        return if ok { Ended::SourceGone } else { Ended::WindowClosed };
    }
    let child = Command::new(&exe)
        .arg("--reliable-live")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let Ok(mut child) = child else {
        feed.state(SourceState::Unavailable("The listener could not start.".into()));
        return Ended::SourceGone;
    };
    // Held open for the listener's lifetime; closing it asks it to stop.
    let mut stdin = child.stdin.take();
    let Some(stdout) = child.stdout.take() else { return Ended::SourceGone };
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut session = String::new();
    let mut batch = Vec::with_capacity(LISTENER_BATCH);
    let mut line = String::new();
    let mut failure = None;
    let mut health = Health::default();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text_line = line.trim_end();
        if text_line.contains("\"type\":\"record\"") {
            if let Some(record) = parse_record(text_line) {
                batch.push(record);
            }
        } else if let Ok(status) = serde_json::from_str::<Value>(text_line) {
            let id = text(&status, "session_id");
            if !id.is_empty() && id != session {
                session = id;
                if !feed.send(FeedMsg::Session(session.clone())) {
                    return Ended::WindowClosed;
                }
            }
            let clients = status.get("clients").and_then(Value::as_u64).unwrap_or(0);
            let number = |key: &str| status.get(key).and_then(Value::as_u64).unwrap_or(0);
            let reported = Health {
                dropped: number("dropped"),
                live_dropped: number("live_dropped"),
                malformed: number("malformed"),
                legacy_clients: number("legacy_clients"),
                issue: status.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned),
            };
            if reported != health {
                health = reported.clone();
                if !feed.send(FeedMsg::Health(reported)) {
                    return Ended::WindowClosed;
                }
            }
            match status.get("state").and_then(Value::as_str) {
                Some("ready") => {
                    if !feed.state(SourceState::Listening { clients }) {
                        return Ended::WindowClosed;
                    }
                }
                // Both the LogServer device and LogLite port are held by
                // another logger: stop ours (it exits once stdin closes).
                Some("degraded") => {
                    drop(stdin.take());
                    let _ = child.wait();
                    return Ended::OwnedElsewhere;
                }
                Some("error") => failure = Some(text(&status, "message")),
                _ => {}
            }
        }
        if !batch.is_empty() && (batch.len() >= LISTENER_BATCH || reader.buffer().is_empty()) {
            if !feed.send(FeedMsg::Records(std::mem::take(&mut batch))) {
                return Ended::WindowClosed;
            }
            batch.reserve(LISTENER_BATCH);
        }
    }
    let _ = child.wait();
    let reason = match failure {
        Some(message) if message.contains("already exists") || message.contains("3273") => {
            "Another Client Logs window is already listening.".to_owned()
        }
        Some(message) if !message.is_empty() => message,
        _ => "The listener stopped.".to_owned(),
    };
    if feed.state(SourceState::Unavailable(reason)) { Ended::SourceGone } else { Ended::WindowClosed }
}

/// Starts the feed thread. `wake` is called whenever something arrives.
pub fn spawn(root: &Path, wake: impl Fn() + Send + 'static) -> mpsc::Receiver<FeedMsg> {
    let (tx, rx) = mpsc::channel();
    let root: PathBuf = root.to_path_buf();
    thread::Builder::new()
        .name("client-logs-feed".into())
        .spawn(move || {
            let mut feed = Feed { tx, wake, state: None };
            let pipe = crate::winsys::feed_pipe_name(&root).map(|name| format!(r"\\.\pipe\{name}"));
            let mut backoff = OWNED_ELSEWHERE_RETRY;
            let mut owned_elsewhere = false;
            loop {
                // While another logger owns the inputs, keep saying so rather
                // than flickering back to "starting" on every retry.
                if !owned_elsewhere && !feed.state(SourceState::Searching) {
                    return;
                }
                if let Some(path) = &pipe
                    && let Ended::WindowClosed = mirror(&mut feed, path)
                {
                    return;
                }
                if matches!(feed.state, Some(SourceState::Mirroring { .. })) {
                    backoff = OWNED_ELSEWHERE_RETRY;
                }
                match listen(&mut feed, &root) {
                    Ended::WindowClosed => return,
                    Ended::OwnedElsewhere => {
                        owned_elsewhere = true;
                        if !feed.state(SourceState::Unavailable("Another Client Logs is already listening on this PC.".into())) {
                            return;
                        }
                        thread::sleep(backoff);
                        backoff = (backoff * 2).min(OWNED_ELSEWHERE_MAX);
                    }
                    Ended::SourceGone => {
                        owned_elsewhere = false;
                        backoff = OWNED_ELSEWHERE_RETRY;
                        thread::sleep(RETRY_AFTER_FAILURE);
                    }
                }
            }
        })
        .expect("spawn feed thread");
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_parse_matches_known_instant() {
        assert_eq!(parse_utc_ms("2026-11-02T05:28:20.392Z"), Some(1_793_597_300_392));
        assert_eq!(parse_utc_ms("1970-01-01T00:00:00Z"), Some(0));
    }

    #[test]
    fn record_line_decodes_like_the_native_feed() {
        let line = r#"{"channel":"ExeFile/Main","kind":2,"level":4,"message":"Exefile STARTUP ","pid":13996,"received_utc":"2026-11-02T05:28:20.392Z","seq":2,"session_id":"s","type":"record","v":1}"#;
        let r = parse_record(line).unwrap();
        assert_eq!((r.seq, r.pid, r.level, r.channel.as_str()), (2, 13996, Level::Error, "ExeFile/Main"));
        let legacy = r#"{"channel":null,"kind":7,"level":null,"message":null,"pid":5,"received_utc":"x","seq":3,"session_id":"s","type":"record","v":1}"#;
        let r = parse_record(legacy).unwrap();
        assert_eq!((r.level, r.message.as_str(), r.channel.as_str()), (Level::Other, "Event 7", "\u{2014}"));
    }
}
