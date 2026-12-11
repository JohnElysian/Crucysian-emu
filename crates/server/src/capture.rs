//! Developer recording of what an authenticated session says and is told, for the
//! login rush benchmark (which replays a stock client's calls): set
//! `CRUCYSIAN_CAPTURE_CALLS=<directory>` before starting the server. Off otherwise:
//! nothing is recorded and every hook costs one load of a static.
//!
//! Only decrypted traffic after authentication is recorded (the session loop's
//! frames): the GPS handshake, which carries the password, never reaches it. One
//! JSON line per frame: the connection (the session cipher's identity), the time
//! since the server started, the direction and the marshal bytes in hex.
use crate::crypto::SessionCipher;
use std::{
    fs::File,
    io::{BufWriter, Write},
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

struct Recorder {
    started: Instant,
    out: Mutex<BufWriter<File>>,
}
static RECORDER: LazyLock<Option<Recorder>> = LazyLock::new(|| {
    let directory = std::env::var_os("CRUCYSIAN_CAPTURE_CALLS")?;
    let directory = std::path::PathBuf::from(directory);
    std::fs::create_dir_all(&directory).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = directory.join(format!("session-traffic-{stamp}.ndjson"));
    let file = File::create(&path).ok()?;
    eprintln!("recording session traffic to {}", path.display());
    Some(Recorder {
        started: Instant::now(),
        out: Mutex::new(BufWriter::new(file)),
    })
});

/// The connection a frame belongs to: its session cipher, unique while it lives.
pub(crate) fn key(cipher: &Arc<SessionCipher>) -> usize {
    Arc::as_ptr(cipher) as usize
}
/// Record one decrypted frame when recording is on.
pub(crate) fn record(connection: usize, outbound: bool, bytes: &[u8]) {
    let Some(recorder) = RECORDER.as_ref() else {
        return;
    };
    let mut line = String::with_capacity(bytes.len() * 2 + 96);
    let micros = recorder.started.elapsed().as_micros();
    line.push_str(&format!(
        "{{\"conn\":{connection},\"t_us\":{micros},\"dir\":\"{}\",\"hex\":\"",
        if outbound { "out" } else { "in" }
    ));
    for byte in bytes {
        line.push_str(&format!("{byte:02x}"));
    }
    line.push_str("\"}\n");
    if let Ok(mut out) = recorder.out.lock() {
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}
