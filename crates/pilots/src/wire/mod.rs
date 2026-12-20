//! One bounded, ordered request stream per actual client. Notifications continue
//! to update perception while waiting for replies, moving or off duty.
mod inventories;
pub mod link;
pub mod recent;
#[cfg(test)]
pub mod test_rows;
pub mod travel;
mod values;
#[cfg(feature = "day-test")]
pub(crate) mod volume;
use crate::sight::Sight;
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER};
use crucysian_protocol::{
    Graph, Value, decode, encode_legacy,
    exceptions::PublicError,
    macho::{Address, Body, Packet},
    object_refs::{OidEntry, OidMetadata, build_oid_oob, positive_ref_id},
    rpc::{build_object_request_payload, build_service_request_payload, decode_service_response},
};
use link::{Endpoint, Link};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;
use values::Strings;
pub use values::{Arg, Arg::*, Handle, Node, Reply, tag};
pub(crate) use values::{LIMITS, checked_rows};

#[derive(Default, Clone, Debug)]
pub struct Session {
    user: i64,
    client: i64,
    proxy: i64,
    sid: i64,
    pub role: i64,
    pub character: i64,
    pub race: i64,
    pub ship: i64,
    pub station: i64,
    pub system: i64,
    pub corp: i64,
    pub region: i64,
    pub alliance: i64,
}
impl Session {
    fn apply(&mut self, g: &Graph, p: Packet, t: &[Vec<u8>]) -> Result<bool> {
        let at = |id| Node { g, t, id };
        let Body::SessionChange { sid, change, .. } = p.body else {
            bail!("Missing session update")
        };
        let Address::Node { node_id, .. } = p.source else {
            bail!("Invalid host")
        };
        let Address::Client { client_id, .. } = p.destination else {
            bail!("Invalid client")
        };
        ensure!(
            at(p.user_id).integer() == Some(self.user),
            "Account changed during login"
        );
        let id = at(sid).integer().context("Missing session ID")?;
        let client = at(client_id).integer().context("No client ID")?;
        let proxy = at(node_id).integer().context("No host node")?;
        ensure!(
            self.sid == 0 || (self.sid, self.client, self.proxy) == (id, client, proxy),
            "Unexpected change of login identity"
        );
        let previous = (
            self.character,
            self.ship,
            self.station,
            self.system,
            self.corp,
            self.alliance,
        );
        self.sid = id;
        self.client = client;
        self.proxy = proxy;
        let changes = at(change).index(1).context("Invalid session fields")?;
        for (key, pair) in changes.pairs() {
            let Some(k) = key.text() else { continue };
            let field = match k {
                "role" => &mut self.role,
                "charid" => &mut self.character,
                "raceID" => &mut self.race,
                "shipid" => &mut self.ship,
                "stationid" => &mut self.station,
                "solarsystemid2" => &mut self.system,
                "corpid" => &mut self.corp,
                "regionid" => &mut self.region,
                "allianceid" => &mut self.alliance,
                _ => continue,
            };
            let value = pair.index(1).context("Invalid session field")?;
            *field = if value.none() {
                0
            } else {
                value.integer().context("Unsupported session value")?
            };
        }
        ensure!(
            self.role as u64 == (ROLE_LOGIN | ROLE_PLAYER).bits(),
            "Player Bots refuse privileged accounts"
        );
        Ok(previous
            != (
                self.character,
                self.ship,
                self.station,
                self.system,
                self.corp,
                self.alliance,
            ))
    }
    pub fn place(&self) -> Arg {
        Tuple(if self.station != 0 {
            vec![I(self.station), I(15)]
        } else {
            vec![I(self.system), I(5)]
        })
    }
}

