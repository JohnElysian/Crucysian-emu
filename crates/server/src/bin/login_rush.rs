//! Login rush: a call to arms. Thousands of pilots log in at once against the running
//! server (Start.bat), each one a bot speaking the stock client's protocol at machine
//! speed, with no think time:
//!
//! - the login screen's queue query on its own connection;
//! - the full GPS handshake: username key, RSA-wrapped 3DES session key, password, and
//!   the challenge proof (so the server runs its real Argon2id password check);
//! - then, on the encrypted session, the stock client's own calls, replayed from a
//!   capture of a real client (`CRUCYSIAN_CAPTURE_CALLS`), in its order and with its
//!   concurrency: a call goes out once the replies the real client had before sending
//!   it have arrived. Each pilot's own IDs (character, ship, station, bound objects)
//!   replace the captured ones as its replies reveal them.
//!
//! Scenarios: `select` stops at the character selection screen (the pilot's details
//! loaded); `docked` selects the pilot and loads the station the way the client does.
//! Pilots are the `--seed-rush` ones (`rush_seed`): rush00001, rush00002, ...
//!
//!   login_rush run --scenario select|docked --pilots N [--first 1] [--rate 0]
//!                  [--threads 4] [--linger 5] [--capture <ndjson>] [--config <toml>]
//!   login_rush inspect <capture.ndjson>
use anyhow::{Context, Result, anyhow, bail, ensure};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use crucysian_protocol::{
    DbCell, Graph, Limits, NodeId, Value, dbrow_cells, decode, encode_legacy, push, resolve_bytes,
    unpack_macho,
};
use crucysian_server::{
    crypto::NetworkIdentity,
    gps::{crypto_hash_bytes, crypto_hash_casefold_unicode},
    rush_seed,
};
use rsa::{
    BigUint, Pkcs1v15Encrypt, RsaPublicKey,
    rand_core::{OsRng, RngCore},
};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{
    TcpSocket, TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

const BIG: Limits = Limits {
    bytes: 64 * 1024 * 1024,
    nodes: 5_000_000,
    depth: 64,
    container_items: 1_000_000,
    shared: 1_000_000,
};
/// Largest frame a bot accepts.
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// A reply that has not come in this long: the pilot is stuck.
const STALL: Duration = Duration::from_secs(120);
/// No pilot advanced in this long: the server is at a standstill.
const STANDSTILL: Duration = Duration::from_secs(60);
/// Below this a number is a flag, count or enum, never an ID to replace.
const MIN_ID: i128 = 1_000_000;
/// Pilots share a loopback source address (127.1.0.n) this many at a time, each
/// with its own two ports for the run: Windows draws bind-to-any ports from one
/// machine-wide pool of about 16,000, which ten thousand pilots' queue query and
/// login connections (and queue connections still in TIME_WAIT) would exhaust.
/// Real players each have their own machine. Ports sit below the dynamic range;
/// each run uses a different block, clear of the last run's TIME_WAIT.
const PILOTS_PER_ADDRESS: usize = 250;
const FIRST_PORT: u16 = 20_000;

// Macho packet kinds (macho.py constants).
const CALL_REQ: i128 = 6;
const CALL_RSP: i128 = 7;
const NOTIFICATION: i128 = 12;
const ERROR_RESPONSE: i128 = 15;
const SESSION_CHANGE: i128 = 16;
const PING_REQ: i128 = 20;
const PING_RSP: i128 = 21;
// The stock client's GPS handshake values (gps.rs checks the same).
const BIRTHDAY: i64 = 170_472;
const MACHO: i64 = 320;
const BUILD: i64 = 360_229;
const BOOT_VERSION: f64 = 7.31;
const RELEASE: &[u8] = b"EVE-EVE-TRANQUILITY@ccp";
const CODENAME: &[u8] = b"EVE-EVE-TRANQUILITY";
const REGION: &[u8] = b"ccp";
const SESSION_KEY_HEADER: [u8; 12] = [1, 2, 0, 0, 3, 0x66, 0, 0, 0, 0xa4, 0, 0];

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("inspect") => inspect(&PathBuf::from(args.get(1).context("capture path")?)),
        Some("run") => run(&args[1..]),
        _ => bail!(
            "usage: login_rush run --scenario select|docked --pilots N [--first 1] [--rate 0] \
             [--threads 4] [--linger 5] [--capture <ndjson>] | login_rush inspect <capture>"
        ),
    }
}

// ---------------------------------------------------------------- options

struct Options {
    docked: bool,
    pilots: usize,
    first: usize,
    /// Which pilots (rushNNNNN), in launch order.
    indices: Vec<usize>,
    /// Pilots launched per second; 0 launches them all at once.
    rate: f64,
    threads: usize,
    /// Seconds docked pilots stay connected after the last one finishes.
    linger: u64,
    capture: Option<PathBuf>,
    config: PathBuf,
    keys: Option<PathBuf>,
    /// Log in with a wrong password (the server must refuse every pilot).
    wrong_password: bool,
}
fn options(args: &[String]) -> Result<Options> {
    let mut o = Options {
        docked: true,
        pilots: 100,
        first: 1,
        rate: 0.0,
        threads: 4,
        linger: 5,
        capture: None,
        config: PathBuf::from("config/default.toml"),
        keys: None,
        wrong_password: false,
        indices: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--scenario" => {
                o.docked = match value.as_str() {
                    "select" => false,
                    "docked" => true,
                    other => bail!("unknown scenario {other}"),
                }
            }
            "--pilots" => o.pilots = value.parse()?,
            "--first" => o.first = value.parse()?,
            "--rate" => o.rate = value.parse()?,
            "--threads" => o.threads = value.parse()?,
            "--linger" => o.linger = value.parse()?,
            "--capture" => o.capture = Some(PathBuf::from(value)),
            "--config" => o.config = PathBuf::from(value),
            "--keys" => o.keys = Some(PathBuf::from(value)),
            "--wrong-password" => o.wrong_password = value == "1" || value == "yes",
            // "1-5000,10001-15000": several blocks of seeded pilots at once.
            "--ranges" => {
                for part in value.split(',') {
                    let (from, to) = part.split_once('-').context("range is first-last")?;
                    let (from, to): (usize, usize) = (from.trim().parse()?, to.trim().parse()?);
                    ensure!(from > 0 && from <= to, "invalid range {part}");
                    o.indices.extend(from..=to);
                }
            }
            other => bail!("unknown option {other}"),
        }
    }
    ensure!(o.pilots > 0 && o.first > 0 && o.threads > 0, "invalid counts");
    if o.indices.is_empty() {
        o.indices = (o.first..o.first + o.pilots).collect();
    }
    o.pilots = o.indices.len();
    Ok(o)
}
fn latest_capture() -> Result<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir("_local/captures")
        .context("no _local/captures; pass --capture")?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        .collect();
    found.sort();
    found.pop().context("no capture found; pass --capture")
}

// ---------------------------------------------------------------- run

