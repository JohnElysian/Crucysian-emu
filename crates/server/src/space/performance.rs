//! Server-wide, read-only measurements. Only solar systems occupied by a pilot
//! count toward flight latency. The one-second interval is never reset by an
//! overrun. A catch-up tick is timed against its original scheduled instant.
use super::combat::Owner;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, Write},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Non-overlapping intervals. A hit is positive applied damage, a mining cycle
/// requires a committed cargo increase. Counts include every ordinary player.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Frame {
    pub sequence: u64,
    pub end_ms: u64,
    pub duration_ms: u64,
    pub ticks: u64,
    pub empty_ticks: u64,
    pub pilot_ticks: u64,
    pub busiest: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub worst_ms: u64,
    pub worst_system: u64,
    pub start_p99_ms: u64,
    pub work_p99_ms: u64,
    pub start_max_ms: u64,
    pub work_max_ms: u64,
    pub over_50: u64,
    pub over_100: u64,
    pub slow_pilot_ticks: u64,
    pub missed: u64,
    pub late_starts: u64,
    pub cycles: u64,
    pub ore: u64,
    pub hits_on_npcs: u64,
    pub hits_by_npcs: u64,
    pub pvp_hits: u64,
    pub npc_kills: u64,
    /// Per-interval software I/O, in real elapsed time even in a time exercise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_total_bytes: Option<u64>,
}

struct Timing([u32; 1000]);
impl Default for Timing {
    fn default() -> Self {
        Self([0; 1000])
    }
}
impl Timing {
    fn add(&mut self, ms: u64) {
        if let Some(n) = self.0.get_mut(ms.saturating_sub(1) as usize) {
            *n = n.saturating_add(1);
        }
    }

    // Upper bounds in whole milliseconds. Beyond the last bucket use the
    // observed maximum instead of hiding the severity of a multi-second stall.
    fn at(&self, size: u64, percent: u64, worst: u64) -> u64 {
        if size == 0 {
            return 0;
        }
        let mut rank = (size * percent).div_ceil(100);
        for (index, n) in self.0.iter().enumerate() {
            if rank <= u64::from(*n) {
                return (index as u64 + 1).min(worst);
            }
            rank -= u64::from(*n);
        }
        worst
    }
}