#[derive(Clone, Debug)]
pub struct Refused {
    pub method: &'static str,
    pub reason: String,
    pub error: Option<PublicError>,
}
impl Refused {
    pub fn busy(&self) -> bool {
        self.error == Some(PublicError::Busy)
    }
    pub fn travel_fault(&self) -> bool {
        matches!(self.method, "Undock" | "CmdDock" | "CmdStargateJump")
            && self.error == Some(PublicError::InternalError)
    }
    /// A prior run may have stopped between consuming ore and delivery.
    /// A failed cargo move or listing can be the first evidence, long
    /// before an undock. This only warrants a fresh station read.
    pub fn check_refinery(&self) -> bool {
        matches!(
            (self.method, self.error),
            ("Undock", Some(PublicError::Busy))
                | ("Add" | "PlaceCharOrder", Some(PublicError::InternalError))
        )
    }
}
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} · {}", self.method, self.reason)
    }
}
impl std::error::Error for Refused {}
// The text shown to a pilot is best-effort. Only a matching wrapped error
// for this call can influence recovery.
fn server_refusal(
    command: Option<i64>,
    code: Option<i64>,
    payload: Node<'_>,
) -> Option<PublicError> {
    use crucysian_protocol::exceptions::runtime_error;
    use std::sync::LazyLock;
    static BUSY: LazyLock<Option<Vec<u8>>> =
        LazyLock::new(|| runtime_error(PublicError::Busy).ok());
    static INTERNAL: LazyLock<Option<Vec<u8>>> =
        LazyLock::new(|| runtime_error(PublicError::InternalError).ok());
    if command != Some(6)
        || code != Some(crucysian_protocol::macho::ERROR_WRAPPED_EXCEPTION)
        || !matches!(payload.value(), Value::Tuple(items) if items.len() == 1)
    {
        return None;
    }
    match payload.index(0)?.value() {
        Value::Bytes(bytes) if BUSY.as_ref() == Some(bytes) => Some(PublicError::Busy),
        Value::Bytes(bytes) if INTERNAL.as_ref() == Some(bytes) => Some(PublicError::InternalError),
        _ => None,
    }
}
fn rejection(payload: Node<'_>) -> String {
    let Some(bytes) = payload.index(0).and_then(Node::bytes) else {
        return "Request declined".into();
    };
    let Ok(inner) = decode(bytes, LIMITS) else {
        return "Request declined".into();
    };
    for v in inner.nodes {
        if let Value::Bytes(b) = v
            && (1..=96).contains(&b.len())
            && b.iter()
                .all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(c))
        {
            return String::from_utf8_lossy(&b).to_string();
        }
    }
    "Request declined".into()
}

// Host-wide counters. One millisecond through 1 s, ten through 10 s,
// then a hundred through the RPC timeout. The upper bound is always
// within 1% for a long call and never crosses an admission threshold.
const LATENCY_MAX_MS: usize = 64_000;
const LATENCY_BUCKETS: usize = latency_bin(LATENCY_MAX_MS) + 1;
type Permit<'a> = tokio::sync::SemaphorePermit<'a>;