/// What every pilot shares.
struct Rush {
    addr: SocketAddr,
    table: Vec<Vec<u8>>,
    public: RsaPublicKey,
    key_version: [u8; 20],
    plan: Plan,
    counts: Counts,
    latencies: Mutex<HashMap<String, Vec<f32>>>,
    server_errors: Mutex<HashMap<String, usize>>,
    /// What the server pushed during logins, by broadcast name.
    pushes: Mutex<HashMap<String, u64>>,
    /// Each docked pilot's own view of its station's guests and its Local, at release.
    views: Mutex<Vec<View>>,
    /// Bind each pilot's sockets to its own loopback address.
    spread: bool,
    /// This run's queue-query port (the login connection uses the next).
    /// This run's source network, 127.net.x.y.
    net: u8,
    wrong_password: bool,
}
#[derive(Default)]
struct Counts {
    launched: AtomicUsize,
    queued: AtomicUsize,
    authenticated: AtomicUsize,
    selection: AtomicUsize,
    docked: AtomicUsize,
    failed: AtomicUsize,
    /// Frames the server pushed that answer no call (notifications).
    pushed: AtomicU64,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Signal {
    Running,
    /// Everyone records what they believe, still connected.
    Snapshot,
    Release,
    Abort,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
enum Stage {
    QueueQuery,
    Handshake,
    Authentication,
    Selection,
    Docking,
    Docked,
}
#[derive(Default)]
struct Outcome {
    authenticated: Option<Duration>,
    selection: Option<Duration>,
    docked: Option<Duration>,
    failure: Option<(Stage, String)>,
}

fn run(args: &[String]) -> Result<()> {
    let o = options(args)?;
    let config = crucysian_tools::Config::load(&o.config)?;
    let addr: SocketAddr = config.server.listen.parse().context("server listen address")?;
    let table =
        crucysian_tools::client_profile::ClientProfile::read(&config.client_profile_path())?
            .marshal_table();
    // The stock client carries the server's public key; the bots take it from the
    // server's identity and keep only the public half.
    let keys = o.keys.clone().unwrap_or_else(|| o.config.with_file_name("crypto"));
    let blob = NetworkIdentity::load(&keys.join("server-private-key.pk8.pem"))?.public_key_blob()?;
    let key_version = crypto_hash_bytes(&blob, &table)?;
    let public = RsaPublicKey::new(
        BigUint::from_bytes_le(&blob[20..84]),
        BigUint::from(u32::from_le_bytes(blob[16..20].try_into()?)),
    )?;
    let capture = match &o.capture {
        Some(path) => path.clone(),
        None => latest_capture()?,
    };
    let plan = build_plan(&capture, &table, o.docked)?;
    eprintln!(
        "login rush: {} pilots (rush{:05}..), scenario {}, {} client calls per pilot from {}",
        o.pilots,
        o.first,
        if o.docked { "login -> select -> docked" } else { "login -> character selection" },
        plan.steps.len(),
        capture.display()
    );
    let spread = probe_spread(addr);
    let context = Arc::new(Rush {
        addr,
        table,
        public,
        key_version,
        plan,
        counts: Counts::default(),
        latencies: Mutex::new(HashMap::new()),
        server_errors: Mutex::new(HashMap::new()),
        pushes: Mutex::new(HashMap::new()),
        views: Mutex::new(Vec::new()),
        spread,
        // Each run takes its own 127.N network: the server keeps a closed
        // connection's address and port in TIME_WAIT for minutes, and a new
        // connection from the same address and port is refused.
        net: 2 + (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() ^ d.as_secs() as u32)
            % 250) as u8,
        wrong_password: o.wrong_password,
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(o.threads)
        .enable_all()
        .build()?;
    runtime.block_on(rush(context, &o))
}
/// Whether this machine routes 127.1.x.1 to the server (Windows and Linux do).
fn probe_spread(addr: SocketAddr) -> bool {
    let socket = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    drop(socket);
    let probe = socket2_free_bind(addr);
    if !probe {
        eprintln!("login rush: one source address only (127.1.x.1 not bindable)");
    }
    probe
}
fn socket2_free_bind(addr: SocketAddr) -> bool {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(_) => return false,
    };
    rt.block_on(async {
        let Ok(socket) = TcpSocket::new_v4() else { return false };
        if socket.bind(SocketAddr::new(Ipv4Addr::new(127, 1, 0, 1).into(), 0)).is_err() {
            return false;
        }
        matches!(timeout(Duration::from_secs(2), socket.connect(addr)).await, Ok(Ok(_)))
    })
}

async fn rush(context: Arc<Rush>, o: &Options) -> Result<()> {
    let (signal, signals) = watch::channel(Signal::Running);
    let (done, mut outcomes) = mpsc::unbounded_channel::<Outcome>();
    let started = Instant::now();
    let monitor = tokio::spawn(monitor(Arc::clone(&context), o.pilots, started, signal.clone()));
    let mut tasks = Vec::with_capacity(o.pilots);
    for k in 0..o.pilots {
        if o.rate > 0.0 {
            tokio::time::sleep_until((started + Duration::from_secs_f64(k as f64 / o.rate)).into())
                .await;
        }
        let (context, signals, done) = (Arc::clone(&context), signals.clone(), done.clone());
        tasks.push(tokio::spawn(pilot(o.indices[k], k, context, signals, done)));
    }
    drop(done);
    let mut results = Vec::with_capacity(o.pilots);
    while results.len() < o.pilots {
        match outcomes.recv().await {
            Some(outcome) => results.push(outcome),
            None => break,
        }
    }
    let wall = started.elapsed();
    monitor.abort();
    report(&context, o, &results, wall);
    if *signal.borrow() != Signal::Abort {
        // Keep everyone connected until the server has nothing more to send
        // (`--linger` quiet seconds), then compare every pilot's lists.
        let settle = Instant::now();
        let mut last = (context.counts.pushed.load(Ordering::Relaxed), Instant::now());
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = context.counts.pushed.load(Ordering::Relaxed);
            if now != last.0 {
                last = (now, Instant::now());
            } else if last.1.elapsed() >= Duration::from_secs(o.linger.max(1)) {
                break;
            }
        }
        eprintln!(
            "  settled: {:.1} s after the last pilot finished, {} frames pushed in all",
            settle.elapsed().as_secs_f64(),
            context.counts.pushed.load(Ordering::Relaxed)
        );
    }
    if o.docked && *signal.borrow() != Signal::Abort {
        // Everyone records their lists at the same quiet moment, before anyone
        // disconnects (a departure would otherwise reach some and not others).
        let _ = signal.send(Signal::Snapshot);
        let docked = context.counts.docked.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(60);
        while context.views.lock().map_or(0, |v| v.len()) < docked && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        accuracy(&context);
    }
    let _ = signal.send(Signal::Release);
    for task in tasks {
        let _ = task.await;
    }
    Ok(())
}

async fn monitor(context: Arc<Rush>, pilots: usize, started: Instant, signal: watch::Sender<Signal>) {
    let c = &context.counts;
    let mut last = (0, Instant::now());
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (auth, sel, dock, failed) = (
            c.authenticated.load(Ordering::Relaxed),
            c.selection.load(Ordering::Relaxed),
            c.docked.load(Ordering::Relaxed),
            c.failed.load(Ordering::Relaxed),
        );
        let progress = c.queued.load(Ordering::Relaxed)
            + auth
            + sel
            + dock
            + failed
            + c.pushed.load(Ordering::Relaxed) as usize;
        eprintln!(
            "  {:6.1} s  launched {:5}  queue-checked {:5}  authenticated {:5}  at selection {:5}  docked {:5}  failed {:4}  pushed {}",
            started.elapsed().as_secs_f64(),
            c.launched.load(Ordering::Relaxed),
            c.queued.load(Ordering::Relaxed),
            auth,
            sel,
            dock,
            failed,
            c.pushed.load(Ordering::Relaxed)
        );
        if progress != last.0 {
            last = (progress, Instant::now());
        } else if last.1.elapsed() >= STANDSTILL && dock + failed < pilots {
            eprintln!(
                "  STANDSTILL: no pilot advanced for {} s; aborting the rush",
                STANDSTILL.as_secs()
            );
            let _ = signal.send(Signal::Abort);
            return;
        }
    }
}

// ---------------------------------------------------------------- one pilot

async fn pilot(
    index: usize,
    slot: usize,
    context: Arc<Rush>,
    mut signals: watch::Receiver<Signal>,
    done: mpsc::UnboundedSender<Outcome>,
) {
    context.counts.launched.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let mut outcome = Outcome::default();
    let mut stage = Stage::QueueQuery;
    let mut held = None;
    let mut view = View::default();
    let result = fly(index, slot, &context, &mut signals, started, &mut outcome, &mut stage, &mut held, &mut view).await;
    if let Err(error) = result {
        let failed = context.counts.failed.fetch_add(1, Ordering::Relaxed);
        let why = format!("{error:#}");
        // The first few as they happen, so a long run can be stopped early.
        if failed < 5 {
            eprintln!("  failure {} (pilot {}, {stage:?}, {:.1} s): {why}", failed + 1, index, started.elapsed().as_secs_f64());
        }
        outcome.failure = Some((stage, why));
    }
    let _ = done.send(outcome);
    // Docked pilots stay online, reading and applying what the server pushes,
    // until released; then they report what they believe.
    if let Some((mut read, write, cipher)) = held {
        let mut recorded = false;
        loop {
            tokio::select! {
                _ = signals.changed() => {
                    let now = *signals.borrow();
                    if now == Signal::Snapshot && !recorded {
                        recorded = true;
                        context
                            .views
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(view.clone());
                    } else if now == Signal::Release || now == Signal::Abort {
                        break;
                    }
                }
                frame = read_frame(&mut read) => match frame {
                    Ok(frame) => {
                        context.counts.pushed.fetch_add(1, Ordering::Relaxed);
                        if let Ok(packet) = cipher.open(&frame).and_then(|plain| parse_packet(&plain)) {
                            observe(&mut view, &packet.graph, &context.table, None);
                        }
                    }
                    Err(_) => { view.lost = true; break; }
                }
            }
        }
        if !recorded {
            context
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(view);
        }
        drop(write);
    }
}

type Held = Option<(BufReader<OwnedReadHalf>, OwnedWriteHalf, Tdes)>;

