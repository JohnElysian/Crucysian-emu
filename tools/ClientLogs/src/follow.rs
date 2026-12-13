//! Read-only, bounded follower for the collector's private rotating NDJSON files.
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

const SLOTS: usize = 4;
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_LINE: u64 = 65536;
const BATCH_BYTES: u64 = 1024 * 1024;
const MAX_HISTORY_FILES: usize = 8192;

#[derive(Clone, Debug)]
struct Cursor {
    session: String,
    generation: u64,
    slot: usize,
    offset: u64,
    seq: u64,
    head: u64,
}
impl Cursor {
    fn value(&self) -> Value {
        json!({"session_id":self.session,"generation":self.generation,"slot":self.slot,"offset":self.offset,"seq":self.seq,"head":format!("{:016x}", self.head)})
    }
    fn from_value(v: &Value) -> io::Result<Self> {
        let session = v["session_id"]
            .as_str()
            .ok_or_else(|| invalid("cursor session"))?
            .to_owned();
        if session.is_empty()
            || session.len() > 128
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid("cursor session"));
        }
        let slot = v["slot"].as_u64().ok_or_else(|| invalid("cursor slot"))?;
        let c = Self {
            session,
            generation: v["generation"]
                .as_u64()
                .ok_or_else(|| invalid("cursor generation"))?,
            slot: slot as usize,
            offset: v["offset"]
                .as_u64()
                .ok_or_else(|| invalid("cursor offset"))?,
            seq: v["seq"]
                .as_u64()
                .ok_or_else(|| invalid("cursor sequence"))?,
            head: u64::from_str_radix(
                v["head"].as_str().ok_or_else(|| invalid("cursor header"))?,
                16,
            )
            .map_err(|_| invalid("cursor header"))?,
        };
        if slot >= SLOTS as u64 || c.generation % SLOTS as u64 != slot || c.offset > MAX_FILE {
            return Err(invalid("cursor bounds"));
        }
        Ok(c)
    }
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("clientlogs-{slot}.ndjson"))
}
fn open_slot(dir: &Path, slot: usize) -> io::Result<Option<File>> {
    let p = path(dir, slot);
    match fs::symlink_metadata(&p) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() || m.len() > MAX_FILE => {
            Err(invalid("invalid log slot"))
        }
        Ok(_) => Ok(Some(File::open(p)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// On-demand private history, never used as the live feed. Archive names
/// identify the replacing session, so membership comes from each record.
fn history(dir: &Path, session: &str, out: &mut impl Write) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    let mut paths = Vec::new();
    let archive_dir = dir.join("history");
    match fs::symlink_metadata(&archive_dir) {
        Ok(m) if m.is_dir() && m.file_attributes() & 0x400 == 0 => {
            for entry in fs::read_dir(&archive_dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("clientlogs-archive-") && name.ends_with(".ndjson") {
                    if paths.len() >= MAX_HISTORY_FILES {
                        return Err(invalid("history file count exceeds limit"));
                    }
                    paths.push(entry.path());
                }
            }
        }
        Ok(_) => return Err(invalid("invalid history directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    for slot in 0..SLOTS {
        let path = path(dir, slot);
        match fs::symlink_metadata(&path) {
            Ok(_) => paths.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut segments = Vec::new();
    for path in paths {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.file_attributes() & 0x400 != 0 || meta.len() > MAX_FILE {
            return Err(invalid("invalid history segment"));
        }
        let mut reader = BufReader::new(File::open(&path)?);
        let mut first = None;
        let mut found = false;
        while let Some((_, bytes)) = line(&mut reader)? {
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| invalid("malformed history line"))?;
            if value["session_id"] == session {
                found = true;
                if let Some(seq) = value["seq"].as_u64() {
                    first = Some(seq);
                    break;
                }
            }
        }
        if found {
            segments.push((first.unwrap_or(u64::MAX), path));
        }
    }
    segments.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if segments.is_empty() {
        return Err(invalid("session not present in history"));
    }
    let mut last = 0u64;
    let mut gaps = false;
    let mut terminal = false;
    for (_, path) in segments {
        let mut reader = BufReader::new(File::open(path)?);
        while let Some((_, bytes)) = line(&mut reader)? {
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| invalid("malformed history line"))?;
            if value["session_id"] != session {
                continue;
            }
            if let Some(seq) = value["seq"].as_u64() {
                if seq <= last {
                    return Err(invalid("overlapping or out-of-order history segments"));
                }
                if seq != last.saturating_add(1) {
                    gaps = true;
                    emit(
                        out,
                        &json!({"type":"history_missed","expected_seq":last.saturating_add(1),"next_seq":seq}),
                    )?;
                }
                last = seq;
                emit(out, &json!({"type":"entry","entry":value}))?;
            } else if value["type"] == "status"
                && (value["state"] == "stopped" || value["state"] == "error")
            {
                terminal = true;
                emit(out, &json!({"type":"entry","entry":value}))?;
            }
        }
        if reader.stream_position()? < reader.get_ref().metadata()?.len() {
            return Err(invalid("history has an incomplete trailing line"));
        }
    }
    emit(
        out,
        &json!({"type":"history_end","session_id":session,"last_seq":last,"no_sequence_gaps":!gaps,"terminal_seen":terminal}),
    )?;
    out.flush()
}
// Does not advance an offset for an incomplete line. The 64 KiB limit bounds
// memory even if a file contains malformed data or is still being written.
fn line(reader: &mut BufReader<File>) -> io::Result<Option<(u64, Vec<u8>)>> {
    let start = reader.stream_position()?;
    let mut data = Vec::new();
    reader.take(MAX_LINE + 1).read_until(b'\n', &mut data)?;
    if data.len() as u64 > MAX_LINE {
        return Err(invalid("log line too long"));
    }
    if data.last() != Some(&b'\n') {
        reader.seek(SeekFrom::Start(start))?;
        return Ok(None);
    }
    Ok(Some((reader.stream_position()?, data)))
}
fn fingerprint(value: &Value) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for b in value.to_string().bytes() {
        hash = (hash ^ b as u64).wrapping_mul(0x100000001b3);
    }
    hash
}
fn rotated(v: &Value, session: &str) -> Option<u64> {
    if v["type"] == "status" && v["state"] == "rotated" && v["session_id"] == session {
        v["file_generation"].as_u64()
    } else {
        None
    }
}
fn header(dir: &Path, slot: usize) -> io::Result<Option<Value>> {
    let Some(f) = open_slot(dir, slot)? else {
        return Ok(None);
    };
    let mut r = BufReader::new(f);
    Ok(match line(&mut r)? {
        Some((_, b)) => serde_json::from_slice(&b).ok(),
        None => None,
    })
}
// The initial slot may append to an earlier session. Scan it once to find this
// session. Subsequent polls inspect only headers and newly appended bytes.
fn discover(dir: &Path, session: &str, min_generation: u64) -> io::Result<Option<Cursor>> {
    let mut found: Vec<Cursor> = Vec::new();
    for slot in 0..SLOTS {
        let Some(f) = open_slot(dir, slot)? else {
            continue;
        };
        let mut r = BufReader::new(f);
        let first = line(&mut r)?;
        if let Some((_, ref bytes)) = first {
            let v: Value =
                serde_json::from_slice(bytes).map_err(|_| invalid("malformed log header"))?;
            if let Some(generation) = rotated(&v, session) {
                if generation == 0 || generation % SLOTS as u64 != slot as u64 {
                    return Err(invalid("invalid rotation marker"));
                }
                if generation >= min_generation {
                    found.push(Cursor {
                        session: session.to_owned(),
                        generation,
                        slot,
                        offset: 0,
                        seq: 0,
                        head: fingerprint(&v),
                    });
                }
                continue;
            }
            if slot != 0 || min_generation > 0 {
                continue;
            }
            r.seek(SeekFrom::Start(0))?;
            while let Some((end, bytes)) = line(&mut r)? {
                let value: Value =
                    serde_json::from_slice(&bytes).map_err(|_| invalid("malformed log line"))?;
                if value["session_id"] == session {
                    found.push(Cursor {
                        session: session.to_owned(),
                        generation: 0,
                        slot,
                        offset: end - bytes.len() as u64,
                        seq: 0,
                        head: fingerprint(&v),
                    });
                    break;
                }
            }
        }
    }
    found.sort_by_key(|c| c.generation);
    Ok(found.into_iter().next())
}
fn emit(out: &mut impl Write, v: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, v)?;
    out.write_all(b"\n")
}
fn poll(
    dir: &Path,
    c: &mut Cursor,
    out: &mut impl Write,
    stale_reported: &mut bool,
) -> io::Result<bool> {
    let file = open_slot(dir, c.slot)?;
    let stale = match &file {
        None => true,
        Some(file) => {
            let len = file.metadata()?.len();
            if len < c.offset {
                true
            } else {
                match header(dir, c.slot)? {
                    Some(v) => fingerprint(&v) != c.head,
                    None => true,
                }
            }
        }
    };
    if stale {
        if !*stale_reported {
            emit(
                out,
                &json!({"type":"history_missed","cursor":c.value(),"reason":"slot_reused_or_unavailable"}),
            )?;
            *stale_reported = true;
        }
        if let Some(mut next) = discover(dir, &c.session, c.generation.saturating_add(1))? {
            next.seq = c.seq;
            *c = next;
            *stale_reported = false;
            return Ok(true);
        }
        return Ok(false);
    }
    let mut reader = BufReader::new(file.unwrap());
    reader.seek(SeekFrom::Start(c.offset))?;
    let initial = c.offset;
    while c.offset - initial < BATCH_BYTES {
        let Some((end, bytes)) = line(&mut reader)? else {
            break;
        };
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| invalid("malformed log line"))?;
        if value["session_id"] != c.session {
            c.offset = end;
            continue;
        }
        if let Some(seq) = value["seq"].as_u64() {
            if seq > c.seq.saturating_add(1) {
                emit(
                    out,
                    &json!({"type":"history_missed","cursor":c.value(),"expected_seq":c.seq.saturating_add(1),"next_seq":seq}),
                )?;
            }
            if seq <= c.seq {
                c.offset = end;
                continue;
            }
            c.seq = seq;
        }
        c.offset = end;
        emit(
            out,
            &json!({"type":"entry","cursor":c.value(),"entry":value}),
        )?;
    }
    if c.offset != initial {
        return Ok(true);
    }
    let next = (c.slot + 1) % SLOTS;
    if let Some(v) = header(dir, next)?
        && let Some(g) = rotated(&v, &c.session)
        && g > c.generation
    {
        if g % SLOTS as u64 != next as u64 {
            return Err(invalid("invalid rotation marker"));
        }
        if reader.get_ref().metadata()?.len() > c.offset {
            emit(
                out,
                &json!({"type":"history_missed","cursor":c.value(),"reason":"incomplete_line_at_rotation"}),
            )?;
        }
        if g != c.generation + 1 {
            emit(
                out,
                &json!({"type":"history_missed","cursor":c.value(),"next_generation":g}),
            )?;
        }
        c.slot = next;
        c.generation = g;
        c.offset = 0;
        c.head = fingerprint(&v);
        return Ok(true);
    }
    Ok(false)
}
fn run() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let mut dir = None;
    let mut session = None;
    let mut resume = None;
    let mut history_only = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--log-dir" => dir = args.next().map(PathBuf::from),
            "--session" => session = args.next(),
            "--cursor" => resume = args.next(),
            "--history" => history_only = true,
            _ => return Err(invalid("expected --log-dir and --session or --cursor")),
        }
    }
    let dir = dir
        .ok_or_else(|| invalid("missing log directory"))?
        .canonicalize()?;
    if !dir.is_dir() {
        return Err(invalid("log directory unavailable"));
    }
    if history_only {
        if resume.is_some() {
            return Err(invalid("history does not use a live cursor"));
        }
        let session = session.ok_or_else(|| invalid("missing session"))?;
        let checked = Cursor::from_value(
            &json!({"session_id":session,"generation":0,"slot":0,"offset":0,"seq":0,"head":"0000000000000000"}),
        )?;
        let stdout = io::stdout();
        return history(&dir, &checked.session, &mut BufWriter::new(stdout.lock()));
    }
    let mut cursor = if let Some(raw) = resume {
        if session.is_some() {
            return Err(invalid("choose session or cursor"));
        }
        Cursor::from_value(&serde_json::from_str::<Value>(&raw)?)?
    } else {
        let session = session.ok_or_else(|| invalid("missing session"))?;
        let check = Cursor::from_value(
            &json!({"session_id":session,"generation":0,"slot":0,"offset":0,"seq":0,"head":"0000000000000000"}),
        )?;
        let stdout = io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        let c = discover(&dir, &check.session, 0)?
            .ok_or_else(|| invalid("session not present in retained log files"))?;
        if c.generation > 0 {
            emit(
                &mut out,
                &json!({"type":"history_missed","reason":"session_start_unavailable","next_generation":c.generation}),
            )?;
            out.flush()?;
        }
        c
    };
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut stale_reported = false;
    loop {
        let changed = poll(&dir, &mut cursor, &mut out, &mut stale_reported)?;
        out.flush()?;
        if !changed {
            thread::sleep(Duration::from_millis(250));
        }
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("Client Logs follower: {e}");
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    struct Temp(PathBuf);
    #[test]
    fn history_reads_archives_and_active_records_in_sequence() -> io::Result<()> {
        let tmp = Temp::new();
        fs::create_dir(tmp.0.join("history"))?;
        fs::write(tmp.0.join("history/clientlogs-archive-later-4-slot-0.ndjson"),
            b"{\"session_id\":\"other\",\"seq\":99}\n{\"session_id\":\"pilot\",\"type\":\"record\",\"seq\":1}\n")?;
        fs::write(tmp.0.join("clientlogs-0.ndjson"),
            b"{\"session_id\":\"pilot\",\"type\":\"record\",\"seq\":2}\n{\"session_id\":\"pilot\",\"type\":\"status\",\"state\":\"stopped\"}\n")?;
        let mut output = Vec::new();
        history(&tmp.0, "pilot", &mut output)?;
        let rows = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows[0]["entry"]["seq"], 1);
        assert_eq!(rows[1]["entry"]["seq"], 2);
        assert_eq!(rows.last().unwrap()["type"], "history_end");
        assert_eq!(rows.last().unwrap()["terminal_seen"], true);
        assert_eq!(rows.last().unwrap()["no_sequence_gaps"], true);
        Ok(())
    }
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let p = env::temp_dir().join(format!(
                "crucysian-follow-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn write(dir: &Path, slot: usize, text: &str) {
        fs::write(path(dir, slot), text).unwrap();
    }
    fn append(dir: &Path, slot: usize, text: &str) {
        OpenOptions::new()
            .append(true)
            .open(path(dir, slot))
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }
    fn values(bytes: &[u8]) -> Vec<Value> {
        bytes
            .split(|b| *b == b'\n')
            .filter(|b| !b.is_empty())
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect()
    }
    #[test]
    fn resumes_session_and_waits_for_complete_line() {
        let t = Temp::new();
        write(
            &t.0,
            0,
            "{\"type\":\"record\",\"session_id\":\"old\",\"seq\":9}\n{\"type\":\"status\",\"state\":\"ready\",\"session_id\":\"new\"}\n{\"type\":\"record\",\"session_id\":\"new\",\"seq\":1}\n",
        );
        let mut c = discover(&t.0, "new", 0).unwrap().unwrap();
        let mut out = Vec::new();
        let mut stale = false;
        assert!(poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert_eq!(c.seq, 1);
        let saved = Cursor::from_value(&c.value()).unwrap();
        assert_eq!(saved.offset, c.offset);
        append(
            &t.0,
            0,
            "{\"type\":\"record\",\"session_id\":\"new\",\"seq\":2}",
        );
        assert!(!poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert_eq!(c.seq, 1);
        append(&t.0, 0, "\n");
        assert!(poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert_eq!(c.seq, 2);
        let records = values(&out);
        assert_eq!(
            records
                .iter()
                .filter(|v| v["entry"]["type"] == "record")
                .count(),
            2
        );
    }
    #[test]
    fn rotation_switches_generation_and_reports_gaps() {
        let t = Temp::new();
        write(
            &t.0,
            0,
            "{\"type\":\"status\",\"state\":\"ready\",\"session_id\":\"s\"}\n{\"type\":\"record\",\"session_id\":\"s\",\"seq\":1}\n",
        );
        let mut c = discover(&t.0, "s", 0).unwrap().unwrap();
        let mut out = Vec::new();
        let mut stale = false;
        poll(&t.0, &mut c, &mut out, &mut stale).unwrap();
        write(
            &t.0,
            1,
            "{\"type\":\"status\",\"state\":\"rotated\",\"session_id\":\"s\",\"file_generation\":1}\n{\"type\":\"record\",\"session_id\":\"s\",\"seq\":3}\n",
        );
        assert!(poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert!(poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert_eq!((c.generation, c.slot, c.seq), (1, 1, 3));
        let missed = values(&out)
            .into_iter()
            .find(|v| v["type"] == "history_missed" && v["next_seq"] == 3)
            .unwrap();
        let mut resumed = Cursor::from_value(&missed["cursor"]).unwrap();
        let mut replay = Vec::new();
        poll(&t.0, &mut resumed, &mut replay, &mut false).unwrap();
        assert!(values(&replay).iter().any(|v| v["entry"]["seq"] == 3));
    }
    #[test]
    fn same_length_slot_reuse_is_not_silently_skipped() {
        let t = Temp::new();
        let old = "{\"type\":\"status\",\"state\":\"ready\",\"session_id\":\"s\"}\n{\"type\":\"record\",\"session_id\":\"s\",\"seq\":1}\n";
        write(&t.0, 0, old);
        let mut c = discover(&t.0, "s", 0).unwrap().unwrap();
        let mut out = Vec::new();
        let mut stale = false;
        poll(&t.0, &mut c, &mut out, &mut stale).unwrap();
        let new = "{\"type\":\"status\",\"state\":\"rotated\",\"session_id\":\"s\",\"file_generation\":4}\n";
        let padding = " ".repeat(old.len() - new.len() - 1);
        write(&t.0, 0, &format!("{new}{padding}\n"));
        assert_eq!(fs::metadata(path(&t.0, 0)).unwrap().len(), old.len() as u64);
        assert!(poll(&t.0, &mut c, &mut out, &mut stale).unwrap());
        assert_eq!(c.generation, 4);
        assert!(values(&out).iter().any(|v| v["type"] == "history_missed"));
    }
}