#[derive(Default)]
struct Interval {
    frame: Frame,
    start: Timing,
    work: Timing,
    finish: Timing,
}
fn ms(d: Duration) -> u64 {
    d.as_nanos().div_ceil(1_000_000).min(u64::MAX as u128) as u64
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
impl Interval {
    fn finish(self, sequence: u64, elapsed: Duration) -> Frame {
        let mut f = self.frame;
        f.end_ms = now_ms();
        f.sequence = sequence;
        f.duration_ms = ms(elapsed);
        f.p50_ms = self.finish.at(f.ticks, 50, f.worst_ms);
        f.p95_ms = self.finish.at(f.ticks, 95, f.worst_ms);
        f.p99_ms = self.finish.at(f.ticks, 99, f.worst_ms);
        f.start_p99_ms = self.start.at(f.ticks, 99, f.start_max_ms);
        f.work_p99_ms = self.work.at(f.ticks, 99, f.work_max_ms);
        f
    }
}

#[derive(Default)]
pub(crate) struct Meter(Mutex<Interval>);
impl Meter {
    fn lock(&self) -> std::sync::MutexGuard<'_, Interval> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) fn tick(&self, system: u64, pilots: usize, lag: Duration, work: Duration) {
        let mut interval = self.lock();
        if pilots == 0 {
            interval.frame.empty_ticks += 1;
            return;
        }
        let elapsed = lag.saturating_add(work);
        let (start, cost, finish) = (ms(lag), ms(work), ms(elapsed));
        interval.start.add(start);
        interval.work.add(cost);
        interval.finish.add(finish);
        let f = &mut interval.frame;
        f.ticks += 1;
        f.pilot_ticks += pilots as u64;
        f.busiest = f.busiest.max(pilots as u64);
        f.start_max_ms = f.start_max_ms.max(start);
        f.work_max_ms = f.work_max_ms.max(cost);
        if finish > f.worst_ms || f.ticks == 1 {
            f.worst_ms = finish;
            f.worst_system = system;
        }
        f.over_50 += u64::from(finish > 50);
        f.over_100 += u64::from(finish > 100);
        if finish > 50 {
            f.slow_pilot_ticks += pilots as u64;
        }
        // Compare at full precision. 999.9 ms rounds to 1000 but still finished
        // before the next scheduled evolution.
        f.missed += u64::from(elapsed >= Duration::from_secs(1));
        f.late_starts += u64::from(lag >= Duration::from_secs(1));
    }
    pub(super) fn hit(&self, shooter: Owner, target: Owner, killed: bool) {
        use Owner::{Entity, Pilot};
        let f = &mut self.lock().frame;
        match (shooter, target) {
            (Pilot { .. }, Entity { .. }) => {
                f.hits_on_npcs += 1;
                f.npc_kills += u64::from(killed);
            }
            (Entity { .. }, Pilot { .. }) => f.hits_by_npcs += 1,
            (Pilot { character: a, .. }, Pilot { character: b, .. }) if a != b => f.pvp_hits += 1,
            _ => {}
        }
    }
    pub(super) fn mined(&self, units: u64) {
        if units == 0 {
            return;
        }
        let f = &mut self.lock().frame;
        f.cycles += 1;
        f.ore = f.ore.saturating_add(units);
    }
    fn rotate(&self) -> Interval {
        std::mem::take(&mut *self.lock())
    }

    // A slow diagnostic reader or disk can only delay publication. No I/O,
    // serialization or percentile calculation runs in a solar system task.
    pub(crate) fn start(self: Arc<Self>) -> Option<mpsc::Sender<()>> {
        let (stop, rx) = mpsc::channel();
        let pid = std::process::id();
        let mut file = match temporary(&path(pid)) {
            Ok(file) => file,
            Err(error) => {
                eprintln!("Space timing unavailable ({error})");
                return None;
            }
        };
        std::thread::Builder::new()
            .name("space-timing".into())
            .spawn(move || {
                let mut history = History {
                    pid,
                    frames: VecDeque::new(),
                };
                let mut began = Instant::now();
                let mut writes = crucysian_storage::database_write_bytes();
                let period = Duration::from_secs(5);
                let mut failed = false;
                for sequence in 1.. {
                    if rx.recv_timeout(period.saturating_sub(began.elapsed()))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                    let interval = self.rotate();
                    let end = Instant::now();
                    let mut frame = interval.finish(sequence, end.duration_since(began));
                    let current = crucysian_storage::database_write_bytes();
                    if let (Some((old_db, old_log)), Some((db, log))) = (writes, current) {
                        frame.database_bytes = db.checked_sub(old_db);
                        frame.journal_bytes = log.checked_sub(old_log);
                        frame.storage_total_bytes = db.checked_add(log);
                    }
                    writes = current;
                    began = end;
                    if history.frames.len() == COUNT {
                        history.frames.pop_front();
                    }
                    history.frames.push_back(frame);
                    let result = publish(&mut file, &history);
                    if !failed && let Err(e) = &result {
                        eprintln!("Space timing paused ({e})");
                    }
                    failed = result.is_err();
                }
            })
            .ok()?;
        Some(stop)
    }
}

