//! Bounded in-memory observations. Full rosters are assembled only on demand.
mod board;
mod periods;
mod receipts;
use crate::{
    catalog::Catalog,
    settings::{Settings, now},
    wire::Session,
};
use anyhow::{Result, ensure};
pub use receipts::Receipt;
use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Pause,
    Resume,
    Recall,
    StopAi,
    Stop,
}

#[derive(Default, Clone, Serialize, Hash)]
pub struct Entry {
    time: u64,
    slot: usize,
    text: String,
}
/// Observed values only. Money in cents and deadlines in Unix seconds,
/// so neither changing clocks nor floating point noise invalidate a row.
#[derive(Default, Clone, Serialize, Hash)]
pub struct Factory {
    /// A supply run ends independently of a manufacturing order. Keep
    /// this provenance local to the pilot, outside the monitor protocol.
    #[serde(skip)]
    pub(crate) supply_run: bool,
    pub phase: &'static str,
    pub product: String,
    pub station: String,
    pub job: i64,
    pub units: u64,
    pub fee_minor: i64,
    pub begins: u64,
    pub ends: u64,
    pub detail: String,
}
/// Personal session and dogma observations, never inferred from a job label.
#[derive(Clone, Serialize, Hash)]
pub struct Progress {
    pub industry: Option<i64>,
    pub management: Option<i64>,
    pub corporation: i64,
    pub alliance: i64,
    pub upgraded: bool,
}
#[cfg(feature = "day-test")]
#[derive(Default, Clone, Serialize)]
pub struct Sorties {
    pub hull: i64,
    pub guns: usize,
    pub level: u8,
    pub trips: u64,
    pub clear: u64,
    pub paired: u64,
    pub boosts: u64,
    pub burns: u64,
    pub orbits: u64,
    pub shots: u64,
    pub hits: u64,
    pub dealt: u64,
    pub received: u64,
}