#[allow(clippy::too_many_arguments)]
async fn fly(
    index: usize,
    slot: usize,
    context: &Rush,
    signals: &mut watch::Receiver<Signal>,
    started: Instant,
    outcome: &mut Outcome,
    stage: &mut Stage,
    held: &mut Held,
    view: &mut View,
) -> Result<()> {
    let table = &context.table;
    let username = rush_seed::username(index);
    let mut password = rush_seed::password(index);
    if context.wrong_password {
        password.push('x');
    }

    // The login screen asks for the queue position on its own connection.
    let queue = connect(context, slot, 0).await?;
    let (mut read, mut write) = split(queue);
    next_frame(&mut read, signals).await.context("server hello")?;
    write_frame(&mut write, &compatibility()?).await?;
    write_frame(&mut write, &queue_query()?).await?;
    next_frame(&mut read, signals).await.context("queue position")?;
    drop((read, write));
    context.counts.queued.fetch_add(1, Ordering::Relaxed);

    // Log in.
    *stage = Stage::Handshake;
    let (mut read, mut write) = split(connect(context, slot, 1).await?);
    next_frame(&mut read, signals).await.context("server hello")?;
    write_frame(&mut write, &compatibility()?).await?;
    write_frame(&mut write, &vip_key(&username)?).await?;
    let mut key = [0u8; 24];
    OsRng.fill_bytes(&mut key);
    write_frame(&mut write, &crypto_context(&context.key_version, &wrap_key(&context.public, &key)?)?).await?;
    let accepted = next_frame(&mut read, signals).await?;
    ensure!(
        plain_bytes(&accepted, table).as_deref() == Some(b"OK CC".as_slice()),
        "session key refused: {}",
        describe(&accepted)
    );
    let cipher = Tdes(key);
    let mut challenge = [0u8; 64];
    OsRng.fill_bytes(&mut challenge);
    write_frame(&mut write, &cipher.encrypt(&credentials(&challenge, &username, None)?)).await?;
    let mode = cipher.open(&next_frame(&mut read, signals).await?)?;
    ensure!(
        decode(&mode, BIG).ok().and_then(|g| number(&g, g.root)) == Some(1),
        "server wants another password mode"
    );
    write_frame(&mut write, &cipher.encrypt(&credentials(&challenge, &username, Some(&password))?)).await?;
    let issued = decode(&cipher.open(&next_frame(&mut read, signals).await?)?, BIG)?;
    let server_random = items(&issued, issued.root)
        .and_then(|t| t.first().copied())
        .and_then(|n| resolve_bytes(&issued, n, table).ok())
        .context("server challenge")?
        .to_vec();
    write_frame(&mut write, &cipher.encrypt(&proof(&crypto_hash_bytes(&server_random, table)?)?)).await?;
    *stage = Stage::Authentication;
    let account = next_frame(&mut read, signals).await?;
    let account = cipher
        .open(&account)
        .ok()
        .and_then(|plain| decode(&plain, BIG).ok())
        .with_context(|| format!("login refused: {}", describe(&account)))?;
    let user = dict_get(&account, account.root, b"session_init", table)
        .and_then(|s| dict_get(&account, s, b"userid", table))
        .and_then(|n| number(&account, n))
        .with_context(|| format!("login refused: {}", short(&account)))?;
    outcome.authenticated = Some(started.elapsed());
    context.counts.authenticated.fetch_add(1, Ordering::Relaxed);

    // The client's own calls.
    *stage = Stage::Selection;
    let plan = &context.plan;
    let steps = &plan.steps;
    let mut live = Live { ids: HashMap::new(), oids: HashMap::new(), user: user as i64 };
    let mut received = vec![false; steps.len()];
    let mut sent_at = vec![None::<Instant>; steps.len()];
    let mut latencies = Vec::with_capacity(steps.len());
    let mut pushes: HashMap<String, u64> = HashMap::new();
    let mut sent = 0;
    let mut changes = 0;
    let mut answered = 0;
    loop {
        while sent < steps.len()
            && changes >= steps[sent].session_changes
            && steps[sent].wait_for.iter().all(|&j| received[j])
        {
            let mut packet = steps[sent].packet.clone();
            substitute(&mut packet, &live)?;
            set_user(&mut packet, live.user);
            write_frame(&mut write, &cipher.encrypt(&encode_legacy(&packet, BIG)?)).await?;
            sent_at[sent] = Some(Instant::now());
            sent += 1;
        }
        if outcome.selection.is_none() && received[plan.selection] {
            outcome.selection = Some(started.elapsed());
            context.counts.selection.fetch_add(1, Ordering::Relaxed);
            *stage = Stage::Docking;
        }
        if answered == steps.len() {
            break;
        }
        let frame = match next_frame(&mut read, signals).await {
            Ok(frame) => frame,
            Err(error) => {
                let waiting = (0..sent).find(|&i| !received[i]).map_or("nothing", |i| steps[i].label.as_str());
                return Err(error.context(format!("waiting for {waiting}")));
            }
        };
        let packet = parse_packet(&cipher.open(&frame)?)?;
        match packet.kind {
            SESSION_CHANGE => {
                changes += 1;
                for (key, value) in session_change(&packet.graph, table) {
                    if let Some(&recorded) = plan.recorded_session.get(&key) {
                        live.ids.entry(recorded).or_insert(value);
                    }
                }
                observe(view, &packet.graph, table, None);
            }
            CALL_RSP | ERROR_RESPONSE | PING_RSP => {
                let Some(&step) = packet.call.and_then(|c| plan.by_call.get(&c)) else {
                    continue;
                };
                if received[step] {
                    continue;
                }
                received[step] = true;
                answered += 1;
                if let Some(at) = sent_at[step] {
                    latencies.push((step, at.elapsed().as_secs_f32() * 1000.0));
                }
                if packet.kind == ERROR_RESPONSE {
                    let why = error_reason(&packet.graph);
                    *context
                        .server_errors
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .entry(format!("{}: {why}", steps[step].label))
                        .or_default() += 1;
                    // The client stays at the selection screen when selection fails.
                    if steps[step].label.ends_with(".SelectCharacterID") {
                        bail!("selection refused: {why}");
                    }
                }
                if step == plan.character_list {
                    let character = first_character(&packet.graph, table)
                        .context("the account has no character")?;
                    live.ids.insert(plan.recorded_character, character);
                }
                if let Some(recorded) = &steps[step].reply {
                    align(recorded, recorded.root, &packet.graph, packet.graph.root, &mut live.oids, 0);
                }
                if packet.kind == CALL_RSP {
                    observe(view, &packet.graph, table, Some(&steps[step].label));
                }
            }
            _ => {
                context.counts.pushed.fetch_add(1, Ordering::Relaxed);
                *pushes.entry(push_name(&packet.graph, table)).or_default() += 1;
                observe(view, &packet.graph, table, None);
            }
        }
    }
    {
        let mut all = context.pushes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, n) in pushes {
            *all.entry(name).or_default() += n;
        }
    }
    {
        let mut all = context.latencies.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (step, ms) in latencies {
            all.entry(steps[step].label.clone()).or_default().push(ms);
        }
    }
    if plan.docked {
        outcome.docked = Some(started.elapsed());
        context.counts.docked.fetch_add(1, Ordering::Relaxed);
        *stage = Stage::Docked;
    }
    *held = Some((read, write, cipher));
    Ok(())
}

