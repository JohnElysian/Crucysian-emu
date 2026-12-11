//! Current-session events in RAM. Records group into events the same way
//! the original viewer does (Blue frames a trace across several records),
//! and filtering advances under a per-frame time budget so the UI never
//! stalls, however many events arrive.
use crate::{
    feed::{Level, Record, parse_record},
    raw::SharedRaw,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Bounded open-trace table, as in the original viewer.
const MAX_OPEN_TRACES: usize = 64;
/// Per-client activity history (seconds) for sparklines and satellites.
pub const ACTIVITY_SECONDS: usize = 64;
const SCAN_CHUNK: usize = 1024;
const NO_LEVEL: u32 = u32::MAX;
/// Events per storage chunk. Chunks are allocated once at full size and
/// never moved, so growth never copies the session (no frame hitches).
const EVENT_CHUNK: usize = 1 << 16;

/// Append-only event storage in fixed-size chunks.
#[derive(Default)]
pub struct EventLog {
    chunks: Vec<Vec<Event>>,
    len: usize,
}

impl EventLog {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, event: Event) {
        if self.chunks.last().is_none_or(|c| c.len() == EVENT_CHUNK) {
            self.chunks.push(Vec::with_capacity(EVENT_CHUNK));
        }
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.push(event);
        }
        self.len += 1;
    }

    pub fn last(&self) -> Option<&Event> {
        self.chunks.last().and_then(|c| c.last())
    }

    /// Newest first.
    pub fn recent(&self) -> impl Iterator<Item = &Event> {
        self.chunks.iter().rev().flat_map(|c| c.iter().rev())
    }
}

impl std::ops::Index<usize> for EventLog {
    type Output = Event;
    fn index(&self, index: usize) -> &Event {
        &self.chunks[index / EVENT_CHUNK][index % EVENT_CHUNK]
    }
}

impl std::ops::IndexMut<usize> for EventLog {
    fn index_mut(&mut self, index: usize) -> &mut Event {
        &mut self.chunks[index / EVENT_CHUNK][index % EVENT_CHUNK]
    }
}

fn trace_end_marker(message: &str) -> Option<&'static str> {
    if message.starts_with("EXCEPTION #") {
        Some("EXCEPTION END")
    } else if message.starts_with("REMOTEEXCEPTION #") {
        Some("REMOTEEXCEPTION END")
    } else if message.starts_with("STACKTRACE #") {
        Some("STACKTRACE END")
    } else {
        None
    }
}

/// One logical event: a record, or a trace spread over several records.
/// Kept compact (exact-size text, boxed continuation list): sessions can
/// hold millions of these.
pub struct Event {
    pub unix_ms: i64,
    /// UI time this event arrived live (0 for catch-up history).
    pub arrived: f64,
    pub text: Box<str>,
    /// Raw record ids: the first, then any continuations.
    first_record: u32,
    more_records: Box<[u32]>,
    pub pid: u32,
    pub kind: u32,
    pub channel: u32,
    level_code: u32,
    pub level: Level,
}

