//! Version 7 LogServer shared-memory receiver. All access to the
//! foreign mapping is serialized with the same named mutex as the producer.
use std::{ffi::CString, io, ptr, slice};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Memory::{
            CreateFileMappingA, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
            PAGE_READWRITE, UnmapViewOfFile,
        },
        Threading::{
            CreateEventA, CreateMutexA, ReleaseMutex, ResetEvent, SetEvent, WaitForSingleObject,
        },
    },
};

pub const RECORD_BYTES: usize = 0x250;
const CHANNEL_BYTES: usize = 0x60;
const CHANNEL_BASE: usize = 0x18;
const MAX_CHANNELS: usize = 1000;
const RECORD_BASE: usize = 0x17718;
const CAPACITY: usize = 4096;
const MAP_BYTES: usize = RECORD_BASE + CAPACITY * RECORD_BYTES + 7;

pub struct Frame {
    pub bytes: [u8; RECORD_BYTES],
    pub channel: Option<[u8; 66]>,
}

fn record_pid(record: &[u8]) -> Option<u32> {
    let offset = match super::number(&record[16..20]) {
        1 => 0x13c,
        2 => 0x11c,
        _ => return None,
    };
    let pid = super::number(&record[offset..offset + 4]);
    (pid != 0).then_some(pid)
}