/// What one docked pilot believes: who is docked in its station (from its
/// GetGuests reply, then every arrival and departure it is sent) and who is in its
/// Local (from its JoinChannels member list, then every join and leave).
/// A set of character IDs: a bitset over a dense range, plus any outliers, so ten
/// thousand pilots each holding two ten-thousand-pilot lists stay small.
#[derive(Default, Clone)]
struct Members {
    bits: Vec<u64>,
    other: std::collections::BTreeSet<i128>,
}
const MEMBERS_BASE: i128 = 90_000_000;
const MEMBERS_SPAN: i128 = 1 << 22;
impl Members {
    fn slot(id: i128) -> Option<(usize, u64)> {
        let offset = id - MEMBERS_BASE;
        (0..MEMBERS_SPAN).contains(&offset).then(|| ((offset / 64) as usize, 1u64 << (offset % 64)))
    }
    fn insert(&mut self, id: i128) {
        match Self::slot(id) {
            Some((word, bit)) => {
                if self.bits.len() <= word {
                    self.bits.resize(word + 1, 0);
                }
                self.bits[word] |= bit;
            }
            None => {
                self.other.insert(id);
            }
        }
    }
    fn remove(&mut self, id: i128) {
        match Self::slot(id) {
            Some((word, bit)) => {
                if let Some(w) = self.bits.get_mut(word) {
                    *w &= !bit;
                }
            }
            None => {
                self.other.remove(&id);
            }
        }
    }
    fn contains(&self, id: i128) -> bool {
        match Self::slot(id) {
            Some((word, bit)) => self.bits.get(word).is_some_and(|w| w & bit != 0),
            None => self.other.contains(&id),
        }
    }
    fn ids(&self) -> impl Iterator<Item = i128> + '_ {
        self.bits
            .iter()
            .enumerate()
            .flat_map(|(word, &w)| {
                (0..64)
                    .filter(move |b| w & (1u64 << b) != 0)
                    .map(move |b| MEMBERS_BASE + (word * 64 + b) as i128)
            })
            .chain(self.other.iter().copied())
    }
}
impl FromIterator<i128> for Members {
    fn from_iter<I: IntoIterator<Item = i128>>(items: I) -> Self {
        let mut set = Members::default();
        for id in items {
            set.insert(id);
        }
        set
    }
}
#[derive(Default, Clone)]
struct View {
    character: i128,
    station: i128,
    system: i128,
    guests: Option<Members>,
    local: Option<Members>,
    /// Arrivals sent before its guest list loaded (the list must hold them).
    early: Members,
    /// Its connection closed before it was released.
    lost: bool,
}
/// Apply one frame to a pilot's view: its session change, its GetGuests and
/// JoinChannels replies (`label`), and station and Local notifications.
fn observe(view: &mut View, g: &Graph, table: &[Vec<u8>], label: Option<&str>) {
    let Some(f) = packet_fields(g) else { return };
    let kind = f.first().and_then(|&n| number(g, n)).unwrap_or(-1);
    if kind == SESSION_CHANGE {
        for (key, value) in session_change(g, table) {
            match key.as_slice() {
                b"charid" => view.character = value,
                b"stationid" => view.station = value,
                b"solarsystemid2" => view.system = value,
                _ => {}
            }
        }
        return;
    }
    if let Some(label) = label {
        let Some(body) = reply_body(g) else { return };
        if label.ends_with("station.GetGuests") {
            view.guests = Some(
                items(&body, body.root)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|&row| items(&body, row).and_then(|r| number(&body, *r.first()?)))
                    .collect(),
            );
        } else if label.ends_with("LSC.JoinChannels") {
            for &row in items(&body, body.root).unwrap_or_default() {
                let Some(row) = items(&body, row) else { continue };
                if row.len() < 3 || !is_local(&body, row[0], table, view.system) {
                    continue;
                }
                let Some(members) = items(&body, row[2]).and_then(|p| p.get(2).copied()) else {
                    continue;
                };
                view.local = Some(rowset_first_column(&body, members, table));
            }
        }
        return;
    }
    if kind != NOTIFICATION {
        return;
    }
    let name = push_name(g, table);
    let Some(inner) = notification_stream(g) else { return };
    match name.as_str() {
        "OnCharNowInStation" | "OnCharNoLongerInStation" => {
            // ((charID, corpID, allianceID, warFactionID),)
            let character = broadcast_args(&inner)
                .and_then(|args| items(&inner, *args.first()?).and_then(|r| number(&inner, *r.first()?)));
            if let (Some(guests), Some(character)) = (view.guests.as_mut(), character) {
                if name == "OnCharNowInStation" {
                    guests.insert(character);
                } else {
                    guests.remove(character);
                }
            } else if let (None, Some(character)) = (&view.guests, character)
                && name == "OnCharNowInStation"
            {
                view.early.insert(character);
            }
        }
        "OnLSC" => {
            // (channel, n, method, (alliance, corp, character, role, ...), extra)
            let Some(event) = lsc_event(&inner) else { return };
            if event.len() < 4 || !is_local(&inner, event[0], table, view.system) {
                return;
            }
            let method = resolve_bytes(&inner, event[2], table).unwrap_or_default();
            let character = items(&inner, event[3]).and_then(|who| number(&inner, *who.get(2)?));
            if let (Some(local), Some(character)) = (view.local.as_mut(), character) {
                match method {
                    b"JoinChannel" => {
                        local.insert(character);
                    }
                    b"LeaveChannel" => {
                        local.remove(character);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}
/// Whether a chat channel ID is this solar system's Local: (("solarsystemid2", id),).
fn is_local(g: &Graph, channel: NodeId, table: &[Vec<u8>], system: i128) -> bool {
    let Some(outer) = items(g, channel) else { return false };
    let Some(pair) = outer.first().and_then(|&n| items(g, n)) else { return false };
    pair.len() == 2
        && resolve_bytes(g, pair[0], table).ok() == Some(b"solarsystemid2".as_slice())
        && number(g, pair[1]) == Some(system)
}
/// The first column of a util.Rowset ({header, lines}).
fn rowset_first_column(g: &Graph, rowset: NodeId, table: &[Vec<u8>]) -> Members {
    let state = match node(g, rowset) {
        Some(Value::Instance { state, .. }) => *state,
        _ => return Default::default(),
    };
    dict_get(g, state, b"lines", table)
        .and_then(|lines| items(g, lines))
        .unwrap_or_default()
        .iter()
        .filter_map(|&line| items(g, line).and_then(|l| number(g, *l.first()?)))
        .collect()
}
/// The decoded call stream inside a notification packet.
fn notification_stream(g: &Graph) -> Option<Graph> {
    call_stream(g)
}
/// A station broadcast's argument tuple: (0, (1, (args...)))-shaped streams.
fn broadcast_args(inner: &Graph) -> Option<Vec<NodeId>> {
    let root = items(inner, inner.root)?;
    let service = items(inner, *root.get(1)?)?;
    Some(items(inner, *service.get(1)?)?.to_vec())
}
/// An OnLSC event tuple: (channel, n, method, who, extra).
fn lsc_event(inner: &Graph) -> Option<Vec<NodeId>> {
    let root = items(inner, inner.root)?;
    let service = items(inner, *root.get(1)?)?;
    Some(items(inner, *service.get(1)?)?.to_vec())
}
/// Compare every pilot's lists with who was really docked where.
fn accuracy(context: &Rush) {
    let views = context.views.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let live: Vec<&View> = views.iter().filter(|v| !v.lost && v.character > 0).collect();
    let mut by_station: HashMap<i128, Members> = HashMap::new();
    let mut by_system: HashMap<i128, Members> = HashMap::new();
    let mut counts: HashMap<i128, usize> = HashMap::new();
    for v in &live {
        by_station.entry(v.station).or_default().insert(v.character);
        by_system.entry(v.system).or_default().insert(v.character);
        *counts.entry(v.station).or_default() += 1;
    }
    eprintln!("=== accuracy: every docked pilot's own lists against who really is there ===");
    let mut stations: Vec<_> = counts.into_iter().collect();
    stations.sort();
    eprintln!(
        "  pilots per station: {}",
        stations.iter().map(|(s, n)| format!("{s}: {n}")).collect::<Vec<_>>().join(", ")
    );
    for (label, local) in [("station guest", false), ("Local member", true)] {
        let (mut exact, mut wrong, mut missing, mut extra, mut unloaded) = (0, 0, 0, 0, 0);
        for v in &live {
            let (seen, truth) = if local {
                (v.local.as_ref(), &by_system[&v.system])
            } else {
                (v.guests.as_ref(), &by_station[&v.station])
            };
            let Some(seen) = seen else {
                unloaded += 1;
                continue;
            };
            let m: Vec<i128> = truth.ids().filter(|id| !seen.contains(*id)).collect();
            let e: Vec<i128> = seen.ids().filter(|id| !truth.contains(*id)).collect();
            if m.is_empty() && e.is_empty() {
                exact += 1;
            } else {
                if wrong < 5 {
                    let early: Vec<&i128> = m.iter().filter(|id| v.early.contains(**id)).collect();
                    eprintln!(
                        "  {label} list of {} misses {m:?} (sent before its list: {early:?}), has extra {e:?}",
                        v.character
                    );
                }
                wrong += 1;
            }
            missing += m.len();
            extra += e.len();
        }
        eprintln!(
            "  {label} lists: {exact} exact, {wrong} wrong ({missing} missing, {extra} extra), {unloaded} never loaded"
        );
    }
    eprintln!("  connections lost while held: {}", views.iter().filter(|v| v.lost).count());
}
/// What one pilot learned about itself: captured value -> its own.
struct Live {
    ids: HashMap<i128, i128>,
    oids: HashMap<Vec<u8>, Vec<u8>>,
    user: i64,
}

// ---------------------------------------------------------------- wire

struct Tdes([u8; 24]);
impl Tdes {
    fn encrypt(&self, plain: &[u8]) -> Vec<u8> {
        cbc::Encryptor::<des::TdesEde3>::new_from_slices(&self.0, &[0; 8])
            .expect("24-byte key")
            .encrypt_padded_vec_mut::<Pkcs7>(plain)
    }
    fn open(&self, encrypted: &[u8]) -> Result<Vec<u8>> {
        let plain = cbc::Decryptor::<des::TdesEde3>::new_from_slices(&self.0, &[0; 8])
            .map_err(|_| anyhow!("session key"))?
            .decrypt_padded_vec_mut::<Pkcs7>(encrypted)
            .map_err(|_| anyhow!("undecryptable frame"))?;
        Ok(unpack_macho(&plain, MAX_FRAME)?)
    }
}
fn wrap_key(public: &RsaPublicKey, key: &[u8; 24]) -> Result<Vec<u8>> {
    let mut encrypted = public.encrypt(&mut OsRng, Pkcs1v15Encrypt, key)?;
    encrypted.reverse();
    let mut blob = SESSION_KEY_HEADER.to_vec();
    blob.extend(encrypted);
    Ok(blob)
}
async fn connect(context: &Rush, slot: usize, which: u16) -> Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    if context.spread {
        let block = slot / PILOTS_PER_ADDRESS;
        let ip = Ipv4Addr::new(127, context.net, (block / 250) as u8, (block % 250 + 1) as u8);
        let port = FIRST_PORT + 2 * (slot % PILOTS_PER_ADDRESS) as u16 + which;
        socket.bind(SocketAddr::new(ip.into(), port))?;
    }
    let stream = timeout(STALL, socket.connect(context.addr))
        .await
        .map_err(|_| anyhow!("connect timed out"))?
        .context("connect")?;
    stream.set_nodelay(true)?;
    Ok(stream)
}
fn split(stream: TcpStream) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let (read, write) = stream.into_split();
    (BufReader::with_capacity(64 * 1024, read), write)
}
async fn read_frame(read: &mut BufReader<OwnedReadHalf>) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    read.read_exact(&mut len).await.context("connection closed")?;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(len <= MAX_FRAME, "frame of {len} bytes");
    let mut body = vec![0; len];
    read.read_exact(&mut body).await.context("connection closed mid-frame")?;
    Ok(body)
}
/// The next frame, unless it takes `STALL` or the rush is aborted.
async fn next_frame(
    read: &mut BufReader<OwnedReadHalf>,
    signals: &mut watch::Receiver<Signal>,
) -> Result<Vec<u8>> {
    tokio::select! {
        frame = timeout(STALL, read_frame(read)) => frame.map_err(|_| anyhow!("stalled {} s", STALL.as_secs()))?,
        _ = signals.wait_for(|s| *s == Signal::Abort) => bail!("aborted at standstill"),
    }
}
async fn write_frame(write: &mut OwnedWriteHalf, body: &[u8]) -> Result<()> {
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    write.write_all(&frame).await.context("connection closed")?;
    Ok(())
}

// Handshake packets, as the stock client marshals them.
struct Builder(Graph);
impl Builder {
    fn new() -> Self {
        Self(Graph { root: 0, nodes: Vec::new() })
    }
    fn add(&mut self, value: Value) -> NodeId {
        push(&mut self.0, value)
    }
    fn bytes(&mut self, b: &[u8]) -> NodeId {
        self.add(Value::Bytes(b.to_vec()))
    }
    fn int(&mut self, n: i64) -> NodeId {
        self.add(Value::Int(n))
    }
    fn tuple(&mut self, items: Vec<NodeId>) -> NodeId {
        self.add(Value::Tuple(items))
    }
    fn dict(&mut self, entries: Vec<(&[u8], NodeId)>) -> NodeId {
        let entries = entries.into_iter().map(|(k, v)| (self.bytes(k), v)).collect();
        self.add(Value::Dict(entries))
    }
    fn finish(mut self, root: NodeId) -> Result<Vec<u8>> {
        self.0.root = root;
        Ok(encode_legacy(&self.0, BIG)?)
    }
}
fn compatibility() -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let items = vec![
        b.int(BIRTHDAY),
        b.int(MACHO),
        b.int(0),
        b.add(Value::Float(BOOT_VERSION)),
        b.int(BUILD),
        b.bytes(RELEASE),
    ];
    let root = b.tuple(items);
    b.finish(root)
}
fn queue_query() -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let items = vec![b.add(Value::None), b.bytes(b"QC")];
    let root = b.tuple(items);
    b.finish(root)
}
fn vip_key(username: &str) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let items = vec![b.add(Value::None), b.bytes(b"VK"), b.bytes(&crypto_hash_casefold_unicode(username)?)];
    let root = b.tuple(items);
    b.finish(root)
}
fn crypto_context(key_version: &[u8; 20], session_key: &[u8]) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let version = b.bytes(key_version);
    let key = b.bytes(session_key);
    let settings = b.dict(vec![(b"crypting_sessionkey", key)]);
    let root = b.tuple(vec![version, settings]);
    b.finish(root)
}
fn credentials(challenge: &[u8; 64], username: &str, password: Option<&str>) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let challenge = b.bytes(challenge);
    let macho = b.int(MACHO);
    let version = b.add(Value::Float(BOOT_VERSION));
    let build = b.int(BUILD);
    let codename = b.bytes(CODENAME);
    let region = b.bytes(REGION);
    let name = b.add(Value::Unicode(username.to_owned()));
    let (pass, hash) = match password {
        None => {
            // The first packet carries the password's hash, never the password.
            let hash = crypto_hash_casefold_unicode(username)?;
            (b.add(Value::None), b.bytes(&hash))
        }
        Some(p) => (b.add(Value::Unicode(p.to_owned())), b.add(Value::None)),
    };
    let language = b.bytes(b"EN");
    let affiliate = b.int(0);
    let d = b.dict(vec![
        (b"macho_version", macho),
        (b"boot_version", version),
        (b"boot_build", build),
        (b"boot_codename", codename),
        (b"boot_region", region),
        (b"user_name", name),
        (b"user_password", pass),
        (b"user_password_hash", hash),
        (b"user_languageid", language),
        (b"user_affiliateid", affiliate),
    ]);
    let root = b.tuple(vec![challenge, d]);
    b.finish(root)
}
fn proof(digest: &[u8; 20]) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    let items = vec![b.bytes(digest), b.bytes(b""), b.int(MACHO)];
    let root = b.tuple(items);
    b.finish(root)
}
fn plain_bytes(frame: &[u8], table: &[Vec<u8>]) -> Option<Vec<u8>> {
    let g = decode(frame, BIG).ok()?;
    resolve_bytes(&g, g.root, table).ok().map(<[u8]>::to_vec)
}
fn describe(frame: &[u8]) -> String {
    match decode(frame, BIG) {
        Ok(g) => short(&g),
        Err(_) => format!("{} undecodable bytes", frame.len()),
    }
}
fn short(g: &Graph) -> String {
    render(g, g.root, 0).chars().take(300).collect()
}

