//! A stalled real stdout pipe must not stop the native shared-memory drain.
#![cfg(all(windows, feature = "fixture"))]

use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Processes {
    producer: Child,
    collector: Option<Child>,
}
impl Drop for Processes {
    fn drop(&mut self) {
        // The reader must outlive its producer, including after a failed test.
        if self.producer.try_wait().ok().flatten().is_none() {
            let _ = self.producer.kill();
        }
        let _ = self.producer.wait();
        if let Some(collector) = self.collector.as_mut()
            && wait(collector, Duration::from_secs(25)).is_err()
        {
            let _ = collector.kill();
            let _ = collector.wait();
        }
    }
}

fn wait(child: &mut Child, timeout: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "fixture timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stalled_pipe_preserves_file_capture_and_marks_unacknowledged_tail() -> io::Result<()> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .canonicalize()?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let device = format!("CrucysianTestStall{}", std::process::id());
    let dir = root
        .join("_local")
        .join(format!("clientlogs-stalled-{stamp}"));
    fs::create_dir_all(&dir)?;
    let producer = Command::new(env!("CARGO_BIN_EXE_OwnedLogProducer"))
        .args(["--device", &device])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut processes = Processes {
        producer,
        collector: None,
    };
    let collector = Command::new(env!("CARGO_BIN_EXE_ClientLogs"))
        .current_dir(&root)
        .args([
            "--pid",
            &processes.producer.id().to_string(),
            "--fixture-device",
            &device,
            "--log-dir",
        ])
        .arg(&dir)
        .stdin(Stdio::null())
        // Keep the pipe open but deliberately never read it, including at exit.
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    processes.collector = Some(collector);
    assert!(wait(&mut processes.producer, Duration::from_secs(35))?.success());
    assert!(
        wait(
            processes.collector.as_mut().unwrap(),
            Duration::from_secs(25)
        )?
        .success()
    );

    let mut records = 0usize;
    let mut sequences = Vec::with_capacity(110_000);
    let mut correction = None;
    for slot in 0..4 {
        let path = dir.join(format!("clientlogs-{slot}.ndjson"));
        if !path.exists() {
            continue;
        }
        for line in BufReader::new(fs::File::open(path)?).lines() {
            let value: Value = serde_json::from_str(&line?)?;
            if value["type"] == "record" {
                records += 1;
                sequences.push(value["seq"].as_u64().unwrap());
            } else if value["message"]
                .as_str()
                .is_some_and(|s| s.contains("not acknowledged"))
            {
                correction = Some(value);
            }
        }
    }
    sequences.sort_unstable();
    let correction = correction.expect("private file must report the unacknowledged pipe");
    assert_eq!(correction["records"], 110_000);
    let mut previous = 0u64;
    let mut gaps = 0u64;
    for seq in sequences {
        assert!(seq > previous && seq <= 110_000);
        gaps += seq - previous - 1;
        previous = seq;
    }
    gaps += 110_000 - previous;
    assert_eq!(records as u64 + gaps, 110_000);
    assert_eq!(correction["dropped"], gaps);
    assert_eq!(correction["file_dropped"], 0);
    assert_eq!(correction["file_error"], false);
    assert_eq!(correction["live_error"], true);
    assert!(correction["live_pending"].as_u64().unwrap() > 0);
    // Retain the ignored receipt directory for diagnosis; no client or global
    // EVE objects were touched by this unique-device fixture.
    Ok(())
}
