// The startup console: an animated header pinned above a VT scroll region.
//
// All terminal work happens on one low-priority thread that the server only
// reaches through a non-blocking queue, so a stuck or closed console can never
// stall startup. Every frame is composed into a cell grid, diffed against the
// previous grid and issued as one write. After startup the same pipeline runs
// at 2 Hz and normally emits only the changed clock and twinkle cells.

use std::{
    fmt::Write as _,
    io::{self, IsTerminal, Write as _},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// The wording of the banner. Any letter renders; see `big_glyph`.
pub const WORDMARK: &str = "EVE.rust Crucysian";
pub const BYLINE: &str = "by Elysian";

const INTRO_FRAME: Duration = Duration::from_millis(33);
const HOLD_FRAME: Duration = Duration::from_millis(50);
const IDLE_TICK: Duration = Duration::from_millis(500);
const INTRO_END: f32 = 2.5;
const SETTLE: Duration = Duration::from_millis(1100);
const DECODE: f32 = 0.45;
const HISTORY: usize = 48;
const MIN_LOG_ROWS: usize = 6;

/// Panel values the server learns as it starts; shown only once they are true.
#[derive(Clone, Copy)]
pub enum Field {
    Build,
    Data,
}

/// What the panel reports once `flag` says the listeners are really bound.
pub struct Listeners {
    pub flag: &'static AtomicBool,
    pub game: String,
    pub web: String,
    /// Other PCs on this network may play here.
    pub lan: bool,
    pub limit: Option<Duration>,
}
impl Listeners {
    fn lan(&self) -> &'static str {
        if self.lan { "On" } else { "This PC only" }
    }
    fn line(&self) -> String {
        format!("Game {}  Web {}  LAN {}", self.game, self.web, self.lan())
    }
}

enum Event {
    Stage(Instant, String),
    Stopping(Instant, String),
    Complete(Instant, String),
    Error(String),
    Detail(String),
    Notice(String),
    Field(Field, String),
    Watch(Listeners),
    Stop,
}

/// Handle used by the server. Nothing here blocks or returns an error.
pub struct Console {
    events: SyncSender<Event>,
    worker: Option<JoinHandle<()>>,
    finished: Receiver<()>,
}

impl Console {
    /// `compact` skips the full-screen boot for short runs such as `--check`.
    pub fn new(animate: bool, compact: bool) -> Self {
        let (events, receiver) = mpsc::sync_channel(64);
        let (done, finished) = mpsc::sync_channel(1);
        let started = Instant::now();
        let worker = thread::Builder::new()
            .name("crucysian-console".into())
            .spawn(move || {
                sys::lower_thread_priority();
                run(receiver, animate, compact, started);
                let _ = done.try_send(());
            })
            .ok();
        Self {
            events,
            worker,
            finished,
        }
    }
    fn send(&self, event: Event) {
        let _ = self.events.try_send(event);
    }
    pub fn stage(&self, message: impl Into<String>) {
        self.send(Event::Stage(Instant::now(), message.into()));
    }
    /// Starts a stage that also marks the server as going down.
    pub fn stopping(&self, message: impl Into<String>) {
        self.send(Event::Stopping(Instant::now(), message.into()));
    }
    pub fn complete(&self, message: impl Into<String>) {
        self.send(Event::Complete(Instant::now(), message.into()));
    }
    pub fn error(&self, message: impl Into<String>) {
        self.send(Event::Error(message.into()));
    }
    pub fn detail(&self, message: impl Into<String>) {
        self.send(Event::Detail(message.into()));
    }
    /// A question that stays on the panel while the server waits for the answer.
    pub fn ask(&self, question: impl Into<String>) {
        self.send(Event::Notice(question.into()));
    }
    pub fn field(&self, field: Field, value: impl Into<String>) {
        self.send(Event::Field(field, value.into()));
    }
    /// Shows a binding stage that completes when the server raises the flag.
    pub fn watch_listeners(&self, listeners: Listeners) {
        self.send(Event::Watch(listeners));
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.send(Event::Stop);
        if let Some(worker) = self.worker.take()
            && self
                .finished
                .recv_timeout(Duration::from_millis(500))
                .is_ok()
        {
            let _ = worker.join();
        }
        // A worker stuck on a frozen console is abandoned, never waited for.
        restore(true);
    }
}

// ---- Terminal ownership ----------------------------------------------------

static ARMED: AtomicBool = AtomicBool::new(false);
static SAVED_MODE: AtomicU32 = AtomicU32::new(0);
static SAVED_CODE_PAGE: AtomicU32 = AtomicU32::new(0);

/// Hands the terminal back exactly once, from whichever path gets here first.
fn restore(newline: bool) {
    if ARMED.swap(false, Ordering::SeqCst) {
        let lead = if newline { "\r\n" } else { "" };
        sys::write(&format!("\x1b[0m{lead}\x1b7\x1b[r\x1b8\x1b[?25h"));
        sys::restore_modes(
            SAVED_MODE.load(Ordering::SeqCst),
            SAVED_CODE_PAGE.load(Ordering::SeqCst),
        );
    }
}

fn write_frame(frame: &str) {
    if ARMED.load(Ordering::SeqCst) && !frame.is_empty() {
        sys::write(frame);
    }
}

/// A panic off the main thread does not end the server, so the panel stays;
/// its message scrolls below the header. A main-thread panic ends the process.
fn install_exit_guards() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if thread::current().name() == Some("main") {
            restore(true);
        }
        previous(info);
    }));
    sys::install_ctrl_handler();
}

