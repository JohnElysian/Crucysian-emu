//! One live session behind every view: drains the feed within a time
//! budget, keeps filtering current, tracks client processes, serves live
//! inspection while it owns the listener, and runs Copy/Export. Views only
//! read from it and send intents, so switching views never touches data.
use crate::{
    feed::{self, FeedMsg, Health, Record, SourceState},
    inspect,
    raw::{RawLog, SharedRaw},
    store::{Filter, Store, group_digits},
    winsys::{self, ClientWatch},
};
use eframe::egui::Context;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

/// Feed work allowed per frame; the rest continues on the next frame.
const INGEST_BUDGET: Duration = Duration::from_millis(5);
const INGEST_CHUNK: usize = 512;
/// Filtering work allowed per frame.
const FILTER_BUDGET: Duration = Duration::from_millis(4);
const CLIENT_REFRESH_SECONDS: f64 = 1.0;
const NOTICE_SECONDS: f64 = 4.0;
pub const EXPORT_FILE_NAME: &str = "client-logs.ndjson";

pub struct LiveSession {
    pub root: Option<PathBuf>,
    feed: Option<Receiver<FeedMsg>>,
    backlog: VecDeque<FeedMsg>,
    pub store: Store,
    raw: SharedRaw,
    pub state: SourceState,
    pub health: Health,
    pub clients: ClientWatch,
    /// Rows are frozen at this event bound while paused.
    paused_at: Option<usize>,
    export: Option<Receiver<Result<Option<usize>, String>>>,
    notice: Option<(String, f64)>,
    last_client_refresh: f64,
    local_offset_ms: i64,
    synced_once: bool,
    serving: bool,
}

impl LiveSession {
    pub fn start(ctx: &Context) -> Self {
        let root = winsys::find_emulator_root();
        let feed = root.as_ref().map(|root| {
            let ctx = ctx.clone();
            feed::spawn(root, move || ctx.request_repaint())
        });
        let raw: SharedRaw = Arc::new(Mutex::new(RawLog::default()));
        let feed_missing = feed.is_none();
        Self {
            root,
            feed,
            backlog: VecDeque::new(),
            store: Store::new(String::new(), Arc::clone(&raw)),
            raw,
            state: if feed_missing {
                SourceState::Unavailable("Some Client Logs files are missing. Extract the whole package again.".into())
            } else {
                SourceState::Searching
            },
            health: Health::default(),
            clients: ClientWatch::default(),
            paused_at: None,
            export: None,
            notice: None,
            last_client_refresh: 0.0,
            local_offset_ms: i64::from(winsys::local_offset_minutes()) * 60_000,
            synced_once: false,
            serving: false,
        }
    }

    /// While this window owns the listener it also serves live inspection.
    fn serve_inspection(&mut self) {
        if self.serving {
            return;
        }
        let Some(root) = self.root.as_deref() else { return };
        let (Some(name), Some(sid)) = (winsys::feed_pipe_name(root), winsys::current_user_sid()) else { return };
        self.serving = inspect::serve(&name, &sid, Arc::clone(&self.raw));
    }

    fn apply(&mut self, message: FeedMsg, now: f64) {
        match message {
            FeedMsg::Session(id) => {
                self.store = Store::new(id, Arc::clone(&self.raw));
                self.clients.clear();
                self.paused_at = None;
                self.synced_once = false;
                self.health = Health::default();
            }
            FeedMsg::Records(records) => {
                for record in &records {
                    self.clients.identity(record.pid);
                }
                let live = self.synced_once;
                self.store.ingest(records, now, live);
            }
            FeedMsg::State(state) => {
                // From here on, records are live arrivals (animated).
                if matches!(state, SourceState::Mirroring { syncing: false } | SourceState::Listening { .. }) {
                    self.synced_once = true;
                }
                if matches!(state, SourceState::Listening { .. }) {
                    self.serve_inspection();
                }
                self.state = state;
            }
            FeedMsg::Health(health) => self.health = health,
        }
    }