// ---------------------------------------------------------------- the client's calls

struct Step {
    label: String,
    packet: Graph,
    /// Where it sat in the capture (a fraction for the added detail call).
    frame: f64,
    reply_frame: f64,
    /// Steps whose replies the real client had before it sent this one.
    wait_for: Vec<usize>,
    /// Session changes the real client had seen before it sent this one.
    session_changes: usize,
    /// The captured reply, kept when it hands out bound objects to map.
    reply: Option<Graph>,
}
struct Plan {
    steps: Vec<Step>,
    by_call: HashMap<i128, usize>,
    docked: bool,
    /// The GetCharactersToSelect step, and the step whose reply is the selection
    /// screen (the pilot's details).
    character_list: usize,
    selection: usize,
    recorded_character: i128,
    /// The captured session's IDs (charid, shipid, stationid, ...).
    recorded_session: HashMap<Vec<u8>, i128>,
}
struct Frame {
    inbound: bool,
    packet: Packet,
    label: String,
}
struct Packet {
    kind: i128,
    call: Option<i128>,
    graph: Graph,
}

fn build_plan(capture: &Path, table: &[Vec<u8>], docked: bool) -> Result<Plan> {
    let text = std::fs::read_to_string(capture)?;
    let mut frames = Vec::new();
    for line in text.lines() {
        let row: serde_json::Value = serde_json::from_str(line)?;
        let bytes = unhex(row["hex"].as_str().context("hex")?)?;
        let packet = parse_packet(&unpack_macho(&bytes, MAX_FRAME)?)?;
        let inbound = row["dir"] == "in";
        let label = if inbound { call_label(&packet.graph, table) } else { String::new() };
        frames.push(Frame { inbound, packet, label });
    }
    let mut reply_at = HashMap::new();
    for (i, f) in frames.iter().enumerate() {
        if !f.inbound
            && matches!(f.packet.kind, CALL_RSP | ERROR_RESPONSE | PING_RSP)
            && let Some(call) = f.packet.call
        {
            reply_at.entry(call).or_insert(i);
        }
    }
    let find = |from: usize, method: &str| {
        (from..frames.len())
            .find(|&i| frames[i].inbound && frames[i].label.ends_with(method))
            .with_context(|| format!("the capture has no {method} call"))
    };
    let list = find(0, ".GetCharactersToSelect")?;
    let select = find(list, ".SelectCharacterID")?;
    let end = find(select, ".SubmitStats")?;
    let mut chosen: Vec<usize> = (0..=list).filter(|&i| frames[i].inbound).collect();
    if docked {
        chosen.extend((select..=end).filter(|&i| {
            frames[i].inbound && matches!(frames[i].packet.kind, CALL_REQ | PING_REQ)
        }));
    }
    let changes_before = |frame: f64| {
        frames
            .iter()
            .enumerate()
            .filter(|(i, f)| !f.inbound && f.packet.kind == SESSION_CHANGE && (*i as f64) < frame)
            .count()
    };
    let mut steps = Vec::new();
    let mut character_list = 0;
    let mut selection = 0;
    for &i in &chosen {
        let f = &frames[i];
        let reply_frame = f.packet.call.and_then(|c| reply_at.get(&c)).map_or(f64::INFINITY, |&r| r as f64);
        let reply = f
            .packet
            .call
            .and_then(|c| reply_at.get(&c))
            .map(|&r| &frames[r].packet.graph)
            .filter(|g| carries_oid(g))
            .cloned();
        steps.push(Step {
            label: f.label.clone(),
            packet: f.packet.graph.clone(),
            frame: i as f64,
            reply_frame,
            wait_for: Vec::new(),
            session_changes: changes_before(i as f64),
            reply,
        });
        if i == list {
            character_list = steps.len() - 1;
            // A returning pilot's selection screen loads their details.
            let max_call = frames.iter().filter_map(|f| f.packet.call).max().unwrap_or(0);
            let frame = reply_at.get(&f.packet.call.context("call ID")?).copied().unwrap_or(i) as f64 + 0.25;
            steps.push(Step {
                label: "charUnboundMgr.GetCharacterToSelect".into(),
                packet: detail_call(&frames[select].packet.graph, max_call + 1)?,
                frame,
                reply_frame: frame + 0.25,
                wait_for: Vec::new(),
                session_changes: changes_before(frame),
                reply: None,
            });
            selection = steps.len() - 1;
        }
    }
    for i in 0..steps.len() {
        let wait: Vec<usize> = (0..i).filter(|&j| steps[j].reply_frame < steps[i].frame).collect();
        steps[i].wait_for = wait;
    }
    let mut by_call = HashMap::new();
    for (i, s) in steps.iter().enumerate() {
        if let Some(call) = parse_packet_graph(&s.packet).call {
            by_call.insert(call, i);
        }
    }
    let recorded_character = select_argument(&frames[select].packet.graph).context("selected character")?;
    let mut recorded_session = HashMap::new();
    for f in &frames[..=end] {
        if !f.inbound && f.packet.kind == SESSION_CHANGE {
            for (key, value) in session_change(&f.packet.graph, table) {
                if value >= MIN_ID {
                    recorded_session.insert(key, value);
                }
            }
        }
    }
    Ok(Plan {
        steps,
        by_call,
        docked,
        character_list,
        selection,
        recorded_character,
        recorded_session,
    })
}
/// GetCharacterToSelect(characterID): the SelectCharacterID call with the detail
/// method and only the character argument.
fn detail_call(select: &Graph, call_id: i128) -> Result<Graph> {
    let mut g = select.clone();
    let fields = packet_fields(&g).context("packet")?.to_vec();
    let source = instance_state(&g, fields[1]).context("source address")?.to_vec();
    g.nodes[source[2]] = Value::Long(long_bytes(call_id));
    let payload = items(&g, fields[4]).context("payload")?.to_vec();
    let inner_at = items(&g, payload[0]).context("payload")?[1];
    let Value::Stream(bytes) = &g.nodes[inner_at] else { bail!("call stream") };
    let mut inner = decode(bytes, BIG)?;
    let call = items(&inner, inner.root).context("call tuple")?.to_vec();
    let args = items(&inner, call[2]).context("arguments")?.to_vec();
    inner.nodes[call[1]] = Value::Bytes(b"GetCharacterToSelect".to_vec());
    let one = push(&mut inner, Value::Tuple(vec![args[0]]));
    let Value::Tuple(call_items) = &mut inner.nodes[inner.root] else { bail!("call tuple") };
    call_items[2] = one;
    g.nodes[inner_at] = Value::Stream(encode_legacy(&inner, BIG)?);
    Ok(g)
}
fn select_argument(select: &Graph) -> Option<i128> {
    let inner = call_stream(select)?;
    let call = items(&inner, inner.root)?;
    let args = items(&inner, call[2])?;
    number(&inner, args[0])
}