const COUNT: usize = 8;
const SIZE: usize = 16_384;
#[derive(Serialize, Deserialize)]
struct History {
    pid: u32,
    frames: VecDeque<Frame>,
}
fn path(pid: u32) -> std::path::PathBuf {
    std::path::Path::new("runtime/logs").join(format!("space-{pid}.stats"))
}
fn temporary(path: &std::path::Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE. The contents
        // may remain in the cache and vanish with the last open handle.
        options.attributes(0x100).custom_flags(0x0400_0000);
    }
    options.create_new(true).write(true).open(path)
}
fn publish(file: &mut File, history: &History) -> io::Result<()> {
    // Fixed length, one write. Detect a torn read anywhere in the frame.
    let mut bytes = [b' '; SIZE];
    serde_json::to_writer(&mut bytes[32..], history)?;
    let (checksum, body) = bytes.split_at_mut(32);
    checksum.copy_from_slice(&Sha256::digest(body));
    file.rewind()?;
    file.write_all(&bytes)
}
fn snapshot(path: &std::path::Path, pid: u32) -> Option<VecDeque<Frame>> {
    let mut bytes = [0u8; SIZE];
    File::open(path).ok()?.read_exact(&mut bytes).ok()?;
    let (checksum, body) = bytes.split_at(32);
    if checksum != Sha256::digest(body).as_slice() {
        return None;
    }
    let h: History = serde_json::from_slice(body).ok()?;
    if h.pid != pid || !(1..=COUNT).contains(&h.frames.len()) {
        return None;
    }
    let last = h.frames.back()?;
    if last.end_ms.abs_diff(now_ms()) > 12_000 {
        return None;
    }
    let first = last.sequence.checked_sub(h.frames.len() as u64 - 1)?;
    if first == 0
        || !h.frames.iter().enumerate().all(|(i, f)| {
            f.sequence == first + i as u64
                && f.duration_ms > 0
                && f.end_ms <= last.end_ms
                && f.p50_ms <= f.p95_ms
                && f.p95_ms <= f.p99_ms
                && f.p99_ms <= f.worst_ms
                && f.late_starts <= f.missed
                && f.missed <= f.over_100
                && f.over_100 <= f.over_50
                && f.over_50 <= f.ticks
                && f.ticks <= f.pilot_ticks
                && f.slow_pilot_ticks <= f.pilot_ticks
        })
    {
        return None;
    }
    Some(h.frames)
}
/// Last forty seconds from this local server process. Treat absent measurements
/// as unknown. A reader never acknowledges, deletes or modifies the source.
pub fn recent(pid: u32) -> Option<VecDeque<Frame>> {
    let file = path(pid);
    snapshot(&file, pid).or_else(|| snapshot(&file, pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occupied_ticks_use_the_original_deadline_and_do_not_mix_in_empty_systems() {
        let m = Meter::default();
        let t = Duration::from_millis;
        for _ in 0..98 {
            m.tick(1, 4, t(5), t(3));
        }
        m.tick(2, 100, t(43), t(9));
        m.tick(3, 1, t(400), t(600));
        m.tick(4, 0, t(2000), t(3000));
        let f = m.rotate().finish(1, t(5000));
        assert_eq!(
            (f.ticks, f.empty_ticks, f.busiest, f.pilot_ticks),
            (100, 1, 100, 493)
        );
        assert_eq!(
            (f.p50_ms, f.p95_ms, f.p99_ms, f.worst_ms, f.worst_system),
            (8, 8, 52, 1000, 3)
        );
        assert_eq!(
            (f.start_p99_ms, f.work_p99_ms, f.over_50, f.over_100),
            (43, 9, 2, 1)
        );
        assert_eq!((f.missed, f.late_starts, f.slow_pilot_ticks), (1, 0, 101));
        m.tick(5, 2, t(998), Duration::from_micros(1999));
        m.tick(6, 3, t(1300), t(69));
        let f = m.rotate().finish(2, t(5100));
        assert_eq!(
            (f.ticks, f.missed, f.late_starts, f.p99_ms),
            (2, 1, 1, 1369)
        );
    }

    #[test]
    fn positive_work_ignores_self_damage_dummies_and_empty_cargo() {
        let m = Meter::default();
        let pilot = |who| Owner::Pilot {
            character: who,
            account: who,
        };
        let npc = Owner::Entity { corporation: 1 };
        m.mined(0);
        m.mined(197);
        m.hit(pilot(1), pilot(1), false);
        m.hit(pilot(1), pilot(2), false);
        m.hit(pilot(2), npc, true);
        m.hit(npc, pilot(1), false);
        m.hit(npc, npc, false);
        m.hit(pilot(1), Owner::Dummy, true);
        let f = m.rotate().frame;
        assert_eq!(
            (
                f.cycles,
                f.ore,
                f.pvp_hits,
                f.hits_on_npcs,
                f.hits_by_npcs,
                f.npc_kills
            ),
            (1, 197, 1, 1, 1, 1)
        );
        assert_eq!(m.rotate().frame, Frame::default());
    }

    #[test]
    fn another_process_can_read_bounded_complete_frames_until_the_writer_exits() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("space.stats");
        let mut file = temporary(&path)?;
        assert!(temporary(&path).is_err());
        let mut h = History {
            pid: 42,
            frames: (1..=8)
                .map(|sequence| Frame {
                    sequence,
                    end_ms: now_ms(),
                    duration_ms: 5000,
                    ..Default::default()
                })
                .collect(),
        };
        publish(&mut file, &h)?;
        assert_eq!(snapshot(&path, 42), Some(h.frames.clone()));
        assert_eq!(snapshot(&path, 1), None);
        file.rewind()?;
        file.write_all(&[0; 32])?;
        assert_eq!(snapshot(&path, 42), None);
        h.frames[3].sequence += 1;
        publish(&mut file, &h)?;
        assert_eq!(snapshot(&path, 42), None);
        h.frames[3].sequence -= 1;
        for frame in &mut h.frames {
            frame.end_ms -= 13_000;
        }
        publish(&mut file, &h)?;
        assert_eq!(snapshot(&path, 42), None);
        drop(file);
        #[cfg(windows)]
        assert!(!path.exists());
        Ok(())
    }
}