    /// Feed and background work; call every frame, including while hidden.
    /// Returns true while work is pending (the caller repaints at once).
    pub fn tick(&mut self, now: f64) -> bool {
        if let Some(rx) = &self.feed {
            loop {
                match rx.try_recv() {
                    Ok(message) => self.backlog.push_back(message),
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        let started = Instant::now();
        while let Some(message) = self.backlog.pop_front() {
            match message {
                FeedMsg::Records(mut records) if records.len() > INGEST_CHUNK => {
                    let rest: Vec<Record> = records.split_off(INGEST_CHUNK);
                    self.backlog.push_front(FeedMsg::Records(rest));
                    self.apply(FeedMsg::Records(records), now);
                }
                message => self.apply(message, now),
            }
            if started.elapsed() >= INGEST_BUDGET {
                break;
            }
        }
        let mut busy = !self.backlog.is_empty();
        busy |= self.store.pump(FILTER_BUDGET);
        if now - self.last_client_refresh >= CLIENT_REFRESH_SECONDS {
            self.last_client_refresh = now;
            self.clients.refresh();
        }
        if let Some(rx) = &self.export {
            match rx.try_recv() {
                Ok(Ok(Some(count))) => {
                    self.notify(format!("Exported {} records.", group_digits(count as u64)), now);
                    self.export = None;
                }
                Ok(Ok(None)) => self.export = None,
                Ok(Err(error)) => {
                    self.notify(format!("Could not export: {error}"), now);
                    self.export = None;
                }
                Err(_) => busy = true,
            }
        }
        busy
    }

    pub fn rows(&self) -> &[u32] {
        let matches = self.store.matches();
        match self.paused_at {
            Some(bound) => &matches[..matches.partition_point(|&i| (i as usize) < bound)],
            None => matches,
        }
    }

    /// Clients connected now: the listener's own count, else live processes.
    pub fn connected_clients(&self) -> usize {
        match self.state {
            SourceState::Listening { clients } => clients as usize,
            SourceState::Mirroring { .. } => self.clients.alive_count(),
            _ => 0,
        }
    }

    /// Live process choices only; historical client events remain in the store.
    pub fn active_client_pids(&self) -> Vec<u32> {
        self.store.clients.iter().filter(|client| self.clients.is_alive(client.pid)).map(|client| client.pid).collect()
    }

    pub fn live(&self) -> bool {
        matches!(self.state, SourceState::Listening { .. } | SourceState::Mirroring { .. })
    }

    /// True while this window runs the listener (closing hides to the tray).
    pub fn owns_listener(&self) -> bool {
        matches!(self.state, SourceState::Listening { .. })
    }

    /// Events per second over the last few whole seconds.
    pub fn rate(&self) -> u32 {
        let now_second = Self::now_unix_ms().div_euclid(1000);
        let recent = self.store.recent_rate(now_second - 1, 3);
        recent.iter().map(|b| b.iter().sum::<u32>()).sum::<u32>() / 3
    }

    pub fn paused(&self) -> bool {
        self.paused_at.is_some()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused_at = paused.then_some(self.store.events.len());
    }

    /// Rows that arrived while paused, for the "N new" hint.
    pub fn pending_rows(&self) -> usize {
        self.store.matches().len() - self.rows().len()
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.store.set_filter(filter);
    }

    pub fn clear_view(&mut self) {
        self.store.clear_view();
        if self.paused_at.is_some() {
            self.paused_at = Some(self.store.events.len());
        }
    }

    pub fn copy_event(&mut self, ctx: &Context, event: usize, now: f64) {
        ctx.copy_text(self.store.details(event));
        self.notify("Event copied.".into(), now);
    }

    pub fn exporting(&self) -> bool {
        self.export.is_some()
    }

    /// Asks for a file, then writes all records since Clear off the UI thread.
    pub fn export(&mut self, owner: Option<isize>) {
        if self.export.is_some() {
            return;
        }
        let Ok(snapshot) = self.raw.lock().map(|raw| raw.snapshot()) else { return };
        let (tx, rx) = mpsc::channel();
        self.export = Some(rx);
        thread::spawn(move || {
            let result = match winsys::save_file_dialog(owner, EXPORT_FILE_NAME) {
                None => Ok(None),
                Some(path) => {
                    let mut out = Vec::new();
                    let count = snapshot.write_all(&mut out);
                    std::fs::write(&path, out).map(|_| Some(count)).map_err(|e| e.to_string())
                }
            };
            let _ = tx.send(result);
        });
    }

    pub fn notify(&mut self, text: String, now: f64) {
        self.notice = Some((text, now));
    }

    /// The latest transient notice, with its age in seconds.
    pub fn notice(&self, now: f64) -> Option<(&str, f64)> {
        self.notice
            .as_ref()
            .map(|(text, at)| (text.as_str(), now - at))
            .filter(|(_, age)| *age < NOTICE_SECONDS)
    }

    /// Local wall-clock `HH:MM:SS.mmm` for a feed timestamp.
    pub fn time_text(&self, unix_ms: i64) -> String {
        if unix_ms <= 0 {
            return "\u{2014}".into();
        }
        let day_ms = (unix_ms + self.local_offset_ms).rem_euclid(86_400_000);
        format!("{:02}:{:02}:{:02}.{:03}", day_ms / 3_600_000, day_ms / 60_000 % 60, day_ms / 1000 % 60, day_ms % 1000)
    }

    pub fn now_unix_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    /// Short client label: executable name, else the PID.
    pub fn client_label(&mut self, pid: u32) -> String {
        self.clients.identity(pid).file_name().map_or_else(|| pid.to_string(), str::to_owned)
    }
}