fn parse_packet(plain: &[u8]) -> Result<Packet> {
    let graph = match decode(plain, BIG) {
        Ok(graph) => graph,
        Err(error) => {
            keep_undecodable(plain, &error);
            return Err(error.into());
        }
    };
    let Packet { kind, call, .. } = parse_packet_graph(&graph);
    ensure!(kind >= 0, "not a macho packet: {}", short(&graph));
    Ok(Packet { kind, call, graph })
}
/// Keep the first few frames that would not decode, decrypted, for inspection.
fn keep_undecodable(plain: &[u8], error: &dyn std::fmt::Display) {
    static KEPT: AtomicUsize = AtomicUsize::new(0);
    let n = KEPT.fetch_add(1, Ordering::Relaxed);
    if n >= 5 {
        return;
    }
    let dir = std::path::Path::new("_local/rush-dumps");
    let path = dir.join(format!("undecodable-{n}.bin"));
    if std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, plain)).is_ok() {
        eprintln!("  undecodable frame ({error}, {} bytes) kept in {}", plain.len(), path.display());
    }
}
/// A packet's kind, and the call it makes (a request's source) or answers (a
/// reply's destination).
fn parse_packet_graph(g: &Graph) -> Packet {
    let empty = Graph { root: 0, nodes: Vec::new() };
    let Some(f) = packet_fields(g) else {
        return Packet { kind: -1, call: None, graph: empty };
    };
    let kind = f.first().and_then(|&n| number(g, n)).unwrap_or(-1);
    let side = if matches!(kind, CALL_REQ | PING_REQ | NOTIFICATION) { 1 } else { 2 };
    let call = f
        .get(side)
        .and_then(|&a| instance_state(g, a))
        .filter(|a| a.len() >= 3 && number(g, a[0]) == Some(2))
        .and_then(|a| number(g, a[2]));
    Packet { kind, call, graph: empty }
}
fn call_stream(g: &Graph) -> Option<Graph> {
    let f = packet_fields(g)?;
    let payload = items(g, *f.get(4)?)?;
    let first = items(g, *payload.first()?)?;
    let Value::Stream(bytes) = node(g, *first.get(1)?)? else { return None };
    decode(bytes, BIG).ok()
}
/// "service.Method" (or "service.MachoBindObject:Method"; "bound.Method" on a bound
/// object), for reports.
fn call_label(g: &Graph, table: &[Vec<u8>]) -> String {
    let Some(f) = packet_fields(g) else { return "?".into() };
    if f.first().and_then(|&n| number(g, n)) == Some(PING_REQ) {
        return "machoNet.Ping".into();
    }
    let service = f
        .get(2)
        .and_then(|&a| instance_state(g, a))
        .and_then(|a| {
            let at = if number(g, a[0]) == Some(8) { 1 } else { 2 };
            a.get(at).and_then(|&n| resolve_bytes(g, n, table).ok())
        })
        .map_or_else(|| "bound".to_owned(), |s| String::from_utf8_lossy(s).into_owned());
    let Some(inner) = call_stream(g) else { return format!("{service}.?") };
    let Some(call) = items(&inner, inner.root) else { return format!("{service}.?") };
    let method = call
        .get(1)
        .and_then(|&n| resolve_bytes(&inner, n, table).ok())
        .map_or_else(|| "?".to_owned(), |s| String::from_utf8_lossy(s).into_owned());
    if method == "MachoBindObject"
        && let Some(nested) = call
            .get(2)
            .and_then(|&a| items(&inner, a))
            .and_then(|a| a.get(1).copied())
            .and_then(|n| items(&inner, n))
            .and_then(|n| n.first().copied())
            .and_then(|n| resolve_bytes(&inner, n, table).ok())
    {
        return format!("{service}.MachoBindObject:{}", String::from_utf8_lossy(nested));
    }
    format!("{service}.{method}")
}
fn session_change(g: &Graph, table: &[Vec<u8>]) -> Vec<(Vec<u8>, i128)> {
    let Some(entries) = packet_fields(g)
        .and_then(|f| items(g, *f.get(4)?))
        .and_then(|p| items(g, *p.get(1)?))
        .and_then(|c| match node(g, *c.get(1)?)? {
            Value::Dict(entries) => Some(entries.clone()),
            _ => None,
        })
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|(k, v)| {
            let key = resolve_bytes(g, *k, table).ok()?.to_vec();
            let new = number(g, *items(g, *v)?.get(1)?)?;
            Some((key, new))
        })
        .collect()
}
/// A pushed notification's broadcast name (its destination's), or its kind.
fn push_name(g: &Graph, table: &[Vec<u8>]) -> String {
    let f = packet_fields(g);
    let kind = f.and_then(|f| f.first()).and_then(|&n| number(g, n)).unwrap_or(-1);
    let name = f
        .and_then(|f| f.get(2).copied())
        .and_then(|a| instance_state(g, a))
        .filter(|a| number(g, a[0]) == Some(4))
        .and_then(|a| a.get(1).copied())
        .and_then(|n| resolve_bytes(g, n, table).ok())
        .map(|b| String::from_utf8_lossy(b).into_owned());
    match (name, kind) {
        (Some(name), _) => name,
        (None, SESSION_CHANGE) => "SessionChange".into(),
        (None, kind) => format!("kind {kind}"),
    }
}
/// What an error reply says, short.
fn error_reason(g: &Graph) -> String {
    let text = packet_fields(g)
        .and_then(|f| f.get(4).copied())
        .map_or_else(|| short(g), |payload| render(g, payload, 0));
    text.chars().take(160).collect()
}
fn reply_body(g: &Graph) -> Option<Graph> {
    let f = packet_fields(g)?;
    let p = items(g, *f.get(4)?)?;
    match node(g, *p.first()?)? {
        Value::Bytes(b) => decode(b, BIG).ok(),
        _ => None,
    }
}
fn first_character(g: &Graph, table: &[Vec<u8>]) -> Option<i128> {
    let body = reply_body(g)?;
    for (id, value) in body.nodes.iter().enumerate() {
        if let Value::DbRow { .. } = value {
            let (columns, cells) = dbrow_cells(&body, id).ok()?;
            for (column, cell) in columns.iter().zip(cells) {
                if resolve_bytes(&body, column.name, table).ok()? == b"characterID" {
                    return match cell {
                        DbCell::Signed(v) => Some(v.into()),
                        DbCell::Unsigned(v) => Some(v.into()),
                        _ => None,
                    };
                }
            }
        }
    }
    None
}
fn carries_oid(g: &Graph) -> bool {
    g.nodes.iter().any(|v| match v {
        Value::Bytes(b) if b.starts_with(b"N=") => true,
        Value::Bytes(b) | Value::Stream(b) if b.first() == Some(&0x7e) => {
            decode(b, BIG).is_ok_and(|inner| carries_oid(&inner))
        }
        _ => false,
    })
}
/// Walk a captured reply and the live one side by side; each bound object the live
/// one hands out replaces the captured one in later calls.
fn align(rec: &Graph, r: NodeId, live: &Graph, l: NodeId, oids: &mut HashMap<Vec<u8>, Vec<u8>>, depth: usize) {
    if depth > 48 {
        return;
    }
    let pairs = |a: &[NodeId], b: &[NodeId], oids: &mut HashMap<Vec<u8>, Vec<u8>>| {
        for (x, y) in a.iter().zip(b) {
            align(rec, *x, live, *y, oids, depth + 1);
        }
    };
    match (node(rec, r), node(live, l)) {
        (Some(Value::Bytes(a)), Some(Value::Bytes(b))) => {
            if a.starts_with(b"N=") && b.starts_with(b"N=") {
                oids.entry(a.clone()).or_insert_with(|| b.clone());
            } else if a.first() == Some(&0x7e) && b.first() == Some(&0x7e) {
                if let (Ok(x), Ok(y)) = (decode(a, BIG), decode(b, BIG)) {
                    align(&x, x.root, &y, y.root, oids, depth + 1);
                }
            }
        }
        (Some(Value::Stream(a)), Some(Value::Stream(b))) => {
            if let (Ok(x), Ok(y)) = (decode(a, BIG), decode(b, BIG)) {
                align(&x, x.root, &y, y.root, oids, depth + 1);
            }
        }
        (Some(Value::Tuple(a) | Value::List(a)), Some(Value::Tuple(b) | Value::List(b))) => pairs(a, b, oids),
        (Some(Value::Dict(a)), Some(Value::Dict(b))) => {
            for ((ka, va), (kb, vb)) in a.iter().zip(b) {
                align(rec, *ka, live, *kb, oids, depth + 1);
                align(rec, *va, live, *vb, oids, depth + 1);
            }
        }
        (Some(Value::Instance { state: a, .. }), Some(Value::Instance { state: b, .. }))
        | (Some(Value::Callback { data: a }), Some(Value::Callback { data: b })) => {
            align(rec, *a, live, *b, oids, depth + 1)
        }
        (
            Some(Value::Reduce { data: a, list: la, .. } | Value::NewObj { data: a, list: la, .. }),
            Some(Value::Reduce { data: b, list: lb, .. } | Value::NewObj { data: b, list: lb, .. }),
        ) => {
            align(rec, *a, live, *b, oids, depth + 1);
            pairs(la, lb, oids);
        }
        _ => {}
    }
}
/// Put this pilot's own IDs and bound objects where the capture has the captured ones.
fn substitute(g: &mut Graph, live: &Live) -> Result<()> {
    for i in 0..g.nodes.len() {
        let replacement = match &g.nodes[i] {
            Value::Int(n) if i128::from(*n) >= MIN_ID => {
                live.ids.get(&i128::from(*n)).map(|v| Value::Int(*v as i64))
            }
            Value::Long(b) => long_value(b)
                .filter(|n| *n >= MIN_ID)
                .and_then(|n| live.ids.get(&n))
                .map(|v| Value::Long(long_bytes(*v))),
            Value::Bytes(b) if b.starts_with(b"N=") => live.oids.get(b).map(|v| Value::Bytes(v.clone())),
            Value::Stream(b) => {
                let mut inner = decode(b, BIG)?;
                substitute(&mut inner, live)?;
                Some(Value::Stream(encode_legacy(&inner, BIG)?))
            }
            _ => None,
        };
        if let Some(value) = replacement {
            g.nodes[i] = value;
        }
    }
    Ok(())
}
/// A packet's user ID field is the pilot's account.
fn set_user(g: &mut Graph, user: i64) {
    if let Some(at) = packet_fields(g).and_then(|f| f.get(3).copied())
        && matches!(g.nodes.get(at), Some(Value::Int(_)))
    {
        g.nodes[at] = Value::Int(user);
    }
}

