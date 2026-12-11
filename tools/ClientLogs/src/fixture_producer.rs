//! Owned synthetic logger for isolated integration tests. It never opens EVE.
#![cfg_attr(windows, windows_subsystem = "windows")]
use std::{
    ffi::CString,
    io, slice, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
    System::{
        Memory::{
            FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingA,
            UnmapViewOfFile,
        },
        Threading::{
            EVENT_ALL_ACCESS, MUTEX_ALL_ACCESS, OpenEventA, OpenMutexW, ReleaseMutex, ResetEvent,
            SetEvent, WaitForSingleObject,
        },
    },
};
const BASE: usize = 0x17718;
const WIDTH: usize = 0x250;
const CAP: usize = 4096;
const SIZE: usize = BASE + CAP * WIDTH + 7;
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
struct Producer {
    _mapping: Handle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    mutex: Handle,
    ready: Handle,
    processed: Handle,
}
impl Drop for Producer {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
        }
    }
}
impl Producer {
    fn open(name: &str) -> io::Result<Self> {
        let name_c = CString::new(name).unwrap();
        let c = CString::new(format!("c{name}")).unwrap();
        let d = CString::new(format!("d{name}")).unwrap();
        let a: Vec<u16> = format!("a{name}\0").encode_utf16().collect();
        unsafe {
            let mapping = OpenFileMappingA(FILE_MAP_ALL_ACCESS, 0, name_c.as_ptr().cast());
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mapping = Handle(mapping);
            let mutex = OpenMutexW(MUTEX_ALL_ACCESS, 0, a.as_ptr());
            if mutex.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mutex = Handle(mutex);
            let ready = OpenEventA(EVENT_ALL_ACCESS, 0, c.as_ptr().cast());
            if ready.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ready = Handle(ready);
            let processed = OpenEventA(EVENT_ALL_ACCESS, 0, d.as_ptr().cast());
            if processed.is_null() {
                return Err(io::Error::last_os_error());
            }
            let processed = Handle(processed);
            let view = MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, SIZE);
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                _mapping: mapping,
                view,
                mutex,
                ready,
                processed,
            })
        }
    }
    fn push(&self, start: u32, want: usize) -> io::Result<usize> {
        if unsafe { WaitForSingleObject(self.mutex.0, 1000) } != WAIT_OBJECT_0 {
            return Err(io::Error::other("fixture mutex unavailable"));
        }
        unsafe {
            let bytes = slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), SIZE);
            let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
            let version = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            if version == 0 {
                ReleaseMutex(self.mutex.0);
                return Ok(0);
            }
            if version != 0x70000 || n > CAP {
                ReleaseMutex(self.mutex.0);
                return Err(io::Error::other("fixture mapping invalid"));
            }
            if n == CAP {
                SetEvent(self.ready.0);
                ResetEvent(self.processed.0);
                ReleaseMutex(self.mutex.0);
                WaitForSingleObject(self.processed.0, 1000);
                return Ok(0);
            }
            bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
            bytes[40..47].copy_from_slice(b"Fixture");
            bytes[73..82].copy_from_slice(b"Synthetic");
            let count = want.min(CAP - n);
            for i in 0..count {
                let index = start + i as u32;
                let offset = BASE + (n + i) * WIDTH;
                let r = &mut bytes[offset..offset + WIDTH];
                r.fill(0);
                r[..2].copy_from_slice(&1u16.to_le_bytes());
                r[16..20].copy_from_slice(&2u32.to_le_bytes());
                r[24..28].copy_from_slice(
                    &(if index.is_multiple_of(4) { 8u32 } else { 4 }).to_le_bytes(),
                );
                r[0x11c..0x120].copy_from_slice(&std::process::id().to_le_bytes());
                let msg = payload(index);
                r[28..28 + msg.len()].copy_from_slice(msg.as_bytes());
            }
            bytes[8..12].copy_from_slice(&((n + count) as u32).to_le_bytes());
            ReleaseMutex(self.mutex.0);
            Ok(count)
        }
    }
}
fn payload(index: u32) -> String {
    let mut text = match index % 4 {
        0 => format!("fixture {index:06} error password=fixture-secret "),
        1 => format!("fixture {index:06} info UTF8 É漢 "),
        2 => format!("fixture {index:06} warning connection detail "),
        _ => format!("fixture {index:06} notice normal event "),
    };
    let target = [100, 150, 200, 255][index as usize % 4];
    while text.len() < target {
        text.push('x')
    }
    text
}
fn run() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--device") {
        return Err(io::Error::other("expected --device"));
    }
    let name = args
        .next()
        .ok_or_else(|| io::Error::other("missing device"))?;
    if args.next().is_some()
        || !name.starts_with("CrucysianTest")
        || name.len() > 29
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(io::Error::other("invalid fixture device"));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let producer = loop {
        match Producer::open(&name) {
            Ok(p) => break p,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return Err(e),
        }
    };
    let start = Instant::now();
    let mut n = 0u32;
    while n < 110_000 {
        if start.elapsed() > Duration::from_secs(30) {
            return Err(io::Error::other("fixture producer timed out"));
        }
        let wrote = producer.push(n, (110_000 - n).min(200) as usize)?;
        n += wrote as u32;
        if wrote == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        if n <= 60_000 {
            let deadline = start + Duration::from_micros(n as u64 * 50);
            if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
                thread::sleep(delay)
            }
        }
    }
    println!("owned fixture emitted {n} records");
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("OwnedLogProducer: {e}");
        std::process::exit(1)
    }
}
