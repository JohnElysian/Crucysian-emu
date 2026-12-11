//! Live inspection pipe, served while this window owns the listener: the
//! same name, protocol and current-user-only access as the original viewer
//! (`ReadLive.ps1` and other windows read it). Records are RAM only and are
//! shared with the store by pointer, never copied or written to disk.
use crate::raw::{RawLog, SharedRaw};
use serde_json::json;
use std::{
    fs::File,
    io::{Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, RawHandle},
    ptr,
    sync::mpsc,
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::{
        IO::CancelIoEx,
        Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT},
    },
};

const MAX_LIMIT: usize = 1024;
const DEFAULT_LIMIT: usize = 256;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024 - 4096;
const MAX_REQUEST_BYTES: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const ERROR_PIPE_CONNECTED: u32 = 535;
const RECREATE_DELAY: Duration = Duration::from_millis(100);

/// Builds one inspection answer from the session's raw lines.
fn respond(raw: &mut RawLog, since: u64, limit: usize, oldest: bool) -> Vec<u8> {
    let floor = since.max(raw.cleared);
    let snapshot = raw.len();
    let mut start = raw.first_after(floor);
    let mut skipped = false;
    if since == 0 && !oldest && snapshot - start > limit {
        start = snapshot - limit;
        skipped = true;
    }
    let mut out = Vec::new();
    let head = json!({"v":1,"type":"feed_start","session_id":raw.session,"cleared_through":raw.cleared,"skipped_earlier":skipped});
    out.extend_from_slice(head.to_string().as_bytes());
    out.push(b'\n');
    let (mut next, mut written, mut bytes, mut index) = (floor, 0usize, 0usize, start);
    while index < snapshot && written < limit {
        let line = raw.line(index);
        if bytes + line.len() + 1 > MAX_RESPONSE_BYTES {
            break;
        }
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
        bytes += line.len() + 1;
        written += 1;
        next = raw.seq(index);
        index += 1;
    }
    let tail = json!({"v":1,"type":"feed_end","session_id":raw.session,"next_seq":next,"records":written,"more":index < snapshot});
    out.extend_from_slice(tail.to_string().as_bytes());
    out.push(b'\n');
    out
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_request(file: &mut File) -> Option<(u64, usize, bool)> {
    let mut buffer = Vec::with_capacity(256);
    let mut chunk = [0u8; 512];
    while !buffer.contains(&b'\n') {
        let n = file.read(&mut chunk).ok()?;
        if n == 0 || buffer.len() + n > MAX_REQUEST_BYTES {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    let end = buffer.iter().position(|&b| b == b'\n')?;
    let value: serde_json::Value = serde_json::from_slice(&buffer[..end]).ok()?;
    let since = match value.get("since") {
        None => 0,
        Some(v) => v.as_u64().or_else(|| v.as_str()?.parse().ok())?,
    };
    let limit = value.get("limit").and_then(serde_json::Value::as_u64).map_or(DEFAULT_LIMIT, |l| l as usize);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return None;
    }
    let oldest = value.get("oldest").and_then(serde_json::Value::as_bool).unwrap_or(false);
    Some((since, limit, oldest))
}

/// Starts serving `name`; false if another process already owns the pipe.
pub fn serve(name: &str, sid: &str, raw: SharedRaw) -> bool {
    let path = wide(&format!(r"\\.\pipe\{name}"));
    let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor, ptr::null_mut()) } == 0 {
        return false;
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let create = |first: bool| unsafe {
        CreateNamedPipeW(
            path.as_ptr(),
            PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            1024 * 1024,
            4096,
            0,
            &attributes,
        )
    };
    let first = create(true);
    if first == INVALID_HANDLE_VALUE {
        unsafe { LocalFree(descriptor) };
        return false;
    }
    let descriptor_addr = descriptor as usize;
    let attributes_copy = (attributes.nLength, descriptor_addr);
    let first_addr = first as usize;
    thread::Builder::new()
        .name("client-logs-inspection".into())
        .spawn(move || {
            let attributes = SECURITY_ATTRIBUTES {
                nLength: attributes_copy.0,
                lpSecurityDescriptor: attributes_copy.1 as PSECURITY_DESCRIPTOR,
                bInheritHandle: 0,
            };
            let mut next = Some(first_addr as HANDLE);
            loop {
                let pipe = match next.take() {
                    Some(handle) => handle,
                    None => unsafe {
                        CreateNamedPipeW(path.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1, 1024 * 1024, 4096, 0, &attributes)
                    },
                };
                if pipe == INVALID_HANDLE_VALUE {
                    thread::sleep(RECREATE_DELAY);
                    continue;
                }
                let connected = unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                let mut file = unsafe { File::from_raw_handle(pipe as RawHandle) };
                if connected {
                    let (done, finished) = mpsc::channel::<()>();
                    let handle = file.as_raw_handle() as usize;
                    let watchdog = thread::spawn(move || {
                        if finished.recv_timeout(REQUEST_TIMEOUT).is_err() {
                            unsafe { CancelIoEx(handle as HANDLE, ptr::null()) };
                        }
                    });
                    let request = read_request(&mut file);
                    let _ = done.send(());
                    let _ = watchdog.join();
                    if let Some((since, limit, oldest)) = request {
                        let response = raw.lock().map(|mut r| respond(&mut r, since, limit, oldest)).unwrap_or_default();
                        let _ = file.write_all(&response);
                        // Wait until the client has read everything, then
                        // close (as the original viewer does): the client
                        // sees a plain end of stream.
                        let _ = file.sync_all();
                    } else {
                        unsafe { DisconnectNamedPipe(file.as_raw_handle() as HANDLE) };
                    }
                }
                drop(file);
            }
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_page_by_sequence_and_respect_clear() {
        let mut raw = RawLog::default();
        raw.reset("s");
        for seq in 1..=5u64 {
            raw.push(seq, format!("{{\"seq\":{seq}}}"));
        }
        let text = String::from_utf8(respond(&mut raw, 0, 2, true)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[3].contains("\"next_seq\":2") && lines[3].contains("\"more\":true"));
        raw.cleared = 3;
        let text = String::from_utf8(respond(&mut raw, 1, 10, true)).unwrap();
        assert!(text.contains("{\"seq\":4}") && !text.contains("{\"seq\":2}"));
    }
}