// ---------------------------------------------------------------- graph helpers

fn node(g: &Graph, n: NodeId) -> Option<&Value> {
    g.nodes.get(n)
}
fn items(g: &Graph, n: NodeId) -> Option<&[NodeId]> {
    match node(g, n)? {
        Value::Tuple(v) | Value::List(v) => Some(v),
        _ => None,
    }
}
fn instance_state(g: &Graph, n: NodeId) -> Option<&[NodeId]> {
    match node(g, n)? {
        Value::Instance { state, .. } => items(g, *state),
        _ => None,
    }
}
fn packet_fields(g: &Graph) -> Option<&[NodeId]> {
    instance_state(g, g.root)
}
fn number(g: &Graph, n: NodeId) -> Option<i128> {
    match node(g, n)? {
        Value::Int(v) => Some((*v).into()),
        Value::Long(b) => long_value(b),
        Value::Bool(b) => Some((*b).into()),
        _ => None,
    }
}
fn dict_get(g: &Graph, d: NodeId, key: &[u8], table: &[Vec<u8>]) -> Option<NodeId> {
    match node(g, d)? {
        Value::Dict(entries) => entries
            .iter()
            .find(|(k, _)| resolve_bytes(g, *k, table).ok() == Some(key))
            .map(|(_, v)| *v),
        _ => None,
    }
}
fn long_value(b: &[u8]) -> Option<i128> {
    if b.len() > 16 {
        return None;
    }
    let fill = if b.last().is_some_and(|x| x & 0x80 != 0) { 0xff } else { 0 };
    let mut v = [fill; 16];
    v[..b.len()].copy_from_slice(b);
    Some(i128::from_le_bytes(v))
}
fn long_bytes(v: i128) -> Vec<u8> {
    let all = v.to_le_bytes();
    let mut len = 16;
    while len > 1 {
        let (top, next) = (all[len - 1], all[len - 2]);
        if (top == 0 && next & 0x80 == 0) || (top == 0xff && next & 0x80 != 0) {
            len -= 1;
        } else {
            break;
        }
    }
    all[..len].to_vec()
}