fn run(receiver: Receiver<Event>, animate: bool, compact: bool, started: Instant) {
    // A real console window always gets the real console, however it was started.
    // Only output captured by another program falls back to plain text.
    let saved = if io::stdout().is_terminal() {
        sys::enable_vt()
    } else {
        None
    };
    let Some((mode, code_page)) = saved else {
        run_plain(receiver);
        return;
    };
    SAVED_MODE.store(mode, Ordering::SeqCst);
    SAVED_CODE_PAGE.store(code_page, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    install_exit_guards();
    let motion = animate && std::env::var_os("CRUCYSIAN_REDUCED_MOTION").is_none();
    let rich =
        std::env::var_os("WT_SESSION").is_some() || std::env::var_os("TERM_PROGRAM").is_some();
    let mut ui = Ui::new(sys::window_size(), motion, compact, rich, started, seed());
    write_frame(&ui.open());
    'render: loop {
        let wait = ui.next_wait();
        match receiver.recv_timeout(wait) {
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(event) => {
                ui.handle(event);
                while let Ok(next) = receiver.try_recv() {
                    if matches!(next, Event::Stop) {
                        break 'render;
                    }
                    ui.handle(next);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        ui.poll_size(sys::window_size());
        write_frame(&ui.frame(Instant::now()));
    }
    write_frame(&ui.close());
    restore(false);
}

fn seed() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9E37_79B9, |d| d.subsec_nanos() | 1)
}

// ---- Plain fallback --------------------------------------------------------

fn run_plain(receiver: Receiver<Event>) {
    let print = |line: String| {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    print(format!("{WORDMARK}  |  {BYLINE}"));
    let mut watch: Option<Listeners> = None;
    loop {
        let event = if watch.is_some() {
            receiver.recv_timeout(Duration::from_millis(250))
        } else {
            receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match event {
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Event::Watch(listeners)) => {
                print("  [ .. ] Opening the listeners".to_owned());
                watch = Some(listeners);
            }
            Ok(event) => {
                if let Some(line) = plain_line(&event) {
                    print(line);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(listeners) = watch.as_ref().filter(|l| l.flag.load(Ordering::Relaxed)) {
            print("  [ OK ] Listeners online".to_owned());
            print(format!("         {}", listeners.line()));
            watch = None;
        }
    }
}

fn plain_line(event: &Event) -> Option<String> {
    Some(match event {
        Event::Stage(_, text) | Event::Stopping(_, text) => format!("  [ .. ] {}", clean(text)),
        Event::Complete(_, text) => format!("  [ OK ] {}", clean(text)),
        Event::Error(text) => format!("  [ !  ] {}", clean(text)),
        Event::Detail(text) | Event::Notice(text) => format!("         {}", clean(text)),
        Event::Field(..) | Event::Watch(_) | Event::Stop => return None,
    })
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

// ---- Colour ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
struct Rgb(u8, u8, u8);

const BLACK: Rgb = Rgb(0, 0, 0);
/// The usual terminal black; the sky is added over it so its edges vanish.
const NIGHT: Rgb = Rgb(12, 12, 12);
const WHITE_HOT: Rgb = Rgb(255, 250, 235);
const SLATE: Rgb = Rgb(92, 110, 150);
const LABEL: Rgb = Rgb(112, 134, 180);
const VALUE: Rgb = Rgb(222, 232, 250);
const FAINT: Rgb = Rgb(58, 68, 100);
const CYAN: Rgb = Rgb(110, 214, 240);
const GREEN: Rgb = Rgb(118, 232, 170);
const AMBER: Rgb = Rgb(255, 190, 96);
const RED: Rgb = Rgb(255, 112, 118);
const GOLD: Rgb = Rgb(255, 214, 150);

/// Deep-space blue, through violet and rose, to a warm star.
const SPECTRUM: [Rgb; 6] = [
    Rgb(62, 132, 255),
    Rgb(84, 104, 255),
    Rgb(136, 88, 255),
    Rgb(202, 86, 224),
    Rgb(255, 112, 150),
    Rgb(255, 190, 104),
];

fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
    Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn scale(c: Rgb, k: f32) -> Rgb {
    let mix = |v: u8| (f32::from(v) * k).clamp(0.0, 255.0) as u8;
    Rgb(mix(c.0), mix(c.1), mix(c.2))
}

fn add(a: Rgb, b: Rgb) -> Rgb {
    Rgb(
        a.0.saturating_add(b.0),
        a.1.saturating_add(b.1),
        a.2.saturating_add(b.2),
    )
}

fn spectrum(t: f32) -> Rgb {
    let pos = t.clamp(0.0, 1.0) * (SPECTRUM.len() - 1) as f32;
    let index = (pos as usize).min(SPECTRUM.len() - 2);
    lerp(SPECTRUM[index], SPECTRUM[index + 1], pos - index as f32)
}

fn smooth(a: f32, b: f32, t: f32) -> f32 {
    let x = ((t - a) / (b - a)).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn hash(a: u32, b: u32) -> f32 {
    let mut x = a.wrapping_mul(0x9E37_79B1) ^ b.wrapping_mul(0x85EB_CA77);
    x ^= x >> 15;
    x = x.wrapping_mul(0xC2B2_AE3D);
    x ^= x >> 13;
    (x & 0xFFFF) as f32 / 65535.0
}

/// Smooth value noise for the nebula.
fn noise(x: f32, y: f32, seed: u32) -> f32 {
    let (xi, yi) = (x.floor(), y.floor());
    let (fx, fy) = (smooth(0.0, 1.0, x - xi), smooth(0.0, 1.0, y - yi));
    let at = |dx: f32, dy: f32| hash((xi + dx) as i32 as u32 ^ seed, (yi + dy) as i32 as u32);
    let top = at(0.0, 0.0) + (at(1.0, 0.0) - at(0.0, 0.0)) * fx;
    let bottom = at(0.0, 1.0) + (at(1.0, 1.0) - at(0.0, 1.0)) * fx;
    top + (bottom - top) * fy
}

// ---- Letterforms -----------------------------------------------------------

/// Hand-cut letterforms, one pixel per half a character cell: stems two columns
/// wide, caps ten pixels, x-height eight, rows separated by `/`.
fn big_glyph(c: char) -> &'static str {
    match c {
        'A' => ".###./#####/##.##/##.##/##.##/#####/#####/##.##/##.##/##.##",
        'B' => "####./#####/##.##/##.##/####./####./##.##/##.##/#####/####.",
        'C' => ".####/#####/##.../##.../##.../##.../##.../##.../#####/.####",
        'D' => "####./#####/##.##/##.##/##.##/##.##/##.##/##.##/#####/####.",
        'E' => "####/####/##../##../###./###./##../##../####/####",
        'F' => "####/####/##../##../###./###./##../##../##../##..",
        'G' => ".####/#####/##.../##.../##.##/##.##/##.##/##.##/#####/.####",
        'H' => "##.##/##.##/##.##/##.##/#####/#####/##.##/##.##/##.##/##.##",
        'I' => "##/##/##/##/##/##/##/##/##/##",
        'J' => "..##/..##/..##/..##/..##/..##/..##/..##/####/###.",
        'K' => "##.##/##.##/##.##/####./###./###./####./##.##/##.##/##.##",
        'L' => "##../##../##../##../##../##../##../##../####/####",
        'M' => "##...##/###.###/#######/##.#.##/##.#.##/##...##/##...##/##...##/##...##/##...##",
        'N' => "##..##/##..##/###.##/###.##/######/######/##.###/##.###/##..##/##..##",
        'O' => ".###./#####/##.##/##.##/##.##/##.##/##.##/##.##/#####/.###.",
        'P' => "####./#####/##.##/##.##/#####/####./##.../##.../##.../##...",
        'Q' => ".###./#####/##.##/##.##/##.##/##.##/##.##/####./#####/.##.#",
        'R' => "####./#####/##.##/##.##/#####/####./####./##.##/##.##/##.##",
        'S' => ".###/####/##../##../###./.###/..##/..##/####/###.",
        'T' => "######/######/..##../..##../..##../..##../..##../..##../..##../..##..",
        'U' => "##.##/##.##/##.##/##.##/##.##/##.##/##.##/##.##/#####/.###.",
        'V' => "##.##/##.##/##.##/##.##/##.##/##.##/#####/.###./.###./..#..",
        'W' => "##...##/##...##/##...##/##...##/##...##/##.#.##/##.#.##/#######/###.###/##...##",
        'X' => "##.##/##.##/##.##/#####/.###./.###./#####/##.##/##.##/##.##",
        'Y' => "##..##/##..##/##..##/######/.####./..##../..##../..##../..##../..##..",
        'Z' => "#####/#####/...##/...##/..##./.##../##.../##.../#####/#####",
        'a' => "//####./#####/...##/.####/#####/##.##/#####/.####",
        'b' => "##.../##.../####./#####/##.##/##.##/##.##/##.##/#####/####.",
        'c' => "//.###/####/##../##../##../##../####/.###",
        'd' => "...##/...##/.####/#####/##.##/##.##/##.##/##.##/#####/.####",
        'e' => "//.###./#####/##.##/#####/#####/##.../#####/.####",
        'f' => "..##/.###/.##./.##./####/####/.##./.##./.##./.##.",
        'g' => "//.####/#####/##.##/##.##/##.##/##.##/#####/.####/...##/####.",
        'h' => "##.../##.../####./#####/##.##/##.##/##.##/##.##/##.##/##.##",
        'i' => "##/../##/##/##/##/##/##/##/##",
        'j' => "..##/..../..##/..##/..##/..##/..##/..##/..##/..##/..##/###.",
        'k' => "##.../##.../##.##/##.##/####./###./###./####./##.##/##.##",
        'l' => "##/##/##/##/##/##/##/##/##/##",
        'm' => "//######./#######/##.#.##/##.#.##/##.#.##/##.#.##/##.#.##/##.#.##",
        'n' => "//####./#####/##.##/##.##/##.##/##.##/##.##/##.##",
        'o' => "//.###./#####/##.##/##.##/##.##/##.##/#####/.###.",
        'p' => "//####./#####/##.##/##.##/##.##/##.##/#####/####./##.../##...",
        'q' => "//.####/#####/##.##/##.##/##.##/##.##/#####/.####/...##/...##",
        'r' => "//##.#/####/###./##../##../##../##../##..",
        's' => "//.###/####/##../###./.###/..##/####/###.",
        't' => ".##./.##./####/####/.##./.##./.##./.##./.###/..##",
        'u' => "//##.##/##.##/##.##/##.##/##.##/##.##/#####/.####",
        'v' => "//##.##/##.##/##.##/##.##/#####/.###./.###./..#..",
        'w' => "//##...##/##...##/##.#.##/##.#.##/##.#.##/#######/###.###/##...##",
        'x' => "//##.##/##.##/#####/.###./.###./#####/##.##/##.##",
        'y' => "//##.##/##.##/##.##/##.##/##.##/##.##/#####/.####/...##/####.",
        'z' => "//#####/#####/...##/..##./.##../##.../#####/#####",
        '.' => "////////##/##",
        '-' => "////####/####",
        _ => ".",
    }
}

/// The small companion face. Letters it lacks fall back to spaced plain text.
fn small_glyph(c: char) -> Option<&'static str> {
    Some(match c {
        'E' => "###/#../##./#../#../###",
        'a' => "//###/..#/#.#/###",
        'b' => "#../#../##./#.#/#.#/##.",
        'i' => "#/./#/#/#/#",
        'l' => "#/#/#/#/#/#",
        'n' => "//##./#.#/#.#/#.#",
        's' => "//###/#../..#/###",
        'y' => "//#.#/#.#/#.#/.##/..#/##.",
        ' ' => ".",
        _ => return None,
    })
}

struct Bitmap {
    width: usize,
    height: usize,
    ink: Vec<bool>,
}

impl Bitmap {
    /// Sets a line of text; `stretch` widens and heightens every pixel by 3:2.
    fn text(text: &str, glyph: impl Fn(char) -> &'static str, gap: usize, stretch: bool) -> Self {
        let span = |n: usize| if stretch { (n * 3).div_ceil(2) } else { n };
        let glyphs: Vec<Vec<&str>> = text
            .chars()
            .map(|c| glyph(c).split('/').collect())
            .collect();
        let rows = glyphs.iter().map(Vec::len).max().unwrap_or(0);
        let mut columns: Vec<Vec<bool>> = Vec::new();
        for (index, rows_of) in glyphs.iter().enumerate() {
            let wide = rows_of.iter().map(|r| r.len()).max().unwrap_or(0);
            for x in 0..wide {
                let column: Vec<bool> = (0..rows)
                    .map(|y| {
                        rows_of
                            .get(y)
                            .and_then(|r| r.as_bytes().get(x))
                            .is_some_and(|b| *b == b'#')
                    })
                    .collect();
                for _ in 0..span(x + 1) - span(x) {
                    columns.push(column.clone());
                }
            }
            if index + 1 < glyphs.len() {
                for _ in 0..gap {
                    columns.push(vec![false; rows]);
                }
            }
        }
        let height = span(rows);
        let width = columns.len();
        let mut ink = vec![false; width * height];
        for (x, column) in columns.iter().enumerate() {
            for y in 0..rows {
                if column[y] {
                    for row in span(y)..span(y + 1) {
                        ink[row * width + x] = true;
                    }
                }
            }
        }
        Self { width, height, ink }
    }
    fn at(&self, x: isize, y: isize) -> bool {
        x >= 0
            && y >= 0
            && (x as usize) < self.width
            && (y as usize) < self.height
            && self.ink[y as usize * self.width + x as usize]
    }
}

fn wordmark_lines(stacked: bool) -> Vec<String> {
    match (stacked, WORDMARK.rsplit_once(' ')) {
        (true, Some((first, second))) => vec![first.to_owned(), second.to_owned()],
        _ => vec![WORDMARK.to_owned()],
    }
}

fn small_byline() -> Option<Bitmap> {
    BYLINE
        .chars()
        .all(|c| small_glyph(c).is_some())
        .then(|| Bitmap::text(BYLINE, |c| small_glyph(c).unwrap_or("."), 1, false))
}

// ---- Layout ----------------------------------------------------------------

#[derive(Clone, Copy)]
struct Tier {
    stretch: bool,
    stacked: bool,
}

const PANEL_SLOTS: usize = 8;
const PANEL_CELL: usize = 26;
const LABEL_WIDTH: usize = 7;

/// Rows, in order, of the pinned header.
struct Layout {
    cols: usize,
    rows: usize,
    byline_row: usize,
    byline_rows: usize,
    horizon_row: usize,
    panel_row: usize,
    panel_columns: usize,
    notice_row: usize,
    notice_rows: usize,
    header_rows: usize,
    content: usize,
    margin: usize,
    tier: Tier,
}

impl Layout {
    /// Picks the largest arrangement that leaves room for the log below it.
    fn fit(cols: usize, rows: usize) -> Option<Self> {
        let tiers = [
            Tier {
                stretch: true,
                stacked: false,
            },
            Tier {
                stretch: false,
                stacked: false,
            },
            Tier {
                stretch: false,
                stacked: true,
            },
        ];
        tiers
            .iter()
            .find_map(|tier| Self::with_tier(*tier, cols, rows))
    }
    fn with_tier(tier: Tier, cols: usize, rows: usize) -> Option<Self> {
        let lines = wordmark_lines(tier.stacked);
        let bitmaps: Vec<Bitmap> = lines
            .iter()
            .map(|line| Bitmap::text(line, big_glyph, 1, tier.stretch))
            .collect();
        let art_width = bitmaps.iter().map(|b| b.width).max().unwrap_or(0) + 1;
        let art_pixels: usize = bitmaps.iter().map(|b| b.height + 1).sum();
        let art_rows = art_pixels.div_ceil(2);
        if art_width > cols.saturating_sub(1) || cols < 52 {
            return None;
        }
        let content = art_width.max(52).min(cols - 2);
        let panel_columns = (content / PANEL_CELL).clamp(1, 4);
        let panel_lines = PANEL_SLOTS.div_ceil(panel_columns);
        let notice_rows = if content < 66 { 2 } else { 1 };
        let tall = rows >= 28 && small_byline().is_some_and(|b| b.width + 2 <= cols);
        let byline_rows = if tall {
            small_byline().map_or(1, |b| b.height.div_ceil(2))
        } else {
            1
        };
        let byline_row = 1 + art_rows;
        let horizon_row = byline_row + byline_rows;
        let panel_row = horizon_row + 3;
        let notice_row = panel_row + 1 + panel_lines;
        let header_rows = notice_row + notice_rows;
        (rows >= header_rows + MIN_LOG_ROWS).then_some(Self {
            cols,
            rows,
            byline_row,
            byline_rows,
            horizon_row,
            panel_row,
            panel_columns,
            notice_row,
            notice_rows,
            header_rows,
            content,
            margin: (cols - content) / 2,
            tier,
        })
    }
}

// ---- Scene -----------------------------------------------------------------

const EMPTY: u8 = 0;
const INK: u8 = 1;
const SHADOW: u8 = 2;
const GILT: u8 = 3;

struct Star {
    x: f32,
    row: usize,
    speed: f32,
    bright: f32,
    phase: f32,
    twinkles: bool,
}

/// Everything about the header image that only changes when the window does.
struct Scene {
    width: usize,
    height: usize,
    nebula: Vec<Rgb>,
    rim: Vec<Rgb>,
    kind: Vec<u8>,
    color: Vec<Rgb>,
    order: Vec<f32>,
    art_span: f32,
    art_left: f32,
    pixel_byline: bool,
    stars: Vec<Star>,
}

impl Scene {
    fn build(layout: &Layout, seed: u32) -> Self {
        let width = layout.cols;
        let height = layout.header_rows * 2;
        let mut scene = Self {
            width,
            height,
            nebula: vec![BLACK; width * height],
            rim: vec![BLACK; width * height],
            kind: vec![EMPTY; width * height],
            color: vec![BLACK; width * height],
            order: vec![0.0; width * height],
            art_span: 0.0,
            art_left: 0.0,
            pixel_byline: false,
            stars: Vec::new(),
        };
        scene.paint_sky(layout, seed);
        scene.paint_wordmark(layout, seed);
        scene.paint_byline(layout, seed);
        scene.scatter_stars(layout, seed);
        scene
    }
    /// The nebula and a planet limb catching the first light of its star.
    fn paint_sky(&mut self, layout: &Layout, seed: u32) {
        let w = self.width as f32;
        let apex = layout.horizon_row as f32 * 2.0 + 0.6;
        let drop = 5.0f32;
        let radius = (w / 2.0).powi(2) / (2.0 * drop) + drop / 2.0;
        let (center_x, center_y) = (w / 2.0, apex + radius);
        let sun_x = w * 0.70;
        for y in 0..self.height {
            for x in 0..self.width {
                let (fx, fy) = (x as f32, y as f32);
                let edge = ((fx - center_x).powi(2) + (fy - center_y).powi(2)).sqrt() - radius;
                let index = y * self.width + x;
                let sun = (-((fx - sun_x) / (w * 0.26)).powi(2)).exp();
                if edge > 0.0 {
                    let cloud = noise(fx / 17.0, fy / 7.0, seed) * 0.65
                        + noise(fx / 6.0, fy / 3.0, seed ^ 0x51) * 0.35;
                    let density = smooth(0.34, 0.92, cloud);
                    let across = fx / w;
                    let tint = lerp(
                        lerp(Rgb(14, 30, 92), Rgb(62, 22, 112), across * 1.7),
                        Rgb(116, 44, 66),
                        (across - 0.55) * 2.2,
                    );
                    let glow = scale(Rgb(92, 46, 34), sun * (-edge / 13.0).exp());
                    self.nebula[index] = add(scale(tint, density * 0.62), glow);
                    let haze = (-edge / 2.2).exp();
                    let line = (-edge / 0.9).exp();
                    let light = lerp(Rgb(86, 158, 255), WHITE_HOT, sun * sun);
                    self.rim[index] = add(
                        scale(
                            lerp(Rgb(40, 96, 220), Rgb(255, 150, 86), sun),
                            haze * (0.28 + sun * 0.5),
                        ),
                        scale(light, line * (0.42 + sun * 0.58)),
                    );
                } else {
                    let depth = -edge;
                    let line = (-depth / 0.9).exp();
                    let air = (-depth / 3.2).exp();
                    let light = lerp(Rgb(86, 158, 255), WHITE_HOT, sun * sun);
                    let brightness = line * (0.42 + sun * 0.58) + air * 0.20;
                    self.rim[index] = add(scale(light, brightness), scale(Rgb(10, 16, 40), air));
                }
            }
        }
    }
    fn paint_wordmark(&mut self, layout: &Layout, seed: u32) {
        let lines = wordmark_lines(layout.tier.stacked);
        let mut top = 2isize;
        for line in lines {
            let art = Bitmap::text(&line, big_glyph, 1, layout.tier.stretch);
            let left = ((self.width - art.width.min(self.width)) / 2) as isize;
            self.art_span = self.art_span.max(art.width as f32);
            self.art_left = left as f32;
            for y in -1..=art.height as isize {
                for x in -1..=art.width as isize {
                    let (px, py) = (left + x, top + y);
                    if px < 0 || py < 0 || px as usize >= self.width || py as usize >= self.height {
                        continue;
                    }
                    let index = py as usize * self.width + px as usize;
                    let along = x as f32 / art.width as f32;
                    let down = y as f32 / art.height as f32;
                    let reveal =
                        x as f32 + hash(px as u32 ^ seed, py as u32) * 7.0 + y as f32 * 0.4;
                    if art.at(x, y) {
                        // Brushed metal: bright crown, dark waist, lifted foot.
                        let sheen = 1.25
                            - down * 0.25
                            - smooth(0.44, 0.60, down) * (1.0 - smooth(0.60, 0.95, down)) * 0.22;
                        let mut c = scale(spectrum(along), sheen);
                        if !art.at(x, y - 1) {
                            c = lerp(c, WHITE_HOT, 0.42);
                        }
                        if !art.at(x, y + 1) {
                            c = scale(c, 0.86);
                        }
                        self.kind[index] = INK;
                        self.color[index] = c;
                        self.order[index] = reveal;
                    } else if art.at(x - 1, y - 1) {
                        self.kind[index] = SHADOW;
                        self.color[index] = scale(spectrum(along), 0.11);
                        self.order[index] = reveal;
                    }
                }
            }
            top += art.height as isize + 1;
        }
    }
    /// Sets the byline as tiny pixel art when there is room for it.
    fn paint_byline(&mut self, layout: &Layout, seed: u32) {
        if layout.byline_rows < 2 {
            return;
        }
        let Some(art) = small_byline() else { return };
        self.pixel_byline = true;
        let left = (self.width - art.width) / 2;
        let top = layout.byline_row * 2;
        for y in 0..art.height {
            for x in 0..art.width {
                if art.at(x as isize, y as isize) {
                    let index = (top + y) * self.width + left + x;
                    self.kind[index] = GILT;
                    self.color[index] = lerp(GOLD, Rgb(255, 150, 120), x as f32 / art.width as f32);
                    self.order[index] = x as f32 * 1.8 + hash(index as u32, seed) * 4.0;
                }
            }
        }
    }
    fn scatter_stars(&mut self, layout: &Layout, seed: u32) {
        let sky_rows = layout.horizon_row.saturating_sub(1).max(1);
        let count = self.width * sky_rows / 20;
        for i in 0..count as u32 {
            let bright = hash(i, seed ^ 3).powi(2);
            self.stars.push(Star {
                x: hash(i, seed) * self.width as f32,
                row: (hash(i, seed ^ 1) * sky_rows as f32) as usize % sky_rows,
                speed: 0.25 + bright * 1.1,
                bright,
                phase: hash(i, seed ^ 7) * std::f32::consts::TAU,
                twinkles: i % 6 == 0,
            });
        }
    }
}

// ---- Cell grid -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
struct Cell {
    ch: char,
    fg: Rgb,
    bg: Option<Rgb>,
}

const BLANK: Cell = Cell {
    ch: ' ',
    fg: BLACK,
    bg: None,
};

/// Colours this dark use the terminal's own background, so the header melts
/// into the window and keeps acrylic or a themed background intact.
fn background(c: Rgb) -> Option<Rgb> {
    (u16::from(c.0) + u16::from(c.1) + u16::from(c.2) > 42).then_some(c)
}

fn half_block(top: Rgb, bottom: Rgb) -> Cell {
    match (background(top), background(bottom)) {
        (None, None) => BLANK,
        (Some(t), None) => Cell {
            ch: '▀',
            fg: t,
            bg: None,
        },
        (None, Some(b)) => Cell {
            ch: '▄',
            fg: b,
            bg: None,
        },
        (Some(t), Some(b)) if t == b => Cell {
            ch: ' ',
            fg: BLACK,
            bg: Some(t),
        },
        (Some(t), Some(b)) => Cell {
            ch: '▀',
            fg: t,
            bg: Some(b),
        },
    }
}

/// Emits only what changed, in as few escape sequences as it can.
fn diff_cells(grid: &[Cell], previous: &mut Vec<Cell>, cols: usize, out: &mut String) {
    previous.resize(grid.len(), Cell { ch: '\0', ..BLANK });
    let mut cursor = None;
    let mut fg = None;
    let mut bg = None;
    let start = out.len();
    for (index, cell) in grid.iter().enumerate() {
        if previous[index] == *cell {
            continue;
        }
        previous[index] = *cell;
        let at = (index / cols, index % cols);
        if cursor != Some(at) {
            let _ = write!(out, "\x1b[{};{}H", at.0 + 1, at.1 + 1);
        }
        if cell.ch != ' ' && fg != Some(cell.fg) {
            let Rgb(r, g, b) = cell.fg;
            let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
            fg = Some(cell.fg);
        }
        if bg != Some(cell.bg) {
            match cell.bg {
                Some(Rgb(r, g, b)) => {
                    let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
                }
                None => out.push_str("\x1b[49m"),
            }
            bg = Some(cell.bg);
        }
        out.push(cell.ch);
        cursor = Some((at.0, at.1 + 1));
    }
    if out.len() > start {
        // Save and restore keep the log cursor where other writers expect it.
        out.insert_str(start, "\x1b7");
        out.push_str("\x1b[0m\x1b8");
    }
}

// ---- Log lines -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Done,
    Failed,
    Unfinished,
    Info,
}

#[derive(Clone)]
struct LogLine {
    kind: Kind,
    text: String,
    elapsed: Option<Duration>,
}

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f32();
    if seconds < 1.0 {
        format!("{} ms", elapsed.as_millis())
    } else if seconds < 60.0 {
        format!("{seconds:.1} s")
    } else {
        format!("{}m {:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
    }
}

fn format_clock(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn sgr(out: &mut String, Rgb(r, g, b): Rgb) {
    let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
}

fn fit_text(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Breaks at spaces so long messages stay readable at any width.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("starts with one line");
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width.max(1) {
            lines.push(word.to_owned());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines
}

// ---- The UI state machine --------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Booting,
    Binding,
    Online,
    Stopping,
    Offline,
    Fault,
}

struct Active {
    text: String,
    since: Instant,
}

struct Reveal {
    text: String,
    since: Instant,
}

struct Glyphs {
    ok: char,
    fail: char,
    open: char,
    warn: char,
    spinner: &'static [char],
    spark: Option<&'static [char]>,
    bright_star: char,
}

const RICH_GLYPHS: Glyphs = Glyphs {
    ok: '✓',
    fail: '✗',
    open: '○',
    warn: '▲',
    spinner: &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'],
    spark: Some(&['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']),
    bright_star: '✦',
};
// Characters every console font carries, for the legacy Windows console host.
const SAFE_GLYPHS: Glyphs = Glyphs {
    ok: '√',
    fail: 'x',
    open: 'o',
    warn: '!',
    spinner: &['|', '/', '-', '\\'],
    spark: None,
    bright_star: '*',
};

struct Ui {
    started: Instant,
    motion: bool,
    compact: bool,
    glyphs: &'static Glyphs,
    seed: u32,
    cols: usize,
    rows: usize,
    pending_size: Option<(usize, usize)>,
    layout: Option<Layout>,
    scene: Option<Scene>,
    grid: Vec<Cell>,
    previous: Vec<Cell>,
    reopen: String,
    log: String,
    history: Vec<LogLine>,
    active: Option<Active>,
    status: Status,
    notice: Option<String>,
    build: Option<Reveal>,
    data: Option<Reveal>,
    game: Option<Reveal>,
    lan: Option<Reveal>,
    watch: Option<Listeners>,
    online_since: Option<Instant>,
    frozen_uptime: Option<u64>,
    limit: Option<Duration>,
    pulses: Vec<Instant>,
    travel: f32,
    drift: f32,
    last_frame: f32,
    usage: Usage,
}

/// Process CPU and memory, sampled at most once a second.
struct Usage {
    last_sample: Option<(Instant, u64)>,
    cores: f32,
    cpu: Option<f32>,
    memory: Option<u64>,
    history: [f32; 8],
}

impl Usage {
    fn sample(&mut self, now: Instant) {
        if self
            .last_sample
            .is_some_and(|(at, _)| now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        let Some((busy, memory)) = sys::process_usage() else {
            return;
        };
        self.memory = Some(memory);
        if let Some((at, before)) = self.last_sample {
            let wall = now.duration_since(at).as_secs_f32().max(0.001);
            let percent =
                busy.saturating_sub(before) as f32 / 10_000_000.0 / wall / self.cores * 100.0;
            self.cpu = Some(percent);
            self.history.rotate_left(1);
            self.history[self.history.len() - 1] = percent;
        }
        self.last_sample = Some((now, busy));
    }
}

impl Ui {
    fn new(
        size: (usize, usize),
        motion: bool,
        compact: bool,
        rich: bool,
        started: Instant,
        seed: u32,
    ) -> Self {
        let mut ui = Self {
            started,
            motion,
            compact,
            glyphs: if rich { &RICH_GLYPHS } else { &SAFE_GLYPHS },
            seed,
            cols: size.0,
            rows: size.1,
            pending_size: None,
            layout: None,
            scene: None,
            grid: Vec::new(),
            previous: Vec::new(),
            reopen: String::new(),
            log: String::new(),
            history: Vec::new(),
            active: None,
            status: Status::Booting,
            notice: None,
            build: None,
            data: None,
            game: None,
            lan: None,
            watch: None,
            online_since: None,
            frozen_uptime: None,
            limit: None,
            pulses: Vec::new(),
            travel: 0.0,
            drift: 0.0,
            last_frame: 0.0,
            usage: Usage {
                last_sample: None,
                cores: thread::available_parallelism().map_or(1.0, |n| n.get() as f32),
                cpu: None,
                memory: None,
                history: [0.0; 8],
            },
        };
        ui.arrange();
        ui
    }
    fn arrange(&mut self) {
        self.layout = if self.compact {
            None
        } else {
            Layout::fit(self.cols, self.rows)
        };
        self.scene = self.layout.as_ref().map(|l| Scene::build(l, self.seed));
        self.previous.clear();
    }
    /// The first write: claims the screen, or prints a modest title when compact.
    fn open(&mut self) -> String {
        let mut out = String::from("\x1b[?25l");
        match &self.layout {
            Some(layout) => {
                let top = layout.header_rows + 1;
                let _ = write!(out, "\x1b[2J\x1b[{top};{}r\x1b[{top};1H", layout.rows);
            }
            None => out.push_str(&self.modest_title()),
        }
        out
    }
    /// The narrow-window and `--check` title: stacked art, or gradient text.
    fn modest_title(&self) -> String {
        let mut out = String::new();
        let lines = wordmark_lines(true);
        let bitmaps: Vec<Bitmap> = lines
            .iter()
            .map(|l| Bitmap::text(l, big_glyph, 1, false))
            .collect();
        let widest = bitmaps.iter().map(|b| b.width).max().unwrap_or(0);
        if !self.compact && widest + 2 <= self.cols && self.rows >= 18 {
            let pad = " ".repeat((self.cols - widest) / 2);
            for art in &bitmaps {
                for row in (0..art.height).step_by(2) {
                    out.push_str(&pad);
                    for x in 0..art.width {
                        let c = spectrum(x as f32 / art.width as f32);
                        let top = art.at(x as isize, row as isize);
                        let bottom = art.at(x as isize, row as isize + 1);
                        let ch = match (top, bottom) {
                            (true, true) => '█',
                            (true, false) => '▀',
                            (false, true) => '▄',
                            (false, false) => ' ',
                        };
                        sgr(&mut out, c);
                        out.push(ch);
                    }
                    out.push_str("\x1b[0m\r\n");
                }
            }
        } else {
            out.push_str("\r\n  \x1b[1m");
            let count = WORDMARK.chars().count().max(1) as f32;
            for (i, ch) in WORDMARK.chars().enumerate() {
                sgr(&mut out, spectrum(i as f32 / count));
                out.push(ch);
            }
            out.push_str("\x1b[22m");
        }
        if out.ends_with("\r\n") {
            out.push_str(&" ".repeat(self.cols.saturating_sub(BYLINE.len()) / 2));
        } else {
            sgr(&mut out, FAINT);
            out.push_str("  |  ");
        }
        sgr(&mut out, GOLD);
        out.push_str(BYLINE);
        out.push_str("\x1b[0m\r\n\r\n");
        out
    }
    fn poll_size(&mut self, size: (usize, usize)) {
        if size == (self.cols, self.rows) {
            self.pending_size = None;
        } else if self.pending_size == Some(size) {
            // Stable across two polls: the drag is over, so lay out once.
            self.pending_size = None;
            (self.cols, self.rows) = size;
            let was_pinned = self.layout.is_some();
            self.arrange();
            if !was_pinned && self.layout.is_none() {
                return;
            }
            let mut reopen = String::from(if was_pinned {
                "\x1b[r\x1b[2J\x1b[H"
            } else {
                ""
            });
            reopen.push_str(&self.open());
            self.reopen = reopen;
            for line in self.history.clone() {
                self.emit(&line);
            }
        } else {
            self.pending_size = Some(size);
        }
    }
    fn elapsed(&self, now: Instant) -> f32 {
        if self.motion {
            now.duration_since(self.started).as_secs_f32()
        } else {
            1000.0
        }
    }
    /// True while something on screen is really moving.
    fn animating(&self, now: Instant) -> bool {
        if !self.motion {
            return false;
        }
        let t = self.elapsed(now);
        let fresh = |r: &Option<Reveal>| {
            r.as_ref()
                .is_some_and(|r| now.duration_since(r.since).as_secs_f32() < DECODE)
        };
        t < INTRO_END
            || self.active.is_some()
            || self.pulses.iter().any(|p| now.duration_since(*p) < SETTLE)
            || fresh(&self.build)
            || fresh(&self.data)
            || fresh(&self.game)
            || fresh(&self.lan)
    }
    fn next_wait(&self) -> Duration {
        let now = Instant::now();
        if !self.animating(now) {
            // The flag must still be watched by the idle path.
            return IDLE_TICK;
        }
        if self.elapsed(now) < INTRO_END
            || self.pulses.iter().any(|p| now.duration_since(*p) < SETTLE)
        {
            INTRO_FRAME
        } else {
            HOLD_FRAME
        }
    }
    fn handle(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::Stage(at, text) => self.begin_stage(at, text),
            Event::Stopping(at, text) => {
                if let Some(since) = self.online_since {
                    self.frozen_uptime = Some(at.duration_since(since).as_secs());
                }
                self.watch = None;
                self.status = Status::Stopping;
                self.begin_stage(at, text);
            }
            Event::Complete(at, text) => self.finish_stage(at, text),
            Event::Error(text) => {
                self.active = None;
                self.status = Status::Fault;
                self.commit(LogLine {
                    kind: Kind::Failed,
                    text: clean(&text),
                    elapsed: None,
                });
            }
            Event::Detail(text) => {
                self.commit(LogLine {
                    kind: Kind::Info,
                    text: clean(&text),
                    elapsed: None,
                });
            }
            Event::Notice(text) => {
                let text = clean(&text);
                // The panel's notice row holds one or two lines; a question the
                // server waits on must be readable in full, so the log carries
                // all of it, wrapped.
                self.commit(LogLine {
                    kind: Kind::Unfinished,
                    text: text.clone(),
                    elapsed: None,
                });
                self.notice = Some(text);
            }
            Event::Field(field, value) => {
                let reveal = Some(Reveal {
                    text: clean(&value),
                    since: now,
                });
                match field {
                    Field::Build => self.build = reveal,
                    Field::Data => self.data = reveal,
                }
            }
            Event::Watch(listeners) => {
                self.status = Status::Binding;
                self.begin_stage(now, "Opening the listeners".to_owned());
                self.watch = Some(listeners);
            }
            Event::Stop => {}
        }
    }
    fn begin_stage(&mut self, at: Instant, text: String) {
        // The server only moves on after a stage has succeeded.
        if let Some(active) = self.active.take() {
            self.commit(LogLine {
                kind: Kind::Done,
                text: active.text,
                elapsed: Some(at.duration_since(active.since)),
            });
            self.pulses.push(at);
        }
        self.active = Some(Active {
            text: clean(&text),
            since: at,
        });
    }
    fn finish_stage(&mut self, at: Instant, text: String) {
        let elapsed = self.active.take().map(|a| at.duration_since(a.since));
        self.commit(LogLine {
            kind: Kind::Done,
            text: clean(&text),
            elapsed,
        });
        self.pulses.push(at);
    }
    fn commit(&mut self, line: LogLine) {
        self.emit(&line);
        if self.history.len() == HISTORY {
            self.history.remove(0);
        }
        self.history.push(line);
    }
    fn log_margin(&self) -> usize {
        self.layout.as_ref().map_or(2, |l| l.margin)
    }
    fn log_width(&self) -> usize {
        self.layout
            .as_ref()
            .map_or(self.cols.saturating_sub(4), |l| l.content)
    }
    /// Writes one finished line where the spinner stood, then moves on.
    fn emit(&mut self, line: &LogLine) {
        let pad = " ".repeat(self.log_margin());
        let width = self.log_width();
        let (mark, color, text_color) = match line.kind {
            Kind::Done => (self.glyphs.ok, GREEN, VALUE),
            Kind::Failed => (self.glyphs.fail, RED, RED),
            Kind::Unfinished => (self.glyphs.open, AMBER, LABEL),
            Kind::Info => (' ', SLATE, LABEL),
        };
        let time = line.elapsed.map(format_elapsed);
        let reserve = time.as_ref().map_or(0, |t| t.chars().count() + 2);
        let wrapped = wrap_words(&line.text, width.saturating_sub(2 + reserve).max(10));
        let mut out = String::new();
        for (index, text) in wrapped.iter().enumerate() {
            out.push_str("\r\x1b[2K");
            out.push_str(&pad);
            sgr(&mut out, color);
            out.push(if index == 0 { mark } else { ' ' });
            out.push(' ');
            sgr(&mut out, text_color);
            out.push_str(text);
            if index == 0
                && let Some(time) = &time
            {
                let used = 2 + text.chars().count() + time.chars().count() + 2;
                sgr(&mut out, FAINT);
                out.push(' ');
                out.push_str(&"·".repeat(width.saturating_sub(used)));
                out.push(' ');
                sgr(&mut out, SLATE);
                out.push_str(time);
            }
            out.push_str("\x1b[0m\r\n");
        }
        self.log.push_str(&out);
    }
    fn spinner_line(&self, now: Instant) -> Option<String> {
        let active = self.active.as_ref()?;
        let t = now.duration_since(active.since).as_secs_f32();
        let pad = " ".repeat(self.log_margin());
        let width = self.log_width();
        let time = format_elapsed(now.duration_since(active.since));
        let text = fit_text(&active.text, width.saturating_sub(time.len() + 5).max(8));
        let mut out = String::from("\r\x1b[2K");
        out.push_str(&pad);
        sgr(&mut out, CYAN);
        if self.motion {
            let spin = self.glyphs.spinner;
            out.push(spin[(t * 12.0) as usize % spin.len()]);
        } else {
            out.push('-');
        }
        out.push(' ');
        let span = text.chars().count() as f32 + 14.0;
        let sweep = (t * 22.0) % span;
        for (i, ch) in text.chars().enumerate() {
            let near = if self.motion {
                (-((i as f32 - sweep) / 3.5).powi(2)).exp()
            } else {
                0.0
            };
            sgr(&mut out, lerp(LABEL, WHITE_HOT, near));
            out.push(ch);
        }
        sgr(&mut out, FAINT);
        let _ = write!(out, "  {time}");
        out.push_str("\x1b[0m\r");
        Some(out)
    }
    fn close(&mut self) -> String {
        let now = Instant::now();
        if let Some(active) = self.active.take() {
            // Exiting mid-stage means it did not finish; say so.
            let elapsed = now.duration_since(active.since);
            self.commit(LogLine {
                kind: Kind::Unfinished,
                text: format!("{} (did not finish)", active.text),
                elapsed: Some(elapsed),
            });
        }
        if self.status != Status::Fault {
            self.status = Status::Offline;
        }
        if let Some(since) = self.online_since
            && self.frozen_uptime.is_none()
        {
            self.frozen_uptime = Some(now.duration_since(since).as_secs());
        }
        self.motion = false;
        self.pulses.clear();
        self.frame(now)
    }
    fn poll_listeners(&mut self, now: Instant) {
        let up = self
            .watch
            .as_ref()
            .is_some_and(|w| w.flag.load(Ordering::Relaxed));
        if !up {
            return;
        }
        let Some(listeners) = self.watch.take() else {
            return;
        };
        self.finish_stage(now, "Listeners online".to_owned());
        if self.layout.is_none() {
            self.commit(LogLine {
                kind: Kind::Info,
                text: listeners.line(),
                elapsed: None,
            });
        }
        self.lan = Some(Reveal {
            text: listeners.lan().to_owned(),
            since: now,
        });
        self.game = Some(Reveal {
            text: listeners.game,
            since: now,
        });
        self.limit = listeners.limit;
        self.online_since = Some(now);
        self.status = Status::Online;
    }
    /// Composes one frame into a single string; the caller makes one write.
    fn frame(&mut self, now: Instant) -> String {
        self.poll_listeners(now);
        // A resize clears the screen, so that must reach the terminal before this
        // frame's full redraw. Later frames only send what changed, and anything
        // the clear erased after the redraw would stay blank.
        let mut out = std::mem::take(&mut self.reopen);
        if self.layout.is_some() && self.scene.is_some() {
            self.usage.sample(now);
            self.compose(now);
            if let Some(layout) = &self.layout {
                diff_cells(&self.grid, &mut self.previous, layout.cols, &mut out);
            }
        }
        out.push_str(&self.log);
        self.log.clear();
        if let Some(spinner) = self.spinner_line(now) {
            out.push_str(&spinner);
        }
        self.pulses.retain(|p| now.duration_since(*p) < SETTLE);
        out
    }
    fn compose(&mut self, now: Instant) {
        let (Some(layout), Some(scene)) = (&self.layout, &self.scene) else {
            return;
        };
        let t = self.elapsed(now);
        let animating = self.animating(now);
        let dt = (t - self.last_frame).clamp(0.0, 0.25);
        self.last_frame = t;
        // Dropping out of warp: stars stream past, then settle to a slow drift.
        let warp = 1.0 - smooth(0.0, 1.1, t);
        let warp_speed = warp * warp * 90.0;
        self.travel += warp_speed * dt;
        if animating {
            self.drift += dt * 0.9;
        }

        let nebula_fade = smooth(0.0, 0.8, t);
        let sun = smooth(0.7, 2.3, t);
        let front = smooth(0.2, 1.25, t) * (scene.art_span + 22.0) - 8.0;
        let gilt_front = smooth(1.15, 1.8, t) * 90.0 - 6.0;
        let glint = if !self.motion {
            None
        } else if t < 2.2 {
            Some(smooth(1.2, 2.2, t) * (scene.art_span + 30.0) - 15.0)
        } else if animating {
            let phase = ((t - 2.2) / 6.5).fract();
            (phase < 0.18).then(|| phase / 0.18 * (scene.art_span + 30.0) - 15.0)
        } else {
            None
        };
        let pulses: Vec<f32> = self
            .pulses
            .iter()
            .map(|p| {
                now.duration_since(*p).as_secs_f32() / SETTLE.as_secs_f32()
                    * (scene.width as f32 * 1.3)
            })
            .collect();

        let cols = layout.cols;
        let pixel = |x: usize, y: usize| -> (Rgb, bool) {
            let index = y * scene.width + x;
            let mut boost = sun;
            for head in &pulses {
                boost += 1.6 * (-((x as f32 - head) / 7.0).powi(2)).exp();
            }
            let sky = add(
                scale(scene.nebula[index], nebula_fade),
                scale(scene.rim[index], boost),
            );
            let mut c = add(NIGHT, sky);
            let kind = scene.kind[index];
            match kind {
                INK | SHADOW => {
                    let key = scene.order[index];
                    if key < front {
                        if kind == SHADOW {
                            c = add(c, scene.color[index]);
                        } else {
                            let age = ((front - key) / 12.0).min(1.0);
                            c = lerp(WHITE_HOT, scene.color[index], age);
                            if let Some(g) = glint {
                                let col = x as f32 - scene.art_left;
                                let down = y as f32 * 0.7;
                                let shine = (-((col - g + down) / 3.2).powi(2)).exp();
                                c = lerp(c, WHITE_HOT, shine * 0.95);
                            }
                        }
                    }
                }
                GILT => {
                    let age = ((gilt_front - scene.order[index]) / 7.0).clamp(0.0, 1.0);
                    if gilt_front > scene.order[index] {
                        c = lerp(WHITE_HOT, scene.color[index], age);
                    }
                }
                _ => {}
            }
            (c, kind != EMPTY && kind != SHADOW)
        };

        self.grid.resize(cols * layout.header_rows, BLANK);
        let grid = &mut self.grid;
        for row in 0..layout.header_rows {
            for col in 0..cols {
                let (top, top_ink) = pixel(col, row * 2);
                let (bottom, bottom_ink) = pixel(col, row * 2 + 1);
                let mut cell = half_block(top, bottom);
                if top_ink || bottom_ink {
                    // Solid letter cells use a full block to avoid hairline seams.
                    if top == bottom {
                        cell = Cell {
                            ch: '█',
                            fg: top,
                            bg: None,
                        };
                    }
                }
                grid[row * cols + col] = cell;
            }
        }

        // Stars sit behind the lettering and never cross the planet.
        for (i, star) in scene.stars.iter().enumerate() {
            let shift = star.speed * (self.travel + self.drift);
            let span = cols as f32;
            let x = (star.x - shift).rem_euclid(span) as usize;
            let tick = (t * 2.0).floor();
            let shimmer = if !self.motion || !star.twinkles {
                1.0
            } else {
                0.55 + 0.45 * hash(i as u32, tick as u32).max(0.0)
            };
            let level = smooth(0.0, 0.4, t) * (0.42 + star.bright * 0.58) * shimmer;
            let tint = lerp(
                Rgb(150, 180, 255),
                Rgb(255, 226, 190),
                (star.phase / std::f32::consts::TAU).powi(3),
            );
            let color = scale(tint, level);
            let trail = (star.speed * warp_speed * 0.05).min(16.0) as usize;
            for step in (0..=trail).rev() {
                let at = star.row * cols + (x + step) % cols;
                let cell = &mut grid[at];
                let free = scene.kind[star.row * 2 * cols + (x + step) % cols] == EMPTY
                    && scene.kind[(star.row * 2 + 1) * cols + (x + step) % cols] == EMPTY;
                if !free {
                    continue;
                }
                // A half-block of sky becomes the background behind the star.
                if cell.ch != ' ' {
                    cell.bg = cell.bg.or(background(cell.fg));
                }
                if step == 0 {
                    cell.ch = match star.bright {
                        b if b > 0.86 => self.glyphs.bright_star,
                        b if b > 0.55 => '+',
                        b if b > 0.22 => '·',
                        _ => '.',
                    };
                    cell.fg = color;
                } else {
                    cell.ch = '─';
                    cell.fg = scale(color, 1.0 - step as f32 / (trail + 1) as f32);
                }
            }
        }

        // Everything below is text, laid over the image.
        let panel_in = smooth(1.1, 1.7, t);
        let put = |grid: &mut [Cell], row: usize, col: usize, text: &str, fg: Rgb| {
            for (i, ch) in text.chars().enumerate() {
                if col + i < cols {
                    let cell = &mut grid[row * cols + col + i];
                    cell.ch = ch;
                    cell.fg = fg;
                }
            }
        };
        if !scene.pixel_byline {
            let count = BYLINE.chars().count();
            let spaced: String = BYLINE.chars().flat_map(|c| [c, ' ']).collect();
            let spaced = spaced.trim_end();
            let col = (cols.saturating_sub(spaced.chars().count())) / 2;
            let shown = smooth(1.15, 1.75, t) * (count + 1) as f32;
            for (i, ch) in spaced.chars().enumerate() {
                let order = (i / 2) as f32;
                let (ch, fg) = if order + 1.0 < shown {
                    (
                        ch,
                        lerp(GOLD, Rgb(255, 160, 124), i as f32 / spaced.len() as f32),
                    )
                } else if order < shown && ch != ' ' {
                    (scramble(i as u32, t), WHITE_HOT)
                } else {
                    (' ', BLACK)
                };
                let cell = &mut grid[layout.byline_row * cols + col + i];
                if ch != ' ' {
                    cell.ch = ch;
                    cell.fg = fg;
                }
            }
        }

        let (status_text, status_color) = match self.status {
            Status::Booting => ("STARTING", AMBER),
            Status::Binding => ("BINDING", AMBER),
            Status::Online => ("ONLINE", GREEN),
            Status::Stopping => ("STOPPING", AMBER),
            Status::Offline => ("OFFLINE", SLATE),
            Status::Fault => ("FAULT", RED),
        };
        let left = layout.margin;
        let width = layout.content;
        let title = "SYSTEMS";
        let dim = |c: Rgb| lerp(BLACK, c, panel_in);
        let rule_row = layout.panel_row;
        put(grid, rule_row, left, &"─".repeat(width), dim(FAINT));
        put(grid, rule_row, left + 2, &format!(" {title} "), dim(LABEL));
        let badge = format!(" ● {status_text} ");
        let badge_col = left + width - badge.chars().count() - 2;
        let beat = if self.status == Status::Online && self.motion {
            if (t * 2.0) as u32 % 2 == 0 { 1.0 } else { 0.72 }
        } else {
            1.0
        };
        put(
            grid,
            rule_row,
            badge_col,
            &badge,
            dim(scale(status_color, beat)),
        );

        let uptime = self
            .frozen_uptime
            .or_else(|| self.online_since.map(|s| now.duration_since(s).as_secs()));
        let remaining = match (self.limit, uptime) {
            (Some(limit), Some(up)) => Some(limit.as_secs().saturating_sub(up)),
            _ => None,
        };
        let cpu = self.usage.cpu.map(|percent| {
            let mut text = format!("{percent:.1}%");
            if let Some(spark) = self.glyphs.spark {
                text.push(' ');
                for sample in self.usage.history {
                    let height = (sample / 100.0).clamp(0.0, 1.0).sqrt();
                    text.push(spark[(height * (spark.len() - 1) as f32).round() as usize]);
                }
            }
            text
        });
        let decode = |r: &Option<Reveal>| -> Option<(String, Rgb)> {
            let reveal = r.as_ref()?;
            let age = now.duration_since(reveal.since).as_secs_f32();
            Some(decoded(&reveal.text, age, self.motion))
        };
        let plain = |text: Option<String>| text.map(|text| (text, VALUE));
        // A server with a fixed lifetime shows what is left of it. Otherwise this
        // cell shows the process ID, which is what you need to find or stop it.
        let (lifetime_label, lifetime) = match remaining {
            Some(left) => ("WINDOW", format!("{} left", format_clock(left))),
            None => ("PID", std::process::id().to_string()),
        };
        let slots: [(&str, Option<(String, Rgb)>); PANEL_SLOTS] = [
            ("GAME", decode(&self.game)),
            ("LAN", decode(&self.lan)),
            ("BUILD", decode(&self.build)),
            ("DATA", decode(&self.data)),
            ("UPTIME", plain(uptime.map(format_clock))),
            (lifetime_label, plain(Some(lifetime))),
            (
                "MEMORY",
                plain(
                    self.usage
                        .memory
                        .map(|b| format!("{} MB", b / (1024 * 1024))),
                ),
            ),
            ("CPU", plain(cpu)),
        ];
        let cell_width = width / layout.panel_columns;
        for (index, (label, value)) in slots.iter().enumerate() {
            let row = rule_row + 1 + index / layout.panel_columns;
            let col = left + 1 + (index % layout.panel_columns) * cell_width;
            put(grid, row, col, label, dim(LABEL));
            let room = cell_width.saturating_sub(LABEL_WIDTH + 2);
            match value {
                Some((text, color)) => {
                    put(
                        grid,
                        row,
                        col + LABEL_WIDTH,
                        &fit_text(text, room),
                        dim(*color),
                    );
                }
                None => put(grid, row, col + LABEL_WIDTH, "--", dim(FAINT)),
            }
        }
        if let Some(notice) = &self.notice {
            let lines = wrap_words(notice, width.saturating_sub(4));
            for (i, line) in lines.iter().take(layout.notice_rows).enumerate() {
                let row = layout.notice_row + i;
                if i == 0 {
                    put(
                        grid,
                        row,
                        left + 1,
                        &self.glyphs.warn.to_string(),
                        dim(AMBER),
                    );
                }
                put(grid, row, left + 3, line, dim(AMBER));
            }
        }
    }
}

/// A value resolving out of noise, left to right.
fn decoded(text: &str, age: f32, motion: bool) -> (String, Rgb) {
    if !motion || age >= DECODE {
        return (text.to_owned(), VALUE);
    }
    let shown = age / DECODE * text.chars().count() as f32;
    let value = text
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if (i as f32) < shown {
                c
            } else {
                scramble(i as u32, age)
            }
        })
        .collect();
    (value, lerp(WHITE_HOT, VALUE, age / DECODE))
}

fn scramble(index: u32, t: f32) -> char {
    const NOISE: &[char] = &['/', '\\', '|', '-', '+', '=', ':', '*', '<', '>', '#', '~'];
    NOISE[(hash(index, (t * 30.0) as u32) * (NOISE.len() - 1) as f32) as usize]
}

// ---- Windows console -------------------------------------------------------

/// Thin bindings. Declared here because `windows-sys` is not a direct
/// dependency, and the locked build cannot add one.
#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    use std::ffi::c_void;

    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x1;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x4;
    const CP_UTF8: u32 = 65001;
    const THREAD_PRIORITY_LOWEST: i32 = -2;

    #[repr(C)]
    #[derive(Default)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct BufferInfo {
        size: Coord,
        cursor: Coord,
        attributes: u16,
        window: SmallRect,
        maximum: Coord,
    }
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        size: u32,
        page_fault_count: u32,
        peak_working_set: usize,
        working_set: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_nonpaged: usize,
        quota_nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }

    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
        fn GetConsoleOutputCP() -> u32;
        fn SetConsoleOutputCP(page: u32) -> i32;
        fn WriteConsoleW(
            handle: *mut c_void,
            text: *const u16,
            count: u32,
            written: *mut u32,
            reserved: *mut c_void,
        ) -> i32;
        fn GetConsoleScreenBufferInfo(handle: *mut c_void, info: *mut BufferInfo) -> i32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut MemoryCounters,
            size: u32,
        ) -> i32;
    }

    fn output() -> *mut c_void {
        // SAFETY: GetStdHandle takes no pointers and has no preconditions.
        unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
    }

    /// Returns the previous mode and code page once VT output is active.
    pub fn enable_vt() -> Option<(u32, u32)> {
        let handle = output();
        let mut mode = 0;
        // SAFETY: `mode` outlives the call; a bad handle only returns failure.
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return None;
        }
        let wanted = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        // SAFETY: plain value arguments on a handle from GetStdHandle.
        if unsafe { SetConsoleMode(handle, wanted) } == 0 {
            return None;
        }
        // SAFETY: these take and return plain values.
        let code_page = unsafe { GetConsoleOutputCP() };
        // SAFETY: as above; failure leaves the old page, and we write UTF-16.
        unsafe { SetConsoleOutputCP(CP_UTF8) };
        Some((mode, code_page))
    }

    pub fn restore_modes(mode: u32, code_page: u32) {
        // SAFETY: plain value arguments; failures are harmless at exit.
        unsafe {
            SetConsoleMode(output(), mode);
            SetConsoleOutputCP(code_page);
        }
    }

    /// One call per frame: the console applies it whole, so nothing tears.
    pub fn write(text: &str) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let handle = output();
        let mut rest = wide.as_slice();
        while !rest.is_empty() {
            let mut written = 0u32;
            // SAFETY: the pointer and count describe `rest`, alive for the call.
            let ok = unsafe {
                WriteConsoleW(
                    handle,
                    rest.as_ptr(),
                    rest.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                return;
            }
            rest = &rest[(written as usize).min(rest.len())..];
        }
    }

    /// Visible window size as (columns, rows), defaulting to a classic console.
    pub fn window_size() -> (usize, usize) {
        let mut info = BufferInfo::default();
        // SAFETY: `info` matches CONSOLE_SCREEN_BUFFER_INFO and outlives the call.
        if unsafe { GetConsoleScreenBufferInfo(output(), &mut info) } == 0 {
            return (80, 25);
        }
        let cols = i32::from(info.window.right) - i32::from(info.window.left) + 1;
        let rows = i32::from(info.window.bottom) - i32::from(info.window.top) + 1;
        (cols.max(1) as usize, rows.max(1) as usize)
    }

    pub fn lower_thread_priority() {
        // SAFETY: the pseudo-handle is always valid for the calling thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
    }

    unsafe extern "system" fn on_console_event(_kind: u32) -> i32 {
        super::restore(true);
        0 // Not handled: the server's own handler or the default still runs.
    }

    pub fn install_ctrl_handler() {
        // SAFETY: the handler is a static function that lives for the process.
        unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
    }

    /// Total CPU time in 100 ns units, and the working set in bytes.
    pub fn process_usage() -> Option<(u64, u64)> {
        let (mut creation, mut exit, mut kernel, mut user) = (0, 0, 0, 0);
        let mut memory = MemoryCounters {
            size: size_of::<MemoryCounters>() as u32,
            ..MemoryCounters::default()
        };
        // SAFETY: all out-pointers are live locals of the documented layouts;
        // FILETIME is two u32s, which a u64 overlays exactly on this platform.
        let ok = unsafe {
            let process = GetCurrentProcess();
            GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0
                && K32GetProcessMemoryInfo(process, &mut memory, memory.size) != 0
        };
        ok.then_some((kernel + user, memory.working_set as u64))
    }
}