impl Event {
    pub fn summary(&self) -> &str {
        self.text.split(['\n', '\r']).next().unwrap_or("")
    }
    pub fn records(&self) -> usize {
        1 + self.more_records.len()
    }
    pub fn level_code(&self) -> Option<u64> {
        (self.level_code != NO_LEVEL).then_some(u64::from(self.level_code))
    }
    pub fn record_ids(&self) -> impl Iterator<Item = u32> + '_ {
        std::iter::once(self.first_record).chain(self.more_records.iter().copied())
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Filter {
    pub search: String,
    pub level: Option<Level>,
    pub pid: Option<u32>,
    pub channel: Option<u32>,
}

impl Filter {
    pub fn is_active(&self) -> bool {
        !self.search.trim().is_empty() || self.level.is_some() || self.pid.is_some() || self.channel.is_some()
    }
}

pub struct ClientStats {
    pub pid: u32,
    pub events: u64,
    pub errors: u64,
    pub warnings: u64,
    pub last_ms: i64,
    activity: [u32; ACTIVITY_SECONDS],
    activity_second: i64,
}

impl ClientStats {
    fn new(pid: u32) -> Self {
        Self { pid, events: 0, errors: 0, warnings: 0, last_ms: 0, activity: [0; ACTIVITY_SECONDS], activity_second: 0 }
    }
    fn record(&mut self, second: i64) {
        if second > self.activity_second {
            let steps = (second - self.activity_second).min(ACTIVITY_SECONDS as i64) as usize;
            self.activity.rotate_left(steps);
            for slot in &mut self.activity[ACTIVITY_SECONDS - steps..] {
                *slot = 0;
            }
            self.activity_second = second;
        }
        let age = self.activity_second - second;
        if (0..ACTIVITY_SECONDS as i64).contains(&age) {
            self.activity[ACTIVITY_SECONDS - 1 - age as usize] += 1;
        }
    }
    /// Events per second, oldest first, ending at `now_second`.
    pub fn activity(&self, now_second: i64) -> [u32; ACTIVITY_SECONDS] {
        let mut copy = self.activity;
        let lag = (now_second - self.activity_second).clamp(0, ACTIVITY_SECONDS as i64) as usize;
        copy.rotate_left(lag);
        for slot in &mut copy[ACTIVITY_SECONDS - lag..] {
            *slot = 0;
        }
        copy
    }
}

pub struct Store {
    pub session: String,
    pub events: EventLog,
    raw: SharedRaw,
    channels: Vec<String>,
    channel_ids: HashMap<String, u32>,
    open_traces: HashMap<(u32, u32, u32), (u32, &'static str)>,
    last_seq: u64,
    /// Sequence gaps seen in the feed (records it never delivered).
    pub missed: u64,
    pub records_received: u64,
    /// Events before this index were cleared from view (and totals).
    pub clear_from: usize,
    pub totals: [u64; 5],
    pub clients: Vec<ClientStats>,
    client_index: HashMap<u32, usize>,
    pub channel_counts: HashMap<u32, u64>,
    /// Per-second counts by level since the start (or Clear).
    pub bins: Vec<[u32; 5]>,
    pub bins_origin: i64,
    filter: Filter,
    needle: Vec<u8>,
    matches: Vec<u32>,
    scanned: usize,
}

fn icase_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    (0..=haystack.len() - needle.len()).any(|i| {
        haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + needle.len()].iter().zip(&needle[1..]).all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

impl Store {
    /// A fresh session; the shared raw log restarts with it.
    pub fn new(session: String, raw: SharedRaw) -> Self {
        if let Ok(mut log) = raw.lock() {
            log.reset(&session);
        }
        Self {
            session,
            events: EventLog::default(),
            raw,
            channels: Vec::new(),
            channel_ids: HashMap::new(),
            open_traces: HashMap::new(),
            last_seq: 0,
            missed: 0,
            records_received: 0,
            clear_from: 0,
            totals: [0; 5],
            clients: Vec::new(),
            client_index: HashMap::new(),
            channel_counts: HashMap::new(),
            bins: Vec::new(),
            bins_origin: 0,
            filter: Filter::default(),
            needle: Vec::new(),
            matches: Vec::new(),
            scanned: 0,
        }
    }

    pub fn raw(&self) -> &SharedRaw {
        &self.raw
    }

    pub fn channel_name(&self, id: u32) -> &str {
        &self.channels[id as usize]
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.channel_ids.get(name) {
            return id;
        }
        let id = self.channels.len() as u32;
        self.channels.push(name.to_owned());
        self.channel_ids.insert(name.to_owned(), id);
        id
    }

    pub fn ingest(&mut self, records: Vec<Record>, now: f64, live: bool) {
        let raw = self.raw.clone();
        let Ok(mut raw) = raw.lock() else { return };
        for mut record in records {
            if record.seq <= self.last_seq {
                continue;
            }
            self.records_received += 1;
            if self.last_seq != 0 && record.seq - self.last_seq != 1 {
                self.missed += record.seq - self.last_seq - 1;
                self.open_traces.clear();
            }
            self.last_seq = record.seq;
            let id = raw.push(record.seq, std::mem::take(&mut record.line));
            let channel = self.intern(&record.channel);
            let code = record.level_code.map_or(NO_LEVEL, |c| c.min(u64::from(NO_LEVEL - 1)) as u32);
            let end = trace_end_marker(&record.message);
            if end.is_some() || !self.open_traces.is_empty() {
                let key = (record.pid, channel, code);
                if end.is_none()
                    && let Some(&(parent, marker)) = self.open_traces.get(&key)
                {
                    if record.message.trim_end().ends_with(marker) {
                        self.open_traces.remove(&key);
                    }
                    self.append(parent, id, &record.message);
                    continue;
                }
                let finished = end.is_some_and(|e| record.message.trim_end().ends_with(e));
                let index = self.create(record, id, channel, code, now, live);
                if let Some(end) = end {
                    self.open_traces.remove(&key);
                    if !finished {
                        if self.open_traces.len() >= MAX_OPEN_TRACES {
                            self.open_traces.clear();
                        }
                        self.open_traces.insert(key, (index, end));
                    }
                }
                continue;
            }
            self.create(record, id, channel, code, now, live);
        }
    }

    fn append(&mut self, parent: u32, id: u32, message: &str) {
        let event = &mut self.events[parent as usize];
        let mut text = String::from(std::mem::take(&mut event.text));
        text.push('\n');
        text.push_str(message);
        event.text = text.into_boxed_str();
        let mut more = std::mem::take(&mut event.more_records).into_vec();
        more.push(id);
        event.more_records = more.into_boxed_slice();
        // A continuation can make an already-scanned event start matching.
        let index = parent as usize;
        if index < self.scanned && !self.needle.is_empty() && self.matches.binary_search(&parent).is_err() && self.test(index) {
            let at = self.matches.binary_search(&parent).unwrap_err();
            self.matches.insert(at, parent);
        }
    }

    fn create(&mut self, record: Record, id: u32, channel: u32, code: u32, now: f64, live: bool) -> u32 {
        let index = self.events.len() as u32;
        let level = record.level;
        self.totals[level.index()] += 1;
        *self.channel_counts.entry(channel).or_default() += 1;
        let second = record.unix_ms.div_euclid(1000);
        let slot = *self.client_index.entry(record.pid).or_insert_with(|| {
            self.clients.push(ClientStats::new(record.pid));
            self.clients.len() - 1
        });
        let client = &mut self.clients[slot];
        client.events += 1;
        client.errors += u64::from(level == Level::Error);
        client.warnings += u64::from(level == Level::Warning);
        client.last_ms = client.last_ms.max(record.unix_ms);
        client.record(second);
        if record.unix_ms > 0 {
            if self.bins.is_empty() {
                self.bins_origin = second;
            }
            let bin = (second - self.bins_origin).max(0) as usize;
            if bin >= self.bins.len() {
                self.bins.resize(bin + 1, [0; 5]);
            }
            self.bins[bin][level.index()] += 1;
        }
        self.events.push(Event {
            unix_ms: record.unix_ms,
            arrived: if live { now } else { 0.0 },
            text: record.message.into_boxed_str(),
            first_record: id,
            more_records: Box::default(),
            pid: record.pid,
            kind: record.kind,
            channel,
            level_code: code,
            level,
        });
        index
    }

    /// Clear view: hides current events and restarts every total from zero.
    pub fn clear_view(&mut self) {
        if let Ok(mut raw) = self.raw.lock() {
            raw.cleared = self.last_seq;
        }
        self.clear_from = self.events.len();
        self.totals = [0; 5];
        self.channel_counts.clear();
        self.bins.clear();
        for client in &mut self.clients {
            client.events = 0;
            client.errors = 0;
            client.warnings = 0;
        }
        self.matches.clear();
        self.scanned = self.clear_from;
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn set_filter(&mut self, filter: Filter) {
        if filter == self.filter {
            return;
        }
        self.needle = filter.search.trim().to_ascii_lowercase().into_bytes();
        self.filter = filter;
        self.matches.clear();
        self.scanned = self.clear_from;
    }

    fn test(&self, index: usize) -> bool {
        let event = &self.events[index];
        let f = &self.filter;
        if f.level.is_some_and(|l| l != event.level) || f.pid.is_some_and(|p| p != event.pid) || f.channel.is_some_and(|c| c != event.channel) {
            return false;
        }
        self.needle.is_empty()
            || icase_contains(event.text.as_bytes(), &self.needle)
            || icase_contains(self.channels[event.channel as usize].as_bytes(), &self.needle)
    }

    /// Advances filtering within `budget`; true while work remains.
    pub fn pump(&mut self, budget: Duration) -> bool {
        let started = Instant::now();
        while self.scanned < self.events.len() {
            let end = (self.scanned + SCAN_CHUNK).min(self.events.len());
            for index in self.scanned..end {
                if self.test(index) {
                    self.matches.push(index as u32);
                }
            }
            self.scanned = end;
            if started.elapsed() >= budget {
                break;
            }
        }
        self.scanned < self.events.len()
    }

    pub fn matches(&self) -> &[u32] {
        &self.matches
    }

    pub fn visible_events(&self) -> usize {
        self.events.len() - self.clear_from
    }

    pub fn client(&self, pid: u32) -> Option<&ClientStats> {
        self.client_index.get(&pid).map(|&i| &self.clients[i])
    }

    /// The same text the original viewer copies for an event.
    pub fn details(&self, index: usize) -> String {
        let e = &self.events[index];
        let lines: Vec<String> = match self.raw.lock() {
            Ok(mut raw) => e.record_ids().map(|id| raw.line(id as usize)).collect(),
            Err(_) => Vec::new(),
        };
        let first = lines.first().cloned().unwrap_or_default();
        let parsed = parse_record(&first);
        let received = parsed.as_ref().map_or(String::new(), |r| r.received.clone());
        let raw_hex = parsed.as_ref().map_or(String::new(), |r| r.raw_hex.clone());
        let code = e.level_code().map_or("\u{2014}".to_owned(), |c| c.to_string());
        let mut out = format!(
            "Entry: {}\nSession: {}\nReceived: {}\nProcess: {}\nEvent: {}\nLevel: {} ({})\nChannel: {}\n\n{}",
            group_digits(index as u64 + 1),
            self.session,
            received,
            e.pid,
            e.kind,
            e.level.name(),
            code,
            self.channels[e.channel as usize],
            e.text
        );
        if !raw_hex.is_empty() {
            out.push_str("\n\nRaw: ");
            out.push_str(&raw_hex);
        }
        out.push_str(if lines.len() == 1 { "\n\nFull record: " } else { "\n\nFirst record: " });
        out.push_str(&first);
        out
    }

    /// Received time (as the feed wrote it) of an event's first record.
    pub fn received(&self, index: usize) -> String {
        let id = self.events[index].first_record as usize;
        let line = self.raw.lock().map(|mut raw| raw.line(id)).unwrap_or_default();
        parse_record(&line).map_or(String::new(), |r| r.received)
    }

    /// Events per second over the last `seconds`, by level (oldest first).
    pub fn recent_rate(&self, now_second: i64, seconds: usize) -> Vec<[u32; 5]> {
        let mut out = vec![[0u32; 5]; seconds];
        if self.bins.is_empty() {
            return out;
        }
        for (k, slot) in out.iter_mut().enumerate() {
            let bin = now_second - (seconds - 1 - k) as i64 - self.bins_origin;
            if bin >= 0 && (bin as usize) < self.bins.len() {
                *slot = self.bins[bin as usize];
            }
        }
        out
    }
}

pub fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::RawLog;
    use std::sync::{Arc, Mutex};

    fn record(seq: u64, level: u32, message: &str) -> Record {
        let line = format!(
            r#"{{"channel":"client/General","kind":2,"level":{level},"message":{},"pid":7,"received_utc":"2026-11-02T05:28:2{}.000Z","seq":{seq},"session_id":"s","type":"record","v":1}}"#,
            serde_json::to_string(message).unwrap(),
            seq % 10
        );
        parse_record(&line).unwrap()
    }

    #[test]
    fn exception_records_form_one_event_and_totals_count_events() {
        let raw = Arc::new(Mutex::new(RawLog::default()));
        let mut store = Store::new("s".into(), Arc::clone(&raw));
        store.ingest(
            vec![
                record(1, 1, "boot"),
                record(2, 4, "EXCEPTION #1 logged at 11/02/2026"),
                record(3, 4, "Caught at:"),
                record(4, 4, "/common/lib/bluepy.py(86) CallWrapper"),
                record(5, 4, "EXCEPTION END"),
                record(6, 1, "after"),
            ],
            0.0,
            false,
        );
        assert_eq!(store.events.len(), 3);
        assert_eq!(store.events[1].records(), 4);
        assert!(store.details(1).contains("First record: {\"channel\""));
        assert_eq!(store.totals[Level::Error.index()], 1);
        assert_eq!(store.totals[Level::Info.index()], 2);
        store.set_filter(Filter { search: "BLUEPY".into(), ..Default::default() });
        store.pump(Duration::from_secs(1));
        assert_eq!(store.matches(), &[1]);
        let mut exported = Vec::new();
        assert_eq!(raw.lock().unwrap().snapshot().write_all(&mut exported), 6);
        assert_eq!(String::from_utf8(exported).unwrap().lines().count(), 6);
        store.clear_view();
        assert_eq!(store.totals, [0; 5]);
        store.ingest(vec![record(7, 2, "late")], 0.0, true);
        assert_eq!(store.totals[Level::Warning.index()], 1);
        store.set_filter(Filter::default());
        store.pump(Duration::from_secs(1));
        assert_eq!(store.matches(), &[3]);
    }

    #[test]
    fn export_keeps_filtered_unscanned_records_and_post_clear_trace_continuations() {
        let raw = Arc::new(Mutex::new(RawLog::default()));
        let mut store = Store::new("s".into(), Arc::clone(&raw));
        store.ingest(vec![record(1, 4, "EXCEPTION #1 logged at 11/02/2026")], 0.0, false);
        store.clear_view();
        store.set_filter(Filter { search: "no matching text".into(), level: Some(Level::Error), pid: Some(999), channel: Some(999) });
        let records = vec![record(2, 4, "caf\u{e9} \u{1f680}"), record(3, 4, "EXCEPTION END"), record(4, 1, "SetState data"), record(5, 2, "warning")];
        let expected: String = records.iter().map(|r| format!("{}\n", r.line)).collect();
        store.ingest(records, 0.0, true);
        assert!(store.matches().is_empty());
        let mut exported = Vec::new();
        assert_eq!(raw.lock().unwrap().snapshot().write_all(&mut exported), 4);
        assert_eq!(String::from_utf8(exported).unwrap(), expected);
    }
}