impl Frame {
    pub fn pid(&self) -> u32 {
        record_pid(&self.bytes).expect("validated LogServer record")
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn new_handle(h: HANDLE) -> io::Result<Handle> {
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    let h = Handle(h);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "logging device object already exists",
        ));
    }
    Ok(h)
}
pub struct Device {
    _mapping: Handle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    mutex: Handle,
    _second_mutex: Handle,
    ready: Handle,
    processed: Handle,
}
impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
        }
    }
}
impl Device {
    pub fn create(name: &str) -> io::Result<Self> {
        if name.is_empty()
            || name.len() > 29
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid device name",
            ));
        }
        let named = |prefix: &str| CString::new(format!("{prefix}{name}")).unwrap();
        let name = named("");
        let a = named("a");
        let b = named("b");
        let c = named("c");
        let d = named("d");
        unsafe {
            let mutex = new_handle(CreateMutexA(ptr::null(), 0, a.as_ptr().cast()))?;
            let second_mutex = new_handle(CreateMutexA(ptr::null(), 0, b.as_ptr().cast()))?;
            let ready = new_handle(CreateEventA(ptr::null(), 1, 0, c.as_ptr().cast()))?;
            let processed = new_handle(CreateEventA(ptr::null(), 1, 0, d.as_ptr().cast()))?;
            let mapping = new_handle(CreateFileMappingA(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                MAP_BYTES as u32,
                name.as_ptr().cast(),
            ))?;
            let view = MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, MAP_BYTES);
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            let bytes = slice::from_raw_parts_mut(view.Value.cast::<u8>(), MAP_BYTES);
            bytes[..4].copy_from_slice(&0x0007_0000u32.to_le_bytes());
            bytes[4..8].copy_from_slice(&(CAPACITY as u32).to_le_bytes());
            Ok(Self {
                _mapping: mapping,
                view,
                mutex,
                _second_mutex: second_mutex,
                ready,
                processed,
            })
        }
    }

    /// Wait for the producer's flush event, with a low-rate fallback since the
    /// target signals it only when the producer fills the buffer or flushes.
    pub fn wait(&self, timeout_ms: u32) -> io::Result<()> {
        match unsafe { WaitForSingleObject(self.ready.0, timeout_ms) } {
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    pub fn drain(&self, pids: &[u32]) -> io::Result<(Vec<Frame>, u64, u64)> {
        self.drain_matching(|pid| pids.contains(&pid))
    }

    pub fn drain_all(&self) -> io::Result<(Vec<Frame>, u64, u64)> {
        self.drain_matching(|_| true)
    }

    fn drain_matching(&self, accepts: impl Fn(u32) -> bool) -> io::Result<(Vec<Frame>, u64, u64)> {
        // Reserve the whole bounded batch before taking the producer mutex.
        // Pushing at most CAPACITY records cannot allocate while it is held.
        let frames = Vec::with_capacity(CAPACITY);
        let acquired = unsafe { WaitForSingleObject(self.mutex.0, 1000) };
        if acquired == WAIT_ABANDONED {
            unsafe {
                ReleaseMutex(self.mutex.0);
            }
            return Err(io::Error::other("logging mutex abandoned"));
        }
        if acquired != WAIT_OBJECT_0 {
            return Err(io::Error::other("logging mutex timeout or failure"));
        }
        let result = self.drain_locked(accepts, frames);
        unsafe {
            ReleaseMutex(self.mutex.0);
        }
        result.map_err(io::Error::other)
    }
    fn drain_locked(
        &self,
        accepts: impl Fn(u32) -> bool,
        mut frames: Vec<Frame>,
    ) -> Result<(Vec<Frame>, u64, u64), &'static str> {
        // SAFETY: the mapping has our fixed size and the caller owns its mutex.
        let bytes = unsafe { slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), MAP_BYTES) };
        let u32_at = |p: &[u8]| u32::from_le_bytes(p.try_into().unwrap());
        let count = u32_at(&bytes[8..12]) as usize;
        let channels = u16::from_le_bytes(bytes[20..22].try_into().unwrap()) as usize;
        if u32_at(&bytes[..4]) != 0x0007_0000
            || u32_at(&bytes[4..8]) as usize != CAPACITY
            || count > CAPACITY
            || channels > MAX_CHANNELS
        {
            return Err("invalid shared logger header");
        }
        let (mut filtered, mut unknown) = (0u64, 0u64);
        for i in 0..count {
            let offset = RECORD_BASE + i * RECORD_BYTES;
            let r = &bytes[offset..offset + RECORD_BYTES];
            let Some(pid) = record_pid(r) else {
                unknown += 1;
                continue;
            };
            if !accepts(pid) {
                filtered += 1;
                continue;
            }
            let channel_id = u16::from_le_bytes(r[..2].try_into().unwrap()) as usize;
            let channel = if channel_id > 0 && channel_id <= channels {
                let start = CHANNEL_BASE + (channel_id - 1) * CHANNEL_BYTES + 16;
                Some(bytes[start..start + 66].try_into().unwrap())
            } else {
                None
            };
            frames.push(Frame {
                bytes: r.try_into().unwrap(),
                channel,
            });
        }
        bytes[8..12].fill(0);
        // Match LogServer: wake a producer waiting for its full buffer.
        unsafe {
            if WaitForSingleObject(self.ready.0, 0) == WAIT_OBJECT_0 {
                ResetEvent(self.ready.0);
                SetEvent(self.processed.0);
            }
        }
        Ok((frames, filtered, unknown))
    }
    #[cfg(test)]
    pub fn inject(&self, pid: u32, counter: u32) {
        assert_eq!(
            unsafe { WaitForSingleObject(self.mutex.0, 1000) },
            WAIT_OBJECT_0
        );
        unsafe {
            let bytes = slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), MAP_BYTES);
            let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
            assert!(n < CAPACITY);
            let r =
                &mut bytes[RECORD_BASE + n * RECORD_BYTES..RECORD_BASE + (n + 1) * RECORD_BYTES];
            r.fill(0);
            r[16..20].copy_from_slice(&2u32.to_le_bytes());
            r[0x11c..0x120].copy_from_slice(&pid.to_le_bytes());
            r[28..32].copy_from_slice(&counter.to_le_bytes());
            bytes[8..12].copy_from_slice(&((n + 1) as u32).to_le_bytes());
            ReleaseMutex(self.mutex.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::{
        Memory::OpenFileMappingA,
        Threading::{MUTEX_ALL_ACCESS, OpenMutexW},
    };

    struct OwnedProducer {
        _mapping: Handle,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        mutex: Handle,
    }
    impl OwnedProducer {
        fn open(name: &str) -> io::Result<Self> {
            let map = CString::new(name).unwrap();
            let lock: Vec<u16> = format!("a{name}\0").encode_utf16().collect();
            unsafe {
                let handle = OpenFileMappingA(FILE_MAP_ALL_ACCESS, 0, map.as_ptr().cast());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mapping = Handle(handle);
                let handle = OpenMutexW(MUTEX_ALL_ACCESS, 0, lock.as_ptr());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mutex = Handle(handle);
                let view = MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, MAP_BYTES);
                if view.Value.is_null() {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    _mapping: mapping,
                    view,
                    mutex,
                })
            }
        }
        fn push(&self, pid: u32, start: u32, count: usize) -> usize {
            assert_eq!(
                unsafe { WaitForSingleObject(self.mutex.0, 1000) },
                WAIT_OBJECT_0
            );
            unsafe {
                let bytes = slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), MAP_BYTES);
                let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
                let amount = count.min(CAPACITY - n);
                bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
                bytes[40..47].copy_from_slice(b"Fixture");
                bytes[73..82].copy_from_slice(b"Synthetic");
                for i in 0..amount {
                    let offset = RECORD_BASE + (n + i) * RECORD_BYTES;
                    let record = &mut bytes[offset..offset + RECORD_BYTES];
                    record.fill(0);
                    record[..2].copy_from_slice(&1u16.to_le_bytes());
                    record[16..20].copy_from_slice(&2u32.to_le_bytes());
                    let index = start + i as u32;
                    record[24..28].copy_from_slice(
                        &(if index.is_multiple_of(4) { 8u32 } else { 4 }).to_le_bytes(),
                    );
                    record[0x11c..0x120].copy_from_slice(&pid.to_le_bytes());
                    let msg = fixture_payload(index);
                    record[28..28 + msg.len()].copy_from_slice(msg.as_bytes());
                    record[0x140..0x144].copy_from_slice(&index.to_le_bytes());
                }
                bytes[8..12].copy_from_slice(&((n + amount) as u32).to_le_bytes());
                ReleaseMutex(self.mutex.0);
                amount
            }
        }
    }
    impl Drop for OwnedProducer {
        fn drop(&mut self) {
            unsafe {
                UnmapViewOfFile(self.view);
            }
        }
    }
    fn fixture_payload(index: u32) -> String {
        let mut text = match index % 4 {
            0 => format!("fixture {index:06} error password=fixture-secret "),
            1 => format!("fixture {index:06} info UTF8 É漢 "),
            2 => format!("fixture {index:06} warning connection detail "),
            _ => format!("fixture {index:06} notice normal event "),
        };
        let target = [100, 150, 200, 255][index as usize % 4];
        while text.len() < target {
            text.push('x');
        }
        text
    }
    #[test]
    fn shared_device_filters_by_pid_and_preserves_order() -> io::Result<()> {
        let name = format!("CrucysianTest{}", std::process::id());
        let device = Device::create(&name)?;
        assert!(matches!(Device::create(&name), Err(e) if e.kind()==io::ErrorKind::AlreadyExists));
        device.inject(42, 1);
        device.inject(99, 9);
        device.inject(42, 2);
        let (frames, filtered, unknown) = device.drain(&[42])?;
        assert_eq!((filtered, unknown, frames.len()), (1, 0, 2));
        assert_eq!(
            u32::from_le_bytes(frames[0].bytes[28..32].try_into().unwrap()),
            1
        );
        assert_eq!(
            u32::from_le_bytes(frames[1].bytes[28..32].try_into().unwrap()),
            2
        );
        assert!(device.drain(&[42])?.0.is_empty());
        Ok(())
    }
    #[test]
    fn independently_opened_producer_and_reader_exchange_owned_records() -> io::Result<()> {
        let name = format!("CrucysianProbe{}", std::process::id());
        let receiver = Device::create(&name)?;
        let producer = OwnedProducer::open(&name)?;
        assert_eq!(producer.push(77, 10, 3), 3);
        let (frames, filtered, unknown) = receiver.drain(&[77])?;
        assert_eq!((frames.len(), filtered, unknown), (3, 0, 0));
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(
                u32::from_le_bytes(frame.bytes[0x140..0x144].try_into().unwrap()),
                10 + i as u32
            );
        }
        Ok(())
    }

    /// Deliberate manual benchmark, never run as part of ordinary test suites.
    #[test]
    #[ignore = "synthetic throughput benchmark writes local evidence"]
    fn synthetic_sustained_and_burst() -> io::Result<()> {
        use std::{
            io::Write,
            sync::{Arc, atomic::Ordering, mpsc},
            thread,
            time::{Duration, Instant},
        };
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::{
                ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
                Threading::{GetCurrentProcess, GetProcessTimes},
            },
        };
        fn cpu_time() -> io::Result<u64> {
            let mut a = FILETIME::default();
            let mut b = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if unsafe {
                GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut kernel, &mut user)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let value = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            Ok(value(kernel) + value(user))
        }
        let cpu_start = cpu_time()?;
        let name = format!("CrucysianBench{}", std::process::id());
        let receiver = Device::create(&name)?;
        let (tx, rx) = mpsc::sync_channel::<Vec<Frame>>(8);
        let (file_tx, file_rx) = mpsc::sync_channel::<Arc<crate::Output>>(8);
        let (live_tx, live_rx) = mpsc::sync_channel::<Arc<crate::Output>>(8);
        let stats = Arc::new(crate::Stats::default());
        let file_writer = thread::spawn(move || -> io::Result<(u64, u64)> {
            let dir = std::path::Path::new("../../_local/clientlogs-bench");
            std::fs::create_dir_all(dir)?;
            let mut output =
                io::BufWriter::new(std::fs::File::create(dir.join("synthetic.ndjson"))?);
            let mut count = 0u64;
            while let Ok(packet) = file_rx.recv() {
                for line in &packet.lines {
                    output.write_all(line)?;
                    output.write_all(b"\n")?;
                }
                count += packet.records;
            }
            output.flush()?;
            Ok((
                count,
                std::fs::metadata(dir.join("synthetic.ndjson"))?.len(),
            ))
        });
        let live_writer = thread::spawn(move || -> io::Result<(u64, u64)> {
            let mut sink = io::sink();
            let mut count = 0u64;
            let mut bytes = 0u64;
            while let Ok(packet) = live_rx.recv() {
                for line in &packet.lines {
                    sink.write_all(line)?;
                    sink.write_all(b"\n")?;
                    bytes += line.len() as u64 + 1;
                }
                count += packet.records;
            }
            Ok((count, bytes))
        });
        let formatter_stats = Arc::clone(&stats);
        let formatter = thread::spawn(move || -> io::Result<(u64, u64, u64)> {
            let mut next = 0u64;
            let mut expected_bytes = 0u64;
            let mut redacted = 0u64;
            while let Ok(frames) = rx.recv() {
                let mut lines = Vec::with_capacity(frames.len());
                for frame in frames {
                    let n = u32::from_le_bytes(frame.bytes[0x140..0x144].try_into().unwrap());
                    assert_eq!(n as u64, next, "record order");
                    next += 1;
                    let value = crate::serialize_frame(
                        frame,
                        next,
                        "2026-11-01T00:00:00.000Z",
                        "benchmark-session",
                    );
                    assert_eq!(value["channel"], "Fixture/Synthetic");
                    if n % 4 == 0 {
                        assert_eq!(value["redacted"], true);
                        redacted += 1;
                    }
                    let line = serde_json::to_vec(&value)?;
                    assert!(
                        !line
                            .windows(b"fixture-secret".len())
                            .any(|w| w == b"fixture-secret")
                    );
                    expected_bytes += line.len() as u64 + 1;
                    lines.push(line);
                }
                let output = Arc::new(crate::Output {
                    records: lines.len() as u64,
                    lines,
                    terminal: None,
                });
                crate::fanout(&file_tx, &output, &formatter_stats.file_dropped);
                crate::fanout(&live_tx, &output, &formatter_stats.live_dropped);
            }
            Ok((next, expected_bytes, redacted))
        });
        let producer_name = name.clone();
        let producer = thread::spawn(move || -> io::Result<(Duration, Duration)> {
            let p = OwnedProducer::open(&producer_name)?;
            let beginning = Instant::now();
            let mut sent = 0u32;
            let mut sustained = None;
            while sent < 110_000 {
                let size = (110_000 - sent).min(200) as usize;
                let n = p.push(77, sent, size);
                sent += n as u32;
                if n == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
                if sent <= 60_000 {
                    let deadline = beginning + Duration::from_micros(sent as u64 * 50);
                    if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
                        thread::sleep(delay);
                    }
                }
                if sent == 60_000 && sustained.is_none() {
                    sustained = Some(beginning.elapsed());
                }
            }
            let sustained = sustained.expect("completed sustained phase");
            Ok((sustained, beginning.elapsed() - sustained))
        });
        let beginning = Instant::now();
        let mut read = 0usize;
        let mut dropped = 0usize;
        while read < 110_000 {
            receiver.wait(5)?;
            let (frames, filtered, unknown) = receiver.drain(&[77])?;
            assert_eq!((filtered, unknown), (0, 0));
            read += frames.len();
            if !frames.is_empty()
                && let Err(err) = tx.try_send(frames)
            {
                match err {
                    mpsc::TrySendError::Full(v) | mpsc::TrySendError::Disconnected(v) => {
                        dropped += v.len()
                    }
                }
            }
        }
        let (sustained, burst) = producer.join().unwrap()?;
        drop(tx);
        let (formatted, expected_bytes, redacted) = formatter.join().unwrap()?;
        let (written, disk_bytes) = file_writer.join().unwrap()?;
        let (streamed, live_bytes) = live_writer.join().unwrap()?;
        let file_dropped = stats.file_dropped.load(Ordering::Relaxed);
        let live_dropped = stats.live_dropped.load(Ordering::Relaxed);
        let cpu_100ns = cpu_time()?.saturating_sub(cpu_start);
        let mut memory: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        memory.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.cb) } == 0 {
            return Err(io::Error::last_os_error());
        }
        println!(
            "BENCH produced=110000 read={read} formatted={formatted} written={written} streamed={streamed} dropped={dropped} file_dropped={file_dropped} live_dropped={live_dropped} redacted={redacted} expected_bytes={expected_bytes} disk_bytes={disk_bytes} live_bytes={live_bytes} cpu_100ns={cpu_100ns} peak_working_set={} sustained_ms={} burst_ms={} total_ms={}",
            memory.PeakWorkingSetSize,
            sustained.as_millis(),
            burst.as_millis(),
            beginning.elapsed().as_millis()
        );
        assert_eq!(
            (
                formatted,
                written,
                streamed,
                dropped,
                file_dropped,
                live_dropped
            ),
            (110_000, 110_000, 110_000, 0, 0, 0)
        );
        assert_eq!(
            (redacted, expected_bytes, disk_bytes, live_bytes),
            (27_500, disk_bytes, disk_bytes, disk_bytes)
        );
        Ok(())
    }
}