/// The server is Windows-only; elsewhere the console is simply plain text.
#[cfg(not(windows))]
mod sys {
    pub fn enable_vt() -> Option<(u32, u32)> {
        None
    }
    pub fn restore_modes(_mode: u32, _code_page: u32) {}
    pub fn write(_text: &str) {}
    pub fn window_size() -> (usize, usize) {
        (80, 25)
    }
    pub fn lower_thread_priority() {}
    pub fn install_ctrl_handler() {}
    pub fn process_usage() -> Option<(u64, u64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_fallback_contains_no_escape_codes() {
        let now = Instant::now();
        let events = [
            Event::Stage(now, "Checking \x1b[31myour universe".to_owned()),
            Event::Complete(now, "Crucible client verified".to_owned()),
            Event::Error("This build is still being prepared".to_owned()),
            Event::Notice("Loopback development test only.".to_owned()),
        ];
        for event in &events {
            let line = plain_line(event).expect("every status event prints");
            assert!(!line.contains('\x1b'), "{line:?}");
        }
    }

    /// Dragging the window edge once left the art and panel blank: the clear was
    /// written after the redraw, and later frames only send what changed.
    #[test]
    fn a_resize_clears_the_screen_before_it_redraws_it() {
        let started = Instant::now();
        let mut ui = Ui::new((120, 30), false, false, true, started, 7);
        let settled = started + Duration::from_secs(5);
        ui.frame(settled);
        // A new size counts once it holds across two polls.
        ui.poll_size((140, 40));
        ui.poll_size((140, 40));
        let frame = ui.frame(settled);
        let clear = frame.find("\x1b[2J").expect("the resize clears the screen");
        let redraw = frame.find("\x1b7").expect("the resize redraws the panel");
        assert!(clear < redraw, "the clear must come before the redraw");
        // The screen is only cleared once.
        assert!(!ui.frame(settled).contains("\x1b[2J"));
    }
}