// ---------------------------------------------------------------- report

fn percentiles(mut v: Vec<f64>) -> String {
    if v.is_empty() {
        return "none".into();
    }
    v.sort_by(f64::total_cmp);
    let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    let ms = |x: f64| {
        if x >= 1000.0 { format!("{:.2} s", x / 1000.0) } else { format!("{x:.0} ms") }
    };
    format!(
        "{} ok   median {}   p90 {}   p99 {}   slowest {}",
        v.len(),
        ms(at(0.5)),
        ms(at(0.9)),
        ms(at(0.99)),
        ms(v[v.len() - 1])
    )
}
fn report(context: &Rush, o: &Options, results: &[Outcome], wall: Duration) {
    let ms = |d: &Option<Duration>| d.map(|d| d.as_secs_f64() * 1000.0);
    eprintln!();
    eprintln!(
        "=== login rush: {} pilots, {}, {} ===",
        o.pilots,
        if o.docked { "login -> select -> docked" } else { "login -> character selection" },
        if o.rate > 0.0 { format!("{} per second", o.rate) } else { "all at once".into() }
    );
    eprintln!("  everyone through:  {:.2} s", wall.as_secs_f64());
    eprintln!("  logged in (password checked):  {}", percentiles(results.iter().filter_map(|r| ms(&r.authenticated)).collect()));
    eprintln!("  at character selection:        {}", percentiles(results.iter().filter_map(|r| ms(&r.selection)).collect()));
    if o.docked {
        eprintln!("  docked in station:             {}", percentiles(results.iter().filter_map(|r| ms(&r.docked)).collect()));
    }
    let finished = results.iter().filter(|r| r.failure.is_none()).count();
    eprintln!(
        "  throughput: {:.0} pilots/s through; {} frames pushed to pilots",
        finished as f64 / wall.as_secs_f64(),
        context.counts.pushed.load(Ordering::Relaxed)
    );
    let mut failures: HashMap<(Stage, String), usize> = HashMap::new();
    for r in results {
        if let Some((stage, why)) = &r.failure {
            *failures.entry((*stage, why.chars().take(140).collect())).or_default() += 1;
        }
    }
    if failures.is_empty() {
        eprintln!("  failures: none");
    } else {
        let mut f: Vec<_> = failures.into_iter().collect();
        f.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!("  failures: {}", f.iter().map(|x| x.1).sum::<usize>());
        for ((stage, why), n) in f.iter().take(12) {
            eprintln!("    {n:6} at {stage:?}: {why}");
        }
    }
    let errors = context.server_errors.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !errors.is_empty() {
        let mut e: Vec<_> = errors.iter().collect();
        e.sort_by(|a, b| b.1.cmp(a.1));
        eprintln!("  server error replies:");
        for (what, n) in e.iter().take(12) {
            eprintln!("    {n:6} x {what}");
        }
    }
    let pushes = context.pushes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !pushes.is_empty() {
        let mut p: Vec<_> = pushes.iter().collect();
        p.sort_by(|a, b| b.1.cmp(a.1));
        eprintln!(
            "  pushed while logging in, by notification: {}",
            p.iter().take(8).map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ")
        );
    }
    let latencies = context.latencies.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut calls: Vec<(String, f64, f64, f64)> = latencies
        .iter()
        .map(|(label, v)| {
            let mut v: Vec<f64> = v.iter().map(|x| f64::from(*x)).collect();
            v.sort_by(f64::total_cmp);
            let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
            (label.clone(), at(0.5), at(0.99), v[v.len() - 1])
        })
        .collect();
    calls.sort_by(|a, b| b.2.total_cmp(&a.2));
    eprintln!("  slowest calls under the rush (send -> reply, as each pilot saw it):");
    for (label, p50, p99, max) in calls.iter().take(15) {
        eprintln!("    {label:52} median {p50:8.1} ms   p99 {p99:8.1} ms   slowest {max:8.1} ms");
    }
    eprintln!();
}

// ---------------------------------------------------------------- inspect

fn unhex(text: &str) -> Result<Vec<u8>> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}
fn inspect(path: &PathBuf) -> Result<()> {
    let text = std::fs::read_to_string(path)?;
    for (index, line) in text.lines().enumerate() {
        let row: serde_json::Value = serde_json::from_str(line)?;
        let bytes = unhex(row["hex"].as_str().context("hex")?)?;
        let bytes = unpack_macho(&bytes, BIG.bytes).unwrap_or(bytes);
        let rendered = match decode(&bytes, BIG) {
            Ok(graph) => render(&graph, graph.root, 0),
            Err(error) => format!("undecodable ({error}): {}", hex_head(&bytes)),
        };
        let rendered: String = rendered.chars().take(1500).collect();
        println!(
            "#{index} {} {:.3}s {}B: {rendered}",
            row["dir"].as_str().unwrap_or("?"),
            row["t_us"].as_f64().unwrap_or(0.0) / 1e6,
            bytes.len()
        );
    }
    Ok(())
}
fn hex_head(bytes: &[u8]) -> String {
    bytes.iter().take(48).map(|b| format!("{b:02x}")).collect()
}
fn render(g: &Graph, id: usize, depth: usize) -> String {
    if depth > 24 {
        return "...".into();
    }
    let list = |v: &[NodeId]| v.iter().map(|i| render(g, *i, depth + 1)).collect::<Vec<_>>().join(", ");
    let pairs = |v: &[(NodeId, NodeId)]| {
        v.iter()
            .map(|(k, x)| format!("{}: {}", render(g, *k, depth + 1), render(g, *x, depth + 1)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match g.nodes.get(id) {
        None => "?".into(),
        Some(Value::None) => "None".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Int(n)) => n.to_string(),
        Some(Value::Float(f)) => format!("{f}"),
        Some(Value::Bytes(b)) if b.len() <= 64 && b.iter().all(|c| (32..127).contains(c)) => {
            format!("b{:?}", String::from_utf8_lossy(b))
        }
        Some(Value::Bytes(b)) if b.first() == Some(&0x7e) => match decode(b, BIG) {
            Ok(inner) => format!("Marshal<{}>", render(&inner, inner.root, depth + 1)),
            Err(_) => format!("bytes[{}]", b.len()),
        },
        Some(Value::Bytes(b)) => format!("bytes[{}]", b.len()),
        Some(Value::Unicode(t)) => format!("u{t:?}"),
        Some(Value::UnicodeUnits(u)) => format!("units[{}]", u.len()),
        Some(Value::StringTable(i)) => format!("T{i}"),
        Some(Value::Long(b)) => long_value(b).map_or_else(|| format!("long[{}]", b.len()), |v| format!("L{v}")),
        Some(Value::Tuple(v)) => format!("({})", list(v)),
        Some(Value::List(v)) => format!("[{}]", list(v)),
        Some(Value::Dict(v)) => format!("{{{}}}", pairs(v)),
        Some(Value::Global(name)) => format!("G:{}", String::from_utf8_lossy(name)),
        Some(Value::Instance { class, state }) => {
            format!("Inst({} {})", render(g, *class, depth + 1), render(g, *state, depth + 1))
        }
        Some(Value::Reduce { data, list: l, dict }) => {
            format!("Reduce({} list{} dict{})", render(g, *data, depth + 1), l.len(), dict.len())
        }
        Some(Value::NewObj { data, list: l, dict }) => {
            format!("NewObj({} list[{}] dict[{}])", render(g, *data, depth + 1), list(l), pairs(dict))
        }
        Some(Value::Stream(b)) => match decode(b, BIG) {
            Ok(inner) => format!("Stream<{}>", render(&inner, inner.root, depth + 1)),
            Err(_) => format!("stream[{}]", b.len()),
        },
        Some(Value::Callback { data }) => format!("Callback({})", render(g, *data, depth + 1)),
        Some(Value::DbRow { packed, objects, .. }) => {
            format!("DbRow(packed[{}] objects[{}])", packed.len(), objects.len())
        }
    }
}
