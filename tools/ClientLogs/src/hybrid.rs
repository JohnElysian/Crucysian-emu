use super::{Batch, Device, Records, Stats, Target, loglite, send_frames, send_policy};
use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    thread,
    time::{Duration, Instant},
};

pub fn run(
    device_name: &str,
    tx: &SyncSender<Batch>,
    stats: &Stats,
    stop: &AtomicBool,
    formatter_stopped: &AtomicBool,
) -> io::Result<()> {
    let mut legacy = None;
    let mut legacy_problem = None;
    let mut tcp = Some(loglite::Receiver::default());
    let mut tcp_problem = None;
    let mut legacy_clients = HashMap::<u32, Target>::new();
    let mut retry = Instant::now();
    let mut status_at = Instant::now();
    let mut previous = None;
    let mut busy = true;
    loop {
        let closing = stop.load(Ordering::Acquire);
        if closing {
            // Keep draining any attached legacy processes if the viewer goes
            // away. A full mapping would block those games in the Blue logger.
            tcp = None;
        }
        if !closing && Instant::now() >= retry {
            if legacy.is_none() {
                match Device::create(device_name) {
                    Ok(device) => {
                        legacy = Some(device);
                        legacy_problem = None;
                    }
                    Err(error) => {
                        legacy_problem = Some(format!("LogServer {device_name}: {error}"))
                    }
                }
            }
            tcp_problem = tcp.as_mut().and_then(loglite::Receiver::bind_missing);
            retry = Instant::now() + Duration::from_secs(2);
        }

        let timeout = if busy {
            0
        } else if tcp.as_ref().is_some_and(|tcp| tcp.connected() != 0) {
            20
        } else {
            100
        };
        if let Some(device) = &legacy {
            match device.wait(timeout).and_then(|_| device.drain_all()) {
                Ok((frames, _, unknown)) => {
                    legacy_problem = None;
                    stats.malformed.fetch_add(unknown, Ordering::Relaxed);
                    for frame in &frames {
                        let pid = frame.pid();
                        if let Entry::Vacant(entry) = legacy_clients.entry(pid)
                            && let Ok(target) = Target::open(pid)
                        {
                            entry.insert(target);
                        }
                    }
                    if !frames.is_empty() {
                        send_frames(tx, Records::Legacy(frames), stats, true);
                    }
                }
                Err(error) => {
                    legacy_problem = Some(format!("LogServer {device_name}: {error}"));
                    thread::sleep(Duration::from_millis(100));
                }
            }
        } else if timeout != 0 {
            thread::sleep(Duration::from_millis(u64::from(timeout)));
        }

        let mut modern_clients = 0;
        busy = false;
        if let Some(tcp) = &mut tcp {
            let mut bytes = 0;
            let mut frames = Vec::new();
            let (more, malformed) = tcp.poll(|frame| {
                bytes += frame.message.len();
                frames.push(frame);
                if frames.len() >= 1024 || bytes >= 256 * 1024 {
                    send_frames(
                        tx,
                        Records::LogLite(std::mem::take(&mut frames)),
                        stats,
                        true,
                    );
                    bytes = 0;
                }
            });
            if !frames.is_empty() {
                send_frames(tx, Records::LogLite(frames), stats, true);
            }
            busy = more;
            stats.malformed.fetch_add(malformed, Ordering::Relaxed);
            modern_clients = tcp.connected();
        }

        legacy_clients.retain(|_, process| !process.exited().unwrap_or(false));
        let legacy_count = legacy_clients.len() as u64;
        let count = legacy_count + modern_clients as u64;
        stats.clients.store(count, Ordering::Relaxed);
        stats.legacy_clients.store(legacy_count, Ordering::Relaxed);
        if closing && legacy_count == 0 {
            return Ok(());
        }
        if formatter_stopped.load(Ordering::Acquire) {
            stop.store(true, Ordering::Release);
        }
        let state = if closing {
            "stopping"
        } else if legacy_problem.is_some() && tcp_problem.is_some() {
            "degraded"
        } else {
            "ready"
        };
        let issue = match (&legacy_problem, &tcp_problem) {
            (Some(legacy), Some(tcp)) => Some(format!("{legacy}\n{tcp}")),
            (Some(issue), None) | (None, Some(issue)) => Some(issue.clone()),
            (None, None) => None,
        };
        let current = (count, state, issue);
        if previous.as_ref() != Some(&current) || status_at.elapsed() >= Duration::from_secs(1) {
            send_policy(tx, Batch::Status(state, current.2.clone()), stats, true);
            previous = Some(current);
            status_at = Instant::now();
        }
    }
}