/// Only the local queue may be abandoned. Keep the original position
/// across checks, including a partially acquired pair of permits.
async fn while_needed<T>(turn: impl Future<Output = T>, needed: impl Fn() -> bool) -> Option<T> {
    tokio::pin!(turn);
    while needed() {
        if let Ok(v) = timeout(Duration::from_millis(500), turn.as_mut()).await {
            return needed().then_some(v);
        }
    }
    None
}
pub struct Latencies {
    buckets: [std::sync::atomic::AtomicUsize; LATENCY_BUCKETS],
    // The service has one shared writer. Limit routine station requests
    // independently from flight and the existing station transition lanes.
    station: tokio::sync::Semaphore,
    lookups: tokio::sync::Semaphore,
    market_writes: tokio::sync::Semaphore,
    settlement: tokio::sync::Semaphore,
    // A flight changing context consumes the same SQL writer regardless
    // of which gate or station it uses. Keep independent directions so
    // a burst of jumps or launches never holds up a ship docking.
    gates: tokio::sync::Semaphore,
    launches: tokio::sync::Semaphore,
    returns: tokio::sync::Semaphore,
    background: tokio::sync::Semaphore,
    trips: std::sync::Mutex<travel::Travel>,
    local: [std::sync::atomic::AtomicUsize; LATENCY_BUCKETS],
    // Only slow calls take this lock. Keys are static method names from our
    // client code. Never retain a request, a reply or a pilot identifier.
    slow: std::sync::Mutex<HashMap<&'static str, (u64, u64)>>,
}
impl Default for Latencies {
    fn default() -> Self {
        Self::new(4)
    }
}
impl Latencies {
    pub fn new(threads: usize) -> Self {
        let width = (threads / 2).clamp(2, 12);
        Self {
            buckets: std::array::from_fn(|_| Default::default()),
            station: tokio::sync::Semaphore::new(width),
            lookups: tokio::sync::Semaphore::new(width.min(6)),
            market_writes: tokio::sync::Semaphore::new(width - 1),
            settlement: tokio::sync::Semaphore::new((width / 3).max(1)),
            gates: tokio::sync::Semaphore::new((threads * 2).clamp(24, 48)),
            launches: tokio::sync::Semaphore::new(width),
            returns: tokio::sync::Semaphore::new(width * 2),
            background: tokio::sync::Semaphore::new((threads / 3).clamp(1, 8)),
            trips: Default::default(),
            local: std::array::from_fn(|_| Default::default()),
            slow: Default::default(),
        }
    }
    /// A ship never queues behind market work. Leave optional reads due
    /// for a later turn if another pilot is already waiting on the disk.
    pub fn background(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.background.try_acquire().ok()
    }
    async fn turn(&self, station: i64, method: &str) -> Option<(Permit<'_>, Option<Permit<'_>>)> {
        if station <= 0 || matches!(method, "Undock" | "SelectCharacterID") {
            return None;
        }
        let start = Instant::now();
        // A series of fills can hold the shared writer while it settles both
        // wallets. Wait here first so another station call can still run.
        // Include both waits in the owner's station queue measurement.
        let write = if matches!(
            method,
            "PlaceCharOrder" | "ModifyCharOrder" | "CancelCharOrder"
        ) {
            Some(
                self.market_writes
                    .acquire()
                    .await
                    .expect("permanent order pool"),
            )
        } else if matches!(
            method,
            "GetEndOfTraining" | "GetSkillQueueAndFreePoints" | "Reprocess" | "GetQuotes"
        ) {
            // These can wait for a prior skill update or for a refinery
            // transaction to settle. Queue them before taking a station
            // permit, so they cannot strand every pilot in the same line.
            Some(
                self.settlement
                    .acquire()
                    .await
                    .expect("permanent settlement pool"),
            )
        } else {
            None
        };
        // A slow market read and an inventory transfer can occupy the whole
        // station window on a four-thread host. Allow short inventory reads
        // to use the server's separate reader pool. Keep market books, quotes,
        // every mutation and unknown methods in the original bounded window.
        let window = match method {
            "List"
            | "ListStations"
            | "ListStationItems"
            | "ListStationBlueprintItems"
            | "GetInventory"
            | "GetInventoryFromId"
            | "GetCashBalance" => &self.lookups,
            _ => &self.station,
        };
        let permit = window.acquire().await.expect("permanent request pool");
        let index = latency_bin(elapsed_ms(start.elapsed()));
        self.local[index].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some((permit, write))
    }
    pub fn queued(&self, history: &mut Histogram) -> (usize, u64) {
        history.collect(&self.local)
    }
    pub fn take_travel(&self) -> travel::Travel {
        std::mem::take(&mut *self.trips.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
fn elapsed_ms(elapsed: Duration) -> usize {
    elapsed
        .as_nanos()
        .div_ceil(1_000_000)
        .clamp(1, LATENCY_MAX_MS as u128) as usize
}
const fn latency_bin(ms: usize) -> usize {
    match ms {
        0..=1000 => ms.saturating_sub(1),
        1001..=10_000 => 1000 + (ms - 1001) / 10,
        _ => 1900 + (ms - 10_001) / 100,
    }
}
fn latency_upper_ms(index: usize) -> usize {
    match index {
        0..1000 => index + 1,
        1000..1900 => 1000 + (index - 999) * 10,
        _ => 10_000 + (index - 1899) * 100,
    }
}
pub struct Histogram {
    counts: [usize; LATENCY_BUCKETS],
    // Only the occupied bins from the most recent sample. No per-call data.
    latest: Vec<(usize, usize)>,
}
impl Default for Histogram {
    fn default() -> Self {
        Self {
            counts: [0; LATENCY_BUCKETS],
            latest: Vec::new(),
        }
    }
}
impl Latencies {
    fn record(&self, method: &'static str, elapsed: Duration) {
        let ms = elapsed_ms(elapsed);
        let index = latency_bin(ms);
        self.buckets[index].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if ms > crate::capacity::LATENCY_LIMIT_MS as usize {
            let mut slow = self.slow.lock().unwrap_or_else(|e| e.into_inner());
            let (n, worst) = slow.entry(method).or_default();
            *n += 1;
            *worst = (*worst).max(ms as u64);
        }
    }
    pub fn take_slow(&self) -> Option<String> {
        let mut entries = {
            let mut slow = self.slow.lock().unwrap_or_else(|e| e.into_inner());
            if slow.is_empty() {
                return None;
            }
            slow.drain().collect::<Vec<_>>()
        };
        entries.sort_unstable_by_key(|&(name, counts)| (std::cmp::Reverse(counts), name));
        let total = entries.iter().map(|(_, (n, _))| n).sum::<u64>();
        let methods = entries
            .iter()
            .take(6)
            .map(|(name, (n, ms))| format!("{name}={n} (max {ms} ms)"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "{total} replies over 150 ms. Most frequent methods include {methods}"
        ))
    }
    pub fn take(&self, history: &mut Histogram) -> (usize, u64) {
        history.collect(&self.buckets)
    }
}
impl Histogram {
    fn collect(
        &mut self,
        source: &[std::sync::atomic::AtomicUsize; LATENCY_BUCKETS],
    ) -> (usize, u64) {
        let mut interval = Histogram::default();
        self.latest.clear();
        for (i, (v, count)) in source.iter().zip(interval.counts.iter_mut()).enumerate() {
            *count = v.swap(0, std::sync::atomic::Ordering::Relaxed);
            if *count != 0 {
                self.counts[i] += *count;
                self.latest.push((i, *count));
            }
        }
        interval.percentile()
    }
}
impl Histogram {
    pub fn percentile(&self) -> (usize, u64) {
        let n = self.counts.iter().sum::<usize>();
        if n == 0 {
            return (0, 0);
        }
        let mut target = (n * 99).div_ceil(100);
        for (i, c) in self.counts.iter().enumerate() {
            if *c >= target {
                return (n, latency_upper_ms(i) as u64);
            }
            target -= *c;
        }
        (n, LATENCY_MAX_MS as u64)
    }
}

pub struct Client {
    link: Link,
    table: Strings,
    seq: i64,
    bound: HashMap<&'static str, Handle>,
    agent: Option<(i64, Handle)>,
    inventories: inventories::Personal,
    release: Vec<Handle>,
    pub session: Session,
    pub sight: Sight,
    latency: Arc<Latencies>,
}
enum Destination<'a> {
    Service(&'static str),
    Object(&'a Handle),
}
fn packet_view(g: &Graph, table: &[Vec<u8>]) -> Result<Packet> {
    if let Value::Reduce { data, .. } = g.nodes[g.root] {
        let state = Node {
            g,
            t: table,
            id: data,
        };
        if matches!(state.index(0).map(Node::value),Some(Value::Global(name)) if name==b"exceptions.GPSTransportClosed")
        {
            let code = state
                .index(2)
                .and_then(|r| r.get("reasonCode"))
                .and_then(Node::text)
                .filter(|s| {
                    s.len() <= 96
                        && s.bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                })
                .unwrap_or("connection ended");
            bail!("Server closed the connection ({code})");
        }
    }
    Ok(Packet::view(g, g.root, table)?)
}
impl Client {
    pub async fn leave(&mut self) {
        self.link.leave().await;
    }
    pub async fn open(
        ep: &Endpoint,
        seed: &[u8],
        pool: &crate::provision::Roster,
        slot: usize,
        latency: Arc<Latencies>,
    ) -> Result<Self> {
        let mut link = Link::login(ep, seed, pool, slot).await?;
        let g = link.read().await?;
        let p = packet_view(&g, &ep.table)?;
        let mut session = Session {
            user: link.user,
            ..Default::default()
        };
        session.apply(&g, p, &ep.table)?;
        Ok(Self {
            link,
            table: Arc::clone(&ep.table),
            seq: 0,
            bound: HashMap::new(),
            agent: None,
            inventories: Default::default(),
            release: vec![],
            session,
            sight: Sight::default(),
            latency,
        })
    }
    fn packet(
        &mut self,
        dest: Destination<'_>,
        method: &'static str,
        args: Vec<Arg>,
        mut kw: Vec<(&'static str, Arg)>,
    ) -> Result<Vec<u8>> {
        let mut g = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        self.seq = self
            .seq
            .checked_add(1)
            .context("Command sequence exhausted")?;
        let nil = Nil.put(&mut g);
        let user_id = I(self.session.user).put(&mut g);
        let client_id = I(self.session.client).put(&mut g);
        let node_id = I(self.session.proxy).put(&mut g);
        let call_id = I(self.seq).put(&mut g);
        let name = tag(method).put(&mut g);
        let args = Tuple(args).put(&mut g);
        kw.push(("machoVersion", I(1)));
        let kwargs = Some(Dict(kw).put(&mut g));
        let (service, payload) = match dest {
            Destination::Object(handle) => {
                let object = Bytes(handle.id.clone()).put(&mut g);
                (
                    nil,
                    build_object_request_payload(
                        &g,
                        object,
                        name,
                        args,
                        kwargs,
                        &self.table,
                        LIMITS,
                    )?,
                )
            }
            Destination::Service(name_of_service) => (
                tag(name_of_service).put(&mut g),
                build_service_request_payload(&g, name, args, kwargs, &self.table, LIMITS)?,
            ),
        };
        g.nodes.extend(payload.nodes);
        let oob = if self.release.is_empty() {
            nil
        } else {
            let entries = self
                .release
                .drain(..)
                .map(|h| OidEntry {
                    object_id: Bytes(h.id).put(&mut g),
                    ref_id: I(h.reference).put(&mut g),
                })
                .collect::<Vec<_>>();
            let oob = build_oid_oob(&g, None, &[], &entries, &self.table, LIMITS, 128)?;
            g.nodes.extend(oob.nodes);
            oob.root
        };
        g.root = Packet {
            source: Address::Client {
                client_id,
                call_id,
                service: nil,
            },
            destination: Address::Node {
                node_id,
                service,
                call_id: nil,
            },
            user_id,
            body: Body::CallRequest {
                payload: Some(payload.root),
            },
            oob,
            context_key: nil,
        }
        .append(&mut g, &self.table, LIMITS)?;
        Ok(encode_legacy(&g, LIMITS)?)
    }
    fn handle_async(&mut self, g: &Graph, p: Packet) -> Result<()> {
        let node = |id| Node {
            g,
            t: &self.table,
            id,
        };
        match p.body {
            Body::SessionChange { .. } => {
                let old = (self.session.ship, self.session.system, self.session.station);
                if self.session.apply(g, p, &self.table)? {
                    self.unbind();
                    if old != (self.session.ship, self.session.system, self.session.station) {
                        self.sight.transition();
                    }
                }
            }
            Body::Notification {
                payload: Some(payload),
            } => {
                let Address::Broadcast { broadcast_id, .. } = p.destination else {
                    return Ok(());
                };
                let Some(event) = node(broadcast_id).text() else {
                    return Ok(());
                };
                #[cfg(feature = "day-test")]
                volume::note(event, self.link.last_size);
                if !self.sight.watches(event) {
                    return Ok(());
                }
                let data = node(payload)
                    .index(1)
                    .and_then(Node::bytes)
                    .context("Invalid broadcast")?;
                let inner = decode(data, LIMITS)?;
                let root = Node {
                    g: &inner,
                    t: &self.table,
                    id: inner.root,
                };
                let args = root
                    .index(1)
                    .and_then(|s| s.index(1))
                    .context("Invalid notification")?;
                self.sight.receive(event, args, &self.session)?;
            }
            _ => bail!("Unexpected message from server"),
        }
        Ok(())
    }
    fn unbind(&mut self) {
        if let Some((_, h)) = self.agent.take() {
            self.release.push(h);
        }
        self.inventories.invalidate(&mut self.release);
        self.release.extend(self.bound.drain().map(|(_, h)| h));
    }
    async fn receive(&mut self, method: &'static str) -> Result<Reply> {
        loop {
            let g = self.link.read().await?;
            let p = packet_view(&g, &self.table)?;
            if !matches!(
                p.body,
                Body::CallResponse { .. } | Body::ErrorResponse { .. }
            ) {
                self.handle_async(&g, p)?;
                continue;
            }
            let node = |id| Node {
                g: &g,
                t: &self.table,
                id,
            };
            let Address::Client {
                client_id, call_id, ..
            } = p.destination
            else {
                bail!("Incorrect reply recipient")
            };
            ensure!(
                node(call_id).integer() == Some(self.seq)
                    && node(client_id).integer() == Some(self.session.client)
                    && node(p.user_id).integer() == Some(self.session.user),
                "Reply does not match the current call"
            );
            let Body::CallResponse { payload } = p.body else {
                if let Body::ErrorResponse {
                    original_command,
                    code,
                    payload,
                } = p.body
                {
                    return Err(Refused {
                        method,
                        reason: rejection(node(payload)),
                        error: server_refusal(
                            node(original_command).integer(),
                            node(code).integer(),
                            node(payload),
                        ),
                    }
                    .into());
                }
                unreachable!()
            };
            let inner = decode_service_response(&g, payload, &self.table, LIMITS)?;
            let mut refs = vec![];
            if !matches!(g.nodes[p.oob], Value::None) {
                for reference in OidMetadata::view(&g, p.oob, &self.table, 256)?.added {
                    refs.push(Handle {
                        id: node(reference.object_id)
                            .bytes()
                            .context("Invalid reference ID")?
                            .to_vec(),
                        reference: positive_ref_id(&g, reference.ref_id)?,
                    });
                }
            }
            return Reply::new(inner, Arc::clone(&self.table), refs);
        }
    }
    async fn call(
        &mut self,
        dest: Destination<'_>,
        method: &'static str,
        args: Vec<Arg>,
        kw: Vec<(&'static str, Arg)>,
    ) -> Result<Reply> {
        let data = self.packet(dest, method, args, kw)?;
        #[cfg(feature = "day-test")]
        volume::note(method, data.len());
        let clock = Arc::clone(&self.latency);
        let _turn = clock.turn(self.session.station, method).await;
        self.round_trip(method, data).await
    }
    /// Construct the request only after the wait. Encoding consumes a
    /// sequence number and can retire object references on this session.
    pub(crate) async fn order_if(
        &mut self,
        name: &'static str,
        method: &'static str,
        args: Vec<Arg>,
        needed: impl Fn() -> bool,
    ) -> Result<bool> {
        let clock = Arc::clone(&self.latency);
        let Some(_turn) = while_needed(clock.turn(self.session.station, method), needed).await
        else {
            return Ok(false);
        };
        let data = self.packet(Destination::Service(name), method, args, vec![])?;
        self.round_trip(method, data).await?;
        Ok(true)
    }
    async fn round_trip(&mut self, method: &'static str, data: Vec<u8>) -> Result<Reply> {
        let start = Instant::now();
        // Include this wait in trip latency. Only serialize changes of
        // context, never movement, targeting, chat or combat operations.
        let clock = Arc::clone(&self.latency);
        let _trip = match method {
            "CmdStargateJump" => Some(clock.gates.acquire().await?),
            "Undock" => Some(clock.launches.acquire().await?),
            "CmdDock" => Some(clock.returns.acquire().await?),
            _ => None,
        };
        self.link.send(&data).await?;
        let result = timeout(Duration::from_secs(60), self.receive(method)).await;
        let elapsed = start.elapsed();
        match method {
            "Undock" | "CmdDock" | "CmdStargateJump" => {
                let error = result.as_ref().ok().and_then(|r| r.as_ref().err());
                self.latency
                    .trips
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(method, elapsed, error);
            }
            // Locking a target intentionally holds its reply until game time has elapsed.
            "AddTarget" | "SelectCharacterID" => {}
            _ => self.latency.record(method, elapsed),
        }
        result
            .context("Call timed out. Reconnecting to reconcile")?
            .with_context(|| format!("Calling {method}"))
    }
    pub async fn service(
        &mut self,
        name: &'static str,
        method: &'static str,
        args: Vec<Arg>,
    ) -> Result<Reply> {
        self.service_kw(name, method, args, vec![]).await
    }
    pub(crate) async fn service_kw(
        &mut self,
        name: &'static str,
        method: &'static str,
        args: Vec<Arg>,
        kw: Vec<(&'static str, Arg)>,
    ) -> Result<Reply> {
        self.call(Destination::Service(name), method, args, kw)
            .await
    }
    /// Without rev=true GetJournal returns the oldest 25 transactions.
    /// Request the newest personal ISK page so busy pilots keep seeing
    /// current payments after the first page has filled up.
    pub async fn recent_isk(&mut self, entry: i64) -> Result<Reply> {
        self.service(
            "account",
            "GetJournal",
            vec![
                I(crucysian_domain::ids::MASTER_ACCOUNT_KEY),
                Nil,
                I(entry),
                B(false),
                Nil,
                B(true),
            ],
        )
        .await
    }
    pub async fn object(
        &mut self,
        h: &Handle,
        method: &'static str,
        args: Vec<Arg>,
        kw: Vec<(&'static str, Arg)>,
    ) -> Result<Reply> {
        self.call(Destination::Object(h), method, args, kw).await
    }
    /// An agent moniker is bound to its agent ID and the current session
    /// context. Retain at most one and release it on changing agent or port.
    pub async fn agent(&mut self, id: i64, method: &'static str, args: Vec<Arg>) -> Result<Reply> {
        let handle = if let Some((_, h)) = self.agent.as_ref().filter(|(agent, _)| *agent == id) {
            h.clone()
        } else {
            if let Some((_, previous)) = self.agent.take() {
                self.release.push(previous);
            }
            let result = self
                .service("agentMgr", "MachoBindObject", vec![I(id), Nil])
                .await?;
            let h = result.handle(result.root().index(0).context("Missing agent binding")?)?;
            self.agent = Some((id, h.clone()));
            h
        };
        self.object(&handle, method, args, vec![]).await
    }
    async fn bind(&mut self, service: &'static str) -> Result<Handle> {
        if let Some(h) = self.bound.get(service) {
            return Ok(h.clone());
        }
        let place = match service {
            "beyonce" | "aggressionMgr" => I(self.session.system),
            "reprocessingSvc" | "repairSvc" => I(self.session.station),
            "corpRegistry" => Tuple(vec![I(self.session.corp), I(1)]),
            "allianceRegistry" => I(self.session.alliance),
            "charMgr" => Tuple(vec![I(self.session.character), I(10002)]),
            _ => self.session.place(),
        };
        if service == "beyonce" {
            self.service(service, "GetFormations", vec![]).await?;
        } else {
            self.service(service, "MachoResolveObject", vec![place.clone(), I(0)])
                .await?;
        }
        let result = self
            .service(service, "MachoBindObject", vec![place, Nil])
            .await?;
        let h = result.handle(result.root().index(0).context("Missing binding")?)?;
        self.bound.insert(service, h.clone());
        Ok(h)
    }
    pub async fn bound(
        &mut self,
        service: &'static str,
        method: &'static str,
        args: Vec<Arg>,
    ) -> Result<Reply> {
        self.bound_kw(service, method, args, vec![]).await
    }
    pub async fn bound_kw(
        &mut self,
        service: &'static str,
        method: &'static str,
        args: Vec<Arg>,
        kw: Vec<(&'static str, Arg)>,
    ) -> Result<Reply> {
        let h = self
            .bind(service)
            .await
            .with_context(|| format!("Binding {service}"))?;
        self.object(&h, method, args, kw).await
    }
    /// Binding can pump session and aggression updates. Check once more
    /// immediately before constructing the only undock request.
    pub(crate) async fn undock(&mut self, station: i64, ship: i64) -> Result<bool> {
        let h = self.bind("ship").await?;
        if self.session.station != station
            || self.session.ship != ship
            || !self.sight.clearance.ready()
        {
            return Ok(false);
        }
        self.object(&h, "Undock", vec![I(ship), B(false)], vec![])
            .await?;
        Ok(true)
    }
    pub async fn space(&mut self) -> Result<()> {
        ensure!(
            self.session.station == 0 && self.session.system > 0,
            "Pilot is docked"
        );
        self.bind("beyonce").await?;
        Ok(())
    }
    pub async fn wait(&mut self, duration: Duration) -> Result<()> {
        let end = Instant::now() + crucysian_domain::clock::game_wait(duration);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match timeout(left, self.link.ready()).await {
                Err(_) => break,
                Ok(ready) => ready?,
            }
            let g = self.link.read().await?;
            let p = packet_view(&g, &self.table)?;
            self.handle_async(&g, p)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    #[test]
    fn capsule_busy_requires_the_wrapped_call_refusal() -> Result<()> {
        use crucysian_protocol::exceptions::{PublicError, wrapped_payload};
        let graph = wrapped_payload(PublicError::Busy)?;
        let bytes = encode_legacy(&graph, LIMITS)?;
        let mut graph = decode(&bytes, LIMITS)?;
        let payload = Node {
            g: &graph,
            id: graph.root,
            t: &[],
        };
        assert_eq!(
            server_refusal(Some(6), Some(2), payload),
            Some(PublicError::Busy)
        );
        assert!(server_refusal(Some(6), Some(1), payload).is_none());
        assert!(server_refusal(Some(12), Some(2), payload).is_none());
        let id = payload.index(0).unwrap().id;
        graph.nodes[id] = Value::Bytes(b"Server busy".to_vec());
        assert!(
            server_refusal(
                Some(6),
                Some(2),
                Node {
                    g: &graph,
                    id: graph.root,
                    t: &[]
                }
            )
            .is_none()
        );
        let other = wrapped_payload(PublicError::InternalError)?;
        let internal = server_refusal(
            Some(6),
            Some(2),
            Node {
                g: &other,
                id: other.root,
                t: &[],
            },
        );
        assert_eq!(internal, Some(PublicError::InternalError));
        for (method, error, check) in [
            ("Add", internal, true),
            ("PlaceCharOrder", internal, true),
            ("PlaceCharOrder", None, false),
            ("Add", Some(PublicError::Busy), false),
            ("GetOrders", internal, false),
            ("Undock", internal, false),
            ("Undock", Some(PublicError::Busy), true),
        ] {
            let refused = Refused {
                method,
                reason: "Server busy".into(),
                error,
            };
            assert_eq!(refused.check_refinery(), check);
            assert_eq!(refused.busy(), error == Some(PublicError::Busy));
        }
        Ok(())
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    #[tokio::test]
    async fn a_backlog_limits_station_work_without_holding_flight_or_undocking() {
        let data = Latencies::new(4);
        let first = data.turn(6, "GetOrders").await.unwrap();
        let _second = data.turn(9, "PlaceCharOrder").await.unwrap();
        let next = data.turn(9, "Reprocess");
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("station work exceeded the window"),
            _ = tokio::task::yield_now() => {}
        }
        let _check = data.background().unwrap();
        assert!(data.background().is_none());
        assert!(data.turn(0, "CmdDock").await.is_none());
        assert!(data.turn(0, "AddTarget").await.is_none());
        assert!(data.turn(9, "Undock").await.is_none());
        drop(first);
        assert!(next.await.is_some());
        let mut local = Histogram::default();
        assert_eq!(data.queued(&mut local).0, 3);
        assert_eq!(data.queued(&mut local).0, 0);
        assert_eq!(local.percentile().0, 3);
        assert_eq!(data.take(&mut Histogram::default()), (0, 0));
    }
    #[tokio::test]
    async fn slow_training_does_not_consume_the_last_station_slot() {
        let data = Latencies::new(4);
        let first = data.turn(1, "GetEndOfTraining").await.unwrap();
        let next = data.turn(1, "Reprocess");
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("settlement window exceeded"),
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
        let _mission = data.turn(2, "DoAction").await.unwrap();
        assert_eq!(data.station.available_permits(), 0);
        drop(first);
        assert!(next.await.is_some());
        let (calls, wait) = data.queued(&mut Histogram::default());
        assert_eq!(calls, 3);
        assert!(wait > 1);
    }

    #[tokio::test]
    async fn inventory_reads_progress_during_writes_and_their_wait_is_counted() {
        let data = Latencies::new(4);
        let _a = data.turn(1, "Add").await.unwrap();
        let _b = data.turn(1, "Reprocess").await.unwrap();
        assert_eq!(data.station.available_permits(), 0);
        let first = data.turn(2, "List").await.unwrap();
        let _second = data.turn(2, "GetInventory").await.unwrap();
        assert_eq!(data.lookups.available_permits(), 0);
        let next = data.turn(3, "ListStationItems");
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("lookup window exceeded"),
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
        drop(first);
        assert!(next.await.is_some());
        assert_eq!(data.station.available_permits(), 0);
        let mut queued = Histogram::default();
        let (n, delay) = data.queued(&mut queued);
        assert_eq!(n, 5);
        assert!(delay > 1);
    }

    #[tokio::test]
    async fn market_writers_leave_room_for_another_docked_pilot() {
        let data = Latencies::new(4);
        let first = data.turn(6, "PlaceCharOrder").await.unwrap();
        let pending = data.turn(9, "ModifyCharOrder");
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("both slots went to market writes"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(data.station.available_permits(), 1);
        let read = data.turn(9, "GetOrders").await.unwrap();
        assert!(data.turn(0, "CancelCharOrder").await.is_none());
        drop(first);
        drop(pending.await.unwrap());
        drop(read);
        assert_eq!(data.station.available_permits(), 2);
        assert_eq!(data.market_writes.available_permits(), 1);
        assert_eq!(data.queued(&mut Histogram::default()).0, 3);
    }

    #[tokio::test]
    async fn a_retiring_pilot_releases_a_queued_order_without_consuming_a_send_turn() {
        use std::cell::Cell;
        let data = Latencies::new(1);
        let a = data.turn(1, "Add").await.unwrap();
        let b = data.turn(1, "GetQuotes").await.unwrap();
        let keep = Cell::new(true);
        {
            let wait = while_needed(data.turn(1, "PlaceCharOrder"), || keep.get());
            tokio::pin!(wait);
            tokio::select! {
                biased;
                _ = &mut wait => panic!("station still busy"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(data.market_writes.available_permits(), 0);
            keep.set(false);
            assert!(
                timeout(Duration::from_secs(2), wait)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(data.market_writes.available_permits(), 1);
        drop((a, b));
        assert_eq!(data.station.available_permits(), 2);
        assert_eq!(data.queued(&mut Histogram::default()).0, 2);
        assert!(
            while_needed(data.turn(0, "PlaceCharOrder"), || true)
                .await
                .is_some()
        );
        let checks = Cell::new(0);
        let granted = while_needed(data.turn(1, "ModifyCharOrder"), || {
            checks.set(checks.get() + 1);
            checks.get() == 1
        })
        .await;
        assert!(granted.is_none());
        assert_eq!(data.market_writes.available_permits(), 1);
        assert_eq!(data.station.available_permits(), 2);
    }

    #[tokio::test]
    async fn cancelling_a_docked_order_wait_returns_its_writer_slot() {
        let data = Latencies::new(1);
        let _first = data.turn(6, "MultiMerge").await.unwrap();
        let _second = data.turn(9, "GetOrders").await.unwrap();
        {
            let pending = data.turn(9, "CancelCharOrder");
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("station limit exceeded"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(data.market_writes.available_permits(), 0);
        }
        assert_eq!(data.market_writes.available_permits(), 1);
        assert_eq!(data.station.available_permits(), 0);
        assert_eq!(data.queued(&mut Histogram::default()).0, 2);
    }

    #[test]
    fn log_percentile_covers_the_whole_minute() {
        let data = Latencies::default();
        let mut window = Histogram::default();
        for _ in 0..98 {
            data.record("List", Duration::from_micros(270));
        }
        assert_eq!(data.take(&mut window), (98, 1));
        data.record("List", Duration::from_micros(32001));
        data.record("List", Duration::from_millis(300));
        assert_eq!(data.take(&mut window), (2, 300));
        assert_eq!(window.percentile(), (100, 33));
    }
    #[test]
    fn health_thresholds_are_not_rounded_to_the_next_power_of_two() {
        let data = Latencies::default();
        let mut totals = Histogram::default();
        for ms in [
            1, 96, 97, 129, 150, 151, 250, 251, 499, 1000, 2000, 60_000, 64_000,
        ] {
            data.record("List", Duration::from_millis(ms));
            assert_eq!(data.take(&mut totals), (1, ms));
        }
        data.record("List", Duration::from_millis(150) + Duration::from_nanos(1));
        assert_eq!(data.take(&mut totals), (1, 151));
        data.record("List", Duration::from_millis(1001));
        assert_eq!(data.take(&mut totals), (1, 1010));
        assert_eq!(data.take(&mut totals), (0, 0));
    }
    #[test]
    fn latency_tails_never_round_down_or_jump_a_second_at_the_boundary() {
        assert_eq!(elapsed_ms(Duration::ZERO), 1);
        assert_eq!(elapsed_ms(Duration::MAX), LATENCY_MAX_MS);
        for ms in 1..=LATENCY_MAX_MS {
            let i = latency_bin(ms);
            assert!(i < LATENCY_BUCKETS);
            let ceiling = latency_upper_ms(i);
            assert!(ms <= ceiling && ceiling <= ms + ms / 100);
            if i > 0 {
                assert!(latency_upper_ms(i - 1) < ms);
            }
        }
    }
    #[test]
    fn slow_details_are_bounded_and_independent_of_the_percentiles() {
        let data = Latencies::default();
        data.record("Fast", Duration::from_millis(150));
        assert!(data.take_slow().is_none());
        for name in ["A", "B", "C", "D", "E", "F", "Frequent"] {
            data.record(name, Duration::from_millis(170));
        }
        data.record("Frequent", Duration::from_micros(190_400));
        let detail = data.take_slow().unwrap();
        assert!(detail.starts_with("8 replies"));
        assert!(detail.contains("Frequent=2 (max 191 ms)"));
        assert!(!detail.contains("Fast") && !detail.contains("F="));
        assert_eq!(detail.matches('=').count(), 6);
        assert!(data.take_slow().is_none());
        assert_eq!(data.take(&mut Histogram::default()), (9, 191));
    }
}