#[derive(Default, Clone, Serialize)]
pub struct Row {
    pub slot: usize,
    pub id: i64,
    pub name: String,
    pub career: String,
    // A trip can be different from the long-term career. Report the
    // actual assignment without inferring it from translated activity text.
    pub duty: &'static str,
    pub activity: String,
    pub system: String,
    pub system_id: i64,
    pub x: f64,
    pub y: f64,
    pub ship: String,
    pub wallet: f64,
    pub earned: f64,
    pub spent: f64,
    pub online: bool,
    pub docked: bool,
    pub paused: bool,
    pub recalling: bool,
    pub trades: u64,
    pub purchases: u64,
    pub sold: u64,
    pub external_buys: u64,
    pub ore: u64,
    pub loot_units: u64,
    pub npc_loot: u64,
    pub loot_listed: u64,
    pub loot_sold: u64,
    pub loot_gross_minor: i64,
    pub security_completed: u64,
    #[cfg(feature = "day-test")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sorties: Vec<Sorties>,
    pub distribution_completed: u64,
    pub highest_mission: u8,
    pub mission_lp: u64,
    pub jobs_delivered: u64,
    pub built_units: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factory: Option<Factory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    pub pvp_recheck_at: u64,
    pub recovery_until: u64,
    pub patrol_resume_at: u64,
    pub checking_pvp: bool,
    pub history: VecDeque<Entry>,
    pub working: bool,
    pub orders: usize,
    pub capsule: bool,
    wallet_known: bool,
    // Totals survive a reconnect but never treat the login snapshot as a trip.
    #[serde(skip)]
    dockings: u64,
    #[serde(skip)]
    jumps: u64,
    pub ship_losses: u64,
    #[serde(skip)]
    recall_order: bool,
    #[serde(skip)]
    touched: u64,
}
impl Row {
    pub fn observe(&mut self, c: &Session, chart: &Catalog) {
        if self.online && self.id != 0 && self.id == c.character {
            if !self.docked && c.station > 0 {
                self.dockings += 1;
                // Keep the previous activity timestamp. A station transition
                // ends the flight label and is not a new job in itself.
                self.activity = "Docked · waiting for station services".into();
            }
            self.jumps += u64::from(
                !self.docked
                    && c.station == 0
                    && self.system_id > 0
                    && c.system > 0
                    && self.system_id != c.system,
            );
        }
        self.id = c.character;
        self.online = true;
        self.docked = c.station != 0;
        // A login or undock already under way can finish after Recall.
        // Hold at a station only. Pause and Resume both cancel this order.
        if self.recall_order && !self.docked {
            self.paused = false;
            self.recalling = true;
        }
        if self.system_id != c.system {
            self.system_id = c.system;
            self.system = chart.system_name(c.system).into();
            let pos = chart.systems.get(&c.system);
            self.x = pos.map_or(0., |s| s.x);
            self.y = pos.map_or(0., |s| s.y);
        }
    }
    pub fn balance(&mut self, new: f64) {
        if !new.is_finite() {
            return;
        }
        if self.wallet_known {
            let movement = new - self.wallet;
            self.earned += movement.max(0.);
            self.spent += (-movement).max(0.);
        }
        self.wallet = new;
        self.wallet_known = true;
    }
    fn mode(&mut self, a: Action) {
        match a {
            Action::Pause => {
                self.recall_order = false;
                self.paused = true;
                self.recalling = false;
            }
            Action::Resume => {
                self.recall_order = false;
                self.paused = false;
                self.recalling = false;
            }
            Action::Recall => {
                self.recall_order = true;
                // Never cancel an outstanding return on a disconnect.
                // Other offline slots stay held, without forcing a login.
                if !self.online && self.recalling {
                    return;
                }
                self.paused = !self.online || self.docked;
                self.recalling = !self.paused;
            }
            Action::StopAi | Action::Stop => {}
        }
    }
    // For telemetry only. The clock changes the public "working" flag
    // even if a worker has not updated its row since the previous reading.
    fn fingerprint(&self, at: u64) -> u64 {
        let mut h = DefaultHasher::new();
        (
            self.security_completed,
            self.distribution_completed,
            self.highest_mission,
            self.mission_lp,
        )
            .hash(&mut h);
        (
            self.slot,
            self.id,
            &self.name,
            &self.career,
            self.duty,
            &self.activity,
            &self.system,
            self.system_id,
            self.x.to_bits(),
            self.y.to_bits(),
            &self.ship,
        )
            .hash(&mut h);
        (
            self.wallet.to_bits(),
            self.wallet_known,
            self.earned.to_bits(),
            self.spent.to_bits(),
            self.online,
            self.docked,
            self.paused,
            self.recalling,
            self.active(at),
            self.orders,
            self.capsule,
        )
            .hash(&mut h);
        (
            self.trades,
            self.purchases,
            self.sold,
            self.external_buys,
            self.ore,
            &self.history,
        )
            .hash(&mut h);
        (
            (
                self.loot_units,
                self.npc_loot,
                self.loot_listed,
                self.loot_sold,
                self.loot_gross_minor,
            ),
            self.jobs_delivered,
            self.built_units,
            self.ship_losses,
            self.pvp_recheck_at,
            self.recovery_until,
            self.patrol_resume_at,
            self.checking_pvp,
            &self.factory,
            &self.progress,
        )
            .hash(&mut h);
        h.finish()
    }
    fn active(&self, at: u64) -> bool {
        self.online && !self.paused && !self.recalling && at.saturating_sub(self.touched) < 180
    }
}
type Feed = Arc<Mutex<VecDeque<Entry>>>;
pub struct Record {
    row: Mutex<Row>,
    feed: Feed,
}
impl Record {
    pub fn row(&self) -> MutexGuard<'_, Row> {
        self.row.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub fn event(&self, description: impl Into<String>) {
        let mut r = self.row();
        let entry = Entry {
            time: now(),
            slot: r.slot,
            text: description.into().chars().take(180).collect(),
        };
        if r.history
            .front()
            .is_some_and(|e| e.text == entry.text && entry.time.saturating_sub(e.time) < 90)
        {
            return;
        }
        r.history.push_front(entry.clone());
        r.history.truncate(10);
        // Limit the worst case for large multilingual rosters without ever
        // splitting a character. Drop complete older entries only.
        let mut bytes = 0;
        let count = r
            .history
            .iter()
            .take_while(|entry| {
                bytes += entry.text.len();
                bytes <= 2048
            })
            .count();
        r.history.truncate(count);
        let prefix = if r.name.is_empty() {
            format!("Pilot {}", r.slot)
        } else {
            r.name.clone()
        };
        drop(r);
        push(
            &self.feed,
            Entry {
                text: format!("{prefix} · {}", entry.text),
                ..entry
            },
        );
    }
    pub fn activity(&self, description: impl Into<String>) {
        let mut r = self.row();
        r.activity = description.into();
        r.touched = now();
    }
    pub fn idle(&self, description: impl Into<String>) {
        let mut r = self.row();
        r.activity = description.into();
        r.touched = 0;
    }
    pub fn holding(&self) -> bool {
        self.row().paused
    }
    pub fn recall(&self) -> bool {
        self.row().recalling
    }
    pub fn needs_dock(&self) -> bool {
        let r = self.row();
        r.recalling || r.id != 0 && !r.docked
    }
    pub fn finish_recall(&self) -> bool {
        // Check and complete under a single lock so a concurrent Resume wins.
        let mut row = self.row();
        if !row.recalling || !row.online || !row.docked {
            return false;
        }
        row.paused = true;
        row.recalling = false;
        true
    }
    pub fn interrupted(&self) -> bool {
        let r = self.row();
        r.paused || r.recalling
    }
}
fn push(feed: &Feed, entry: Entry) {
    let mut f = feed.lock().unwrap_or_else(|p| p.into_inner());
    f.push_front(entry);
    f.truncate(80);
}
#[derive(Default, Serialize, Clone)]
pub struct Frame {
    pub version: u8,
    pub corporation_fee: f64,
    pub founder_reserve: f64,
    pub enabled: bool,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preparation: Option<u8>,
    pub time: u64,
    pub started: u64,
    pub message: String,
    pub paused: bool,
    pub target: usize,
    pub online: usize,
    pub active: usize,
    pub in_space: usize,
    pub systems: usize,
    pub cpu: u8,
    pub available_mib: u64,
    pub launch_free_mib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_resident_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resident: Option<crate::windows::Resident>,
    pub p99_ms: u64,
    pub calls: usize,
    pub errors: u64,
    pub travel: crate::wire::travel::Travel,
    pub earned: f64,
    pub spent: f64,
    pub trades: u64,
    pub purchases: u64,
    pub external_buys: u64,
    pub sold: u64,
    pub ore: u64,
    pub ai: bool,
    pub ai_paused: bool,
    pub ai_spent: f64,
    pub ai_budget_known: bool,
    pub daily_cents: u32,
    pub ai_calls: u64,
    pub ai_choices: u64,
    pub ai_applied: u64,
    pub ai_limited: bool,
    #[serde(skip)]
    ai_day: u64,
    pub pilots: Vec<Row>,
    pub events: VecDeque<Entry>,
    pub revision: u64,
    pub baseline: u64,
    pub slots: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_min: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_max: Option<usize>,
    pub capacity: Option<crate::capacity::Reading>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent: Option<crate::wire::recent::Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulation: Option<crate::capacity::ticks::Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tick_history: Option<VecDeque<crucysian_server::space::performance::Frame>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_history: Option<VecDeque<[u64; 11]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    periods: Option<periods::History>,
    // A separate, timestamped series keeps legacy load rows readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    resident_history: Option<VecDeque<[u64; 3]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_busy: Option<u8>,
    pub market: Vec<Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prices: Option<Vec<receipts::PriceSeries>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<board::BoardView>,
    pub open_orders: usize,
    pub capsules: usize,
    pub ship_losses: u64,
    pub dockings: u64,
    pub jumps: u64,
    pub bounty_payments: u64,
    pub bounty_isk: f64,
}
impl Frame {
    /// Use the same readings as the governor, at the actual sample times.
    /// A zero latency means no samples. Pinning a chart in the owner panel
    /// must never trigger more calls to the universe.
    pub fn observe_load(&mut self, at: u64, s: crate::capacity::Sample) {
        let history = self
            .load_history
            .get_or_insert_with(|| VecDeque::with_capacity(60));
        if history.back().is_some_and(|last| at < last[0]) {
            // The owner adjusted the system clock. Never connect two runs
            // of wall time with a line that travels backwards.
            history.clear();
            self.resident_history = None;
        }
        if history.back().is_some_and(|last| at == last[0]) {
            history.pop_back();
        }
        if history.len() >= 60 {
            history.pop_front();
        }
        let sample = [
            at,
            s.online as u64,
            s.active as u64,
            s.systems as u64,
            u64::from(s.busy),
            s.p99_ms,
            s.queue_ms,
            s.available_mib,
            s.calls as u64,
            u64::from(s.paused),
            // Preserve both endpoints of the scale. Older monitors can
            // keep reading the first ten fields without disk counters.
            u64::from(self.disk_busy.unwrap_or(101)),
        ];
        history.push_back(sample);
        self.private_resident_mib = self.resident.map(|r| r.pilots_mib + r.server_mib);
        self.periods
            .get_or_insert_with(Default::default)
            .observe(sample, self.resident.map(|r| [r.pilots_mib, r.server_mib]));
        if self.resident.is_some() || self.resident_history.is_some() {
            let memory = self
                .resident_history
                .get_or_insert_with(|| VecDeque::with_capacity(60));
            if memory.back().is_some_and(|last| last[0] == at) {
                memory.pop_back();
            }
            let oldest = history[0][0];
            while memory.front().is_some_and(|first| first[0] < oldest) {
                memory.pop_front();
            }
            if let Some(r) = self.resident {
                memory.push_back([at, r.pilots_mib, r.server_mib]);
            }
        }
    }
    pub fn offline(s: &Settings, message: impl Into<String>) -> Self {
        Self {
            version: 1,
            corporation_fee: crate::social::CORPORATION_FEE,
            founder_reserve: crate::social::FOUNDER_RESERVE,
            time: now(),
            enabled: s.enabled,
            target: s.count,
            ai: s.ai,
            daily_cents: s.daily_cents,
            message: message.into(),
            ..Default::default()
        }
    }
}
#[derive(Default)]
struct Staff {
    list: Vec<Arc<Record>>,
    hold: Option<Action>,
    // Checked and changed under the same lock as allocating the next slot.
    // None throughout preparation, shifts and automatic sizing.
    manual: Option<(usize, usize)>,
    // Last revision for each visible row. Each window carries its own
    // cursor, so a slow second window cannot consume the first one's updates.
    marks: Vec<(u64, u64)>,
    origin: u64,
    revision: u64,
}
impl Staff {
    fn advance(&mut self, after: u64) -> (u64, u64) {
        if self.origin == 0 {
            self.origin = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
                .min(i64::MAX as u128 - 1) as u64;
            self.revision = self.origin;
        }
        let baseline = if after > self.origin && after <= self.revision {
            after
        } else {
            0
        };
        self.revision += 1;
        (baseline, self.revision)
    }
}
pub struct Desk {
    receipts: Mutex<receipts::Receipts>,
    board: Mutex<board::Board>,
    staff: Mutex<Staff>,
    feed: Feed,
    pub stopped_ai: AtomicBool,
    pub shutdown: AtomicBool,
    pub pressure: AtomicBool,
    pub slow: AtomicBool,
    pub errors: AtomicU64,
    pub header: Mutex<Frame>,
}
impl Desk {
    pub fn new(s: &Settings) -> Self {
        let mut f = Frame::offline(s, "Starting Crucysian");
        f.running = true;
        f.started = now();
        Self {
            receipts: Mutex::new(receipts::Receipts::since(f.started)),
            board: Mutex::default(),
            staff: Mutex::default(),
            feed: Feed::default(),
            stopped_ai: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            pressure: AtomicBool::new(false),
            slow: AtomicBool::new(false),
            errors: AtomicU64::new(0),
            header: Mutex::new(f),
        }
    }
    pub fn enable_stages(&self, limit: usize) {
        let mut staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        staff.manual = Some((limit, limit));
    }
    pub fn requested(&self) -> Option<usize> {
        self.staff
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .manual
            .map(|(_, n)| n)
    }
    pub fn admit(
        &self,
        count: usize,
        expected: Option<(u64, usize)>,
    ) -> std::result::Result<usize, String> {
        // The start of this run is immutable. Compare the requested total
        // under the same lock that updates it, even between monitor frames.
        if let Some((started, _)) = expected
            && started
                != self
                    .header
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .started
        {
            return Err("The server restarted. Check the current population.".into());
        }
        let mut staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        let Some((limit, current)) = staff.manual else {
            return Err("Start a continuous, manually sized population first".into());
        };
        if expected.is_some_and(|(_, n)| n != current) {
            return Err("The target changed. Check the current population.".into());
        }
        if staff.hold.is_some() || self.shutdown.load(Relaxed) {
            return Err("Resume the population before adjusting admissions".into());
        }
        if !(1..=limit).contains(&count) {
            return Err(format!("Choose 1 to {limit} pilots."));
        }
        staff.manual = Some((limit, count));
        drop(staff);
        self.event(format!("Owner set this run to {count} of {limit} pilots"));
        Ok(count)
    }
    #[cfg(test)]
    pub fn add(&self, career: &str) -> Arc<Record> {
        self.try_add(career).unwrap()
    }
    pub fn try_add(&self, career: &str) -> Option<Arc<Record>> {
        let mut staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        let slot = staff.list.len() + 1;
        if staff.manual.is_some_and(|(_, target)| slot > target) {
            return None;
        }
        let mut row = Row {
            slot,
            career: career.into(),
            activity: "Waiting to connect".into(),
            ..Default::default()
        };
        if let Some(order) = staff.hold {
            row.mode(order);
        }
        let r = Arc::new(Record {
            feed: self.feed.clone(),
            row: Mutex::new(row),
        });
        staff.list.push(r.clone());
        Some(r)
    }
    pub fn budget(&self, day: u64, spent: u64, limited: bool) {
        let mut header = self.header.lock().unwrap_or_else(|p| p.into_inner());
        header.ai_day = day;
        header.ai_spent = spent as f64 / 1_000_000_000.;
        header.ai_limited = limited;
    }
    pub fn message(&self, text: impl Into<String>) {
        self.header
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .message = text.into();
    }
    pub fn event(&self, text: impl Into<String>) {
        push(
            &self.feed,
            Entry {
                time: now(),
                slot: 0,
                text: text.into(),
            },
        );
    }
    /// Account enrolment is read-only from the dashboard. There are no live
    /// sessions yet, and the reserved account pool may exceed the live target.
    pub fn preparing(&self, checked: usize, total: usize) {
        let mut frame = self.header.lock().unwrap_or_else(|p| p.into_inner());
        let percent = (100 * checked.min(total) / total.max(1)) as u8;
        frame.running = false;
        frame.preparation = Some(percent);
        frame.message = format!("Preparing player accounts · {percent}% complete");
    }
    pub fn control(&self, action: Action, slot: Option<usize>) -> Result<()> {
        ensure!(
            self.header
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .running,
            "Player accounts are being prepared"
        );
        if action == Action::Stop {
            ensure!(slot.is_none(), "Stop is for the whole companion");
            self.shutdown.store(true, Relaxed);
            return Ok(());
        }
        if action == Action::StopAi {
            ensure!(slot.is_none(), "AI has one budget for all pilots");
            self.stopped_ai.store(true, Relaxed);
            self.event("Paid decisions stopped for this run");
            return Ok(());
        }
        let mut staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = slot {
            ensure!((1..=staff.list.len()).contains(&n), "Unknown pilot");
            let r = &staff.list[n - 1];
            r.row().mode(action);
            r.event(format!("Owner requested {action:?}").to_lowercase());
        } else {
            staff.hold = (action != Action::Resume).then_some(action);
            for r in &staff.list {
                r.row().mode(action);
            }
            self.event(format!("Owner requested {action:?} for the population").to_lowercase());
        }
        Ok(())
    }
    pub fn can_think(&self, slot: usize) -> bool {
        if self.stopped_ai.load(Relaxed) || self.shutdown.load(Relaxed) {
            return false;
        }
        let staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        staff.hold.is_none()
            && slot > 0
            && staff.list.get(slot - 1).is_some_and(|r| {
                let row = r.row();
                row.online && !row.paused && !row.recalling
            })
    }
    pub fn receipt(&self, id: i64, station_name: Option<&str>, record: Receipt) {
        self.receipts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .confirmed(id, station_name, record);
    }
    pub fn report(&self, detail: bool) -> Frame {
        self.snapshot(detail, None, detail)
    }
    /// Share the capacity charts without copying any individual records,
    /// market activity or messages, or advancing a dashboard's cursor.
    pub fn history(&self) -> Frame {
        self.snapshot(false, None, true)
    }
    pub fn changes(&self, after: u64) -> Frame {
        self.snapshot(true, Some(after), true)
    }
    fn snapshot(&self, detail: bool, after: Option<u64>, history: bool) -> Frame {
        let mut f = self
            .header
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        f.time = now();
        if !history {
            f.load_history = None;
            f.periods = None;
            f.resident_history = None;
            f.tick_history = None;
        }
        f.ai_paused = self.stopped_ai.load(Relaxed);
        f.ai_budget_known = f.ai_day == f.time / 86400;
        if f.ai_day < f.time / 86400 {
            f.ai_spent = 0.;
            f.ai_limited = false;
        }
        let mut systems = HashSet::new();
        let mut staff = self.staff.lock().unwrap_or_else(|p| p.into_inner());
        f.paused = staff.hold.is_some();
        f.slots = staff.list.len();
        f.manual_min = staff.manual.map(|_| 1);
        f.manual_max = staff.manual.map(|(limit, _)| limit);
        if let Some(after) = after {
            (f.baseline, f.revision) = staff.advance(after);
            staff.marks.resize(f.slots, (0, 0));
        }
        if detail && f.baseline == 0 {
            f.pilots.reserve(f.slots);
        }
        let Staff { list, marks, .. } = &mut *staff;
        for (index, rec) in list.iter().enumerate() {
            let r = rec.row();
            if r.online {
                f.online += 1;
                f.active += usize::from(r.active(f.time));
                f.in_space += usize::from(!r.docked);
                f.capsules += usize::from(r.capsule);
                f.open_orders += r.orders;
                if r.system_id != 0 {
                    systems.insert(r.system_id);
                }
            }
            f.earned += r.earned;
            f.spent += r.spent;
            f.trades += r.trades;
            f.purchases += r.purchases;
            f.sold += r.sold;
            f.external_buys += r.external_buys;
            f.ship_losses += r.ship_losses;
            f.dockings += r.dockings;
            f.jumps += r.jumps;
            f.ore += r.ore;
            if detail {
                if after.is_some() {
                    let fingerprint = r.fingerprint(f.time);
                    let mark = &mut marks[index];
                    if mark.1 == 0 || mark.0 != fingerprint {
                        *mark = (fingerprint, f.revision);
                    }
                    if mark.1 <= f.baseline {
                        continue;
                    }
                }
                let mut pilot = r.clone();
                pilot.working = pilot.active(f.time);
                f.pilots.push(pilot);
            }
        }
        if detail {
            self.board
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .append(&mut f);
        }
        drop(staff);
        f.systems = systems.len();
        if detail {
            f.events = self.feed.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let receipts = self.receipts.lock().unwrap_or_else(|p| p.into_inner());
            f.market = receipts.newest();
            f.prices = Some(receipts.prices());
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_detailed_feed_includes_price_history_and_summaries_omit_it() {
        let desk = Desk::new(&Settings::default());
        let empty = desk.changes(0);
        assert_eq!(
            serde_json::to_value(&empty).unwrap()["prices"],
            serde_json::json!([])
        );
        let started = empty.started;
        for id in [2, 1] {
            desk.receipt(
                id,
                Some("Hulm"),
                Receipt {
                    station: 55,
                    slot: 1,
                    time: started,
                    item: "Tritanium".into(),
                    ty: 34,
                    price: id as f64,
                    quantity: 30,
                    ..Receipt::default()
                },
            );
        }
        let summary = serde_json::to_value(desk.report(false)).unwrap();
        assert!(summary.get("prices").is_none());
        let delta = desk.changes(empty.revision);
        let unchanged = desk.changes(delta.revision);
        for frame in [desk.report(true), delta, unchanged] {
            let prices = &serde_json::to_value(frame).unwrap()["prices"];
            assert_eq!(prices[0]["prices"], serde_json::json!([1., 2.]));
            assert_eq!(prices[0]["quantity"], 60);
            assert_eq!(prices[0]["station"], "Hulm");
        }
    }

    #[test]
    fn stages_reuse_slots_without_racing_a_new_run_or_a_previous_edit() {
        let d = Desk::new(&Settings::default());
        let run = d.report(false).started;
        assert!(d.admit(2, None).is_err());
        assert_eq!(d.report(false).manual_min, None);
        d.enable_stages(4);
        assert_eq!(d.requested(), Some(4));
        assert!(d.admit(0, None).is_err());
        assert!(d.admit(5, None).is_err());
        assert!(d.admit(2, Some((run + 1, 4))).is_err());
        assert_eq!(d.admit(2, Some((run, 4))), Ok(2));
        let first = d.try_add("Miner").unwrap();
        let second = d.try_add("Scout").unwrap();
        assert!(d.try_add("Hunter").is_none());
        assert!(d.admit(1, Some((run, 4))).is_err());
        assert_eq!(d.admit(1, Some((run, 2))), Ok(1));
        assert_eq!(d.report(false).slots, 2);
        assert_eq!(d.report(false).manual_min, Some(1));
        assert!(!second.interrupted());
        assert!(!first.interrupted());
        d.control(Action::Pause, None).unwrap();
        assert!(d.admit(3, None).is_err());
        d.control(Action::Resume, None).unwrap();
        assert_eq!(d.admit(4, None), Ok(4));
        assert!(d.try_add("Hunter").is_some());
        assert_eq!(d.report(false).manual_max, Some(4));
    }
    #[test]
    fn an_excess_slot_must_reconnect_after_a_lost_flight_until_docking() {
        let d = Desk::new(&Settings::default());
        let pilot = d.add("Hauler");
        let chart = Catalog::default();
        let mut location = Session::default();
        location.character = 42;
        assert!(!pilot.needs_dock());
        pilot.row().observe(&location, &chart);
        pilot.row().online = false;
        assert!(pilot.needs_dock());
        location.station = 83;
        pilot.row().observe(&location, &chart);
        pilot.row().online = false;
        assert!(!pilot.needs_dock());
        assert_eq!(d.report(false).online, 0);
    }
    #[test]
    fn capacity_history_retains_charts_without_duplicating_the_roster() {
        let desk = Desk::new(&Settings::default());
        desk.add("Miner").event("private pilot event");
        {
            let mut frame = desk.header.lock().unwrap();
            frame.observe_load(10, crate::capacity::Sample::default());
            frame.tick_history = Some(VecDeque::from([Default::default()]));
            frame.resident_history = Some(VecDeque::from([[10, 23, 321]]));
        }
        let full = desk.changes(0);
        assert_eq!(full.pilots.len(), 1);
        assert!(!full.events.is_empty());
        let chart = desk.history();
        assert_eq!(chart.slots, 1);
        assert!(chart.pilots.is_empty() && chart.events.is_empty() && chart.market.is_empty());
        assert!(chart.prices.is_none() && chart.board.is_none());
        assert_eq!(chart.load_history, full.load_history);
        assert!(chart.periods.is_some() && full.periods.is_some());
        assert!(desk.report(false).periods.is_none());
        assert_eq!(chart.resident_history, full.resident_history);
        assert_eq!(chart.tick_history.unwrap().len(), 1);
        assert!(desk.changes(full.revision).pilots.is_empty());
    }
    #[test]
    fn load_history_preserves_real_gaps_limits_and_pauses_across_frames() {
        use crate::capacity::Sample;
        let d = Desk::new(&Settings::default());
        let sample = Sample {
            online: 1000,
            active: 851,
            systems: 97,
            busy: 40,
            p99_ms: 143,
            queue_ms: 4,
            available_mib: 3290,
            calls: 789,
            ..Default::default()
        };
        for n in 1..=65 {
            d.header.lock().unwrap().observe_load(5 * n, sample);
        }
        let first = d.changes(0);
        let h = first.load_history.unwrap();
        assert_eq!(h.len(), 60);
        assert_eq!(h[0], [30, 1000, 851, 97, 40, 143, 4, 3290, 789, 0, 101]);
        assert!(
            serde_json::to_value(d.report(false))
                .unwrap()
                .get("load_history")
                .is_none()
        );
        {
            let mut f = d.header.lock().unwrap();
            f.disk_volume = Some("C:".to_string());
            f.disk_busy = Some(0);
            f.observe_load(390, sample);
            f.observe_load(
                390,
                Sample {
                    paused: true,
                    ..Default::default()
                },
            );
        }
        let change = d.changes(first.revision);
        let h = change.load_history.unwrap();
        assert_eq!(h.len(), 60);
        assert_eq!(h[58][0], 325);
        assert_eq!(h[59], [390, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        let brief = d.report(false);
        assert_eq!(brief.disk_volume.as_deref(), Some("C:"));
        assert_eq!(brief.disk_busy, Some(0));
        d.header.lock().unwrap().observe_load(200, sample);
        assert_eq!(d.report(true).load_history.unwrap().len(), 1);
    }

    #[test]
    fn resident_samples_expire_with_their_load_readings_and_never_fill_gaps() {
        let desk = Desk::new(&Settings::default());
        let mut frame = desk.header.lock().unwrap();
        let memory = crate::windows::Resident {
            pilots_mib: 98,
            server_mib: 710,
        };
        for n in 1..=64 {
            frame.resident = (n != 62).then_some(memory);
            frame.observe_load(n * 5, Default::default());
        }
        assert_eq!(frame.private_resident_mib, Some(808));
        assert_eq!(
            frame.resident_history.as_ref().unwrap().front().unwrap()[0],
            25
        );
        frame.resident = None;
        frame.observe_load(320, Default::default());
        assert_eq!(frame.private_resident_mib, None);
        let readings = frame.resident_history.as_ref().unwrap();
        assert_eq!(readings.len(), 58);
        assert_eq!(readings.back(), Some(&[315, 98, 710]));
        assert!(!readings.iter().any(|r| r[0] == 310));
        drop(frame);
        assert!(desk.report(false).resident_history.is_none());
        assert_eq!(desk.changes(0).resident_history.unwrap().len(), 58);
        desk.header
            .lock()
            .unwrap()
            .observe_load(20, Default::default());
        assert!(desk.report(true).resident_history.is_none());
    }

    #[test]
    fn travel_totals_count_actual_arrivals_and_survive_reconnection() {
        let desk = Desk::new(&Settings::default());
        let chart = Catalog::default();
        let pilot = desk.add("Miner");
        let mut session = Session::default();
        session.character = 4;
        session.station = 20;
        session.system = 8;
        pilot.row().observe(&session, &chart);
        session.station = 0;
        pilot.row().observe(&session, &chart);
        session.system = 9;
        pilot.row().observe(&session, &chart);
        pilot.row().observe(&session, &chart);
        session.station = 25;
        pilot.row().observe(&session, &chart);
        pilot.row().observe(&session, &chart);
        pilot.row().ship_losses += 1;
        pilot.row().online = false;
        session.system = 10;
        pilot.row().observe(&session, &chart);
        for f in [desk.report(false), desk.changes(0), desk.report(true)] {
            assert_eq!((f.dockings, f.jumps, f.ship_losses), (1, 1, 1));
        }
    }

    #[test]
    fn preparation_is_read_only_and_never_counts_reserves_as_people() {
        let s = Settings {
            enabled: true,
            count: 1_000,
            ..Default::default()
        };
        let d = Desk::new(&s);
        d.preparing(0, 3_000);
        let start = d.changes(0);
        assert_eq!(start.preparation, Some(0));
        d.preparing(1_500, 3_000);
        let halfway = d.changes(start.revision);
        assert_eq!(halfway.preparation, Some(50));
        assert!(!halfway.running);
        assert_eq!(
            (halfway.target, halfway.online, halfway.slots),
            (1_000, 0, 0)
        );
        assert!(d.control(Action::Pause, None).is_err());
        assert!(d.control(Action::Stop, None).is_err());
        assert!(!d.shutdown.load(Relaxed));
        d.preparing(3_000, 3_000);
        assert_eq!(d.report(false).preparation, Some(100));
        let live = Desk::new(&s).changes(halfway.revision);
        assert!(live.running && live.preparation.is_none());
        assert_eq!(live.baseline, 0);
    }
    #[test]
    fn a_temporary_assignment_changes_the_feed_even_when_the_action_does_not() {
        let d = Desk::new(&Default::default());
        let scout = d.add("Scout");
        scout.row().online = true;
        scout.row().duty = "Scout";
        scout.activity("Travelling");
        let first = d.changes(0);
        scout.row().duty = "Miner";
        let second = d.changes(first.revision);
        assert_eq!(second.pilots.len(), 1);
        assert_eq!(second.pilots[0].career, "Scout");
        assert_eq!(second.pilots[0].duty, "Miner");
        assert!(d.changes(second.revision).pilots.is_empty());
        scout.row().duty = "Scout";
        assert_eq!(d.changes(second.revision).pilots[0].duty, "Scout");
    }
    #[test]
    fn live_frames_support_slow_windows_and_reconnects() {
        let d = Desk::new(&Default::default());
        let a = d.add("Miner");
        let b = d.add("Trader");
        a.row().online = true;
        a.activity("Mining");
        let first = d.changes(0);
        let second = d.changes(0);
        assert_eq!((first.pilots.len(), second.pilots.len()), (2, 2));
        a.activity("Mining");
        assert!(d.changes(first.revision).pilots.is_empty());
        b.event("Ore sold");
        let changed = d.changes(first.revision);
        assert_eq!(
            (changed.baseline, changed.slots, changed.pilots.len()),
            (first.revision, 2, 1)
        );
        assert_eq!(changed.pilots[0].slot, 2);
        assert!(d.changes(changed.revision).pilots.is_empty());
        a.row().touched = now() - 190;
        let slow = d.changes(second.revision);
        assert_eq!(slow.pilots.len(), 2);
        assert!(!slow.pilots[0].working);
        d.add("Scout");
        assert_eq!(d.changes(slow.revision).pilots[0].slot, 3);
        assert_eq!(d.changes(u64::MAX).pilots.len(), 3);
        assert_eq!(d.report(true).pilots.len(), 3);
    }
    #[test]
    fn recall_covers_late_login_and_undock_but_never_overrides_owner_changes() {
        let d = Desk::new(&Default::default());
        let chart = Catalog::default();
        let mut session = Session::default();
        session.station = 7;
        let leaving = d.add("Trader");
        leaving.row().observe(&session, &chart);
        let signing_in = d.add("Miner");
        d.control(Action::Recall, None).unwrap();
        let waiting = d.add("Scout");
        assert!(leaving.holding() && signing_in.holding() && waiting.holding());
        session.station = 0;
        for r in [&leaving, &signing_in] {
            r.row().observe(&session, &chart);
            assert!(r.recall() && !r.holding() && !r.finish_recall());
        }
        assert_eq!(d.report(false).in_space, 2);
        session.station = 7;
        leaving.row().observe(&session, &chart);
        assert!(leaving.finish_recall() && leaving.holding());
        assert!(!leaving.finish_recall());
        signing_in.row().observe(&session, &chart);
        d.control(Action::Resume, Some(2)).unwrap();
        assert!(!signing_in.finish_recall() && !signing_in.interrupted());
        d.control(Action::Pause, Some(1)).unwrap();
        session.station = 0;
        leaving.row().observe(&session, &chart);
        signing_in.row().observe(&session, &chart);
        assert!(leaving.holding() && !leaving.recall());
        assert!(!signing_in.interrupted());
        assert!(waiting.holding() && !waiting.recall());
        assert!(d.report(false).paused && !d.can_think(2));
        d.control(Action::Resume, None).unwrap();
        assert!(d.can_think(2) && !waiting.holding());
        d.control(Action::StopAi, None).unwrap();
        d.control(Action::Resume, None).unwrap();
        assert!(d.report(false).ai_paused && !d.can_think(2));
    }
    #[test]
    fn offline_recall_waits_for_a_real_docking_or_cancellation() {
        let d = Desk::new(&Default::default());
        let chart = Catalog::default();
        let mut session = Session::default();
        let r = d.add("Miner");
        r.row().observe(&session, &chart);
        d.control(Action::Recall, Some(1)).unwrap();
        let first = d.changes(0);
        assert!(first.pilots[0].recalling && !first.paused);
        r.row().online = false;
        d.control(Action::Recall, None).unwrap();
        let offline = d.changes(first.revision);
        assert!(offline.paused && offline.online == 0);
        assert!(offline.pilots[0].recalling && !r.holding() && !r.finish_recall());
        r.row().observe(&session, &chart);
        assert!(r.recall() && !r.holding());
        session.station = 7;
        r.row().observe(&session, &chart);
        assert!(r.finish_recall() && !r.recall() && r.holding());
        d.control(Action::Resume, None).unwrap();
        session.station = 0;
        r.row().observe(&session, &chart);
        assert!(!r.interrupted());
    }
    #[test]
    fn unavailable_balances_are_distinct_from_observed_zero() {
        let d = Desk::new(&Default::default());
        let r = d.add("Miner");
        let first = d.changes(0);
        assert!(!first.pilots[0].wallet_known && !first.ai_budget_known);
        r.row().balance(0.);
        d.budget(now() / 86400, 0, false);
        let changed = d.changes(first.revision);
        assert!(changed.pilots[0].wallet_known && changed.ai_budget_known);
        assert!(d.changes(changed.revision).pilots.is_empty());
    }
    #[test]
    fn pause_recall_and_income_are_observed() {
        let d = Desk::new(&Settings::default());
        let r = d.add("Trader");
        {
            let mut row = r.row();
            row.online = true;
            row.balance(475.);
            row.balance(925.);
            row.balance(902.);
        }
        r.activity("Trading");
        let status = d.report(false);
        assert_eq!((status.earned, status.spent, status.active), (450., 23., 1));
        assert!(status.pilots.is_empty());
        d.control(Action::Recall, None).unwrap();
        assert!(r.recall() && d.add("Miner").holding());
        r.activity("Heading to a safe station");
        assert_eq!(d.report(false).active, 0);
        d.control(Action::Resume, Some(1)).unwrap();
        assert!(!r.interrupted());
        assert!(d.control(Action::Pause, Some(0)).is_err());
        assert!(d.control(Action::StopAi, Some(1)).is_err());
    }
}
