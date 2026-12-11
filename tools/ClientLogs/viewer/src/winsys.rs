//! Small Windows helpers. Each does one job; no system settings are changed.
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::c_void,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, LocalFree, WAIT_OBJECT_0},
    Graphics::Dwm::DwmSetWindowAttribute,
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
            WaitForSingleObject,
        },
        Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION},
    },
    UI::{
        Controls::Dialogs::{GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW},
        WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW},
    },
};

pub const ERROR_PIPE_BUSY: i32 = 231;
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWA_TEXT_COLOR: u32 = 36;

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// The Emulator folder that owns Client Logs (the logger's `$root`), found from
/// this executable: the nearest folder above it that holds a listener.
pub fn find_emulator_root() -> Option<PathBuf> {
    use crate::feed::{LISTENER_BUILT, LISTENER_READY};
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|dir| dir.join(LISTENER_BUILT).is_file() || dir.join(LISTENER_READY).is_file())
        .map(Path::to_path_buf)
}

/// The listener this viewer runs under `root`: the ready-made one when this viewer
/// is ready-made too (it sits beside it in bin), otherwise the one built from source.
/// A viewer and listener therefore always come from the same build.
pub fn listener_in(root: &Path) -> PathBuf {
    let ready = root.join(crate::feed::LISTENER_READY);
    let viewer_ready = std::env::current_exe().ok().is_some_and(|exe| exe.parent() == ready.parent());
    if viewer_ready && ready.is_file() { ready } else { root.join(crate::feed::LISTENER_BUILT) }
}

pub fn current_user_sid() -> Option<String> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        let mut buffer = vec![0u8; needed as usize];
        let ok = GetTokenInformation(token, TokenUser, buffer.as_mut_ptr() as *mut c_void, needed, &mut needed);
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut text: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return None;
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text as *mut c_void);
        Some(sid)
    }
}

/// The logger's inspection pipe: SHA-256 of `SID|root` (lower case), exactly
/// as Viewer.ps1 names it. Never probe it (even `exists()` connects to the
/// logger's single instance and stalls it); the request itself reports
/// whether it is there, busy, or absent.
pub fn feed_pipe_name(root: &Path) -> Option<String> {
    Some(format!("{}{}", crate::feed::FEED_PIPE_PREFIX, identity_suffix(root)?))
}

/// The per-user, per-install suffix the original viewer uses for its pipe,
/// single-instance mutex and wake events.
pub fn identity_suffix(root: &Path) -> Option<String> {
    let identity = format!("{}|{}", current_user_sid()?, root.display().to_string().to_lowercase());
    let digest = Sha256::digest(identity.as_bytes());
    Some(digest.iter().map(|b| format!("{b:02X}")).collect())
}

/// Minutes to add to UTC for local display (current DST rule).
pub fn local_offset_minutes() -> i32 {
    unsafe {
        let mut info: TIME_ZONE_INFORMATION = std::mem::zeroed();
        let id = GetTimeZoneInformation(&mut info);
        let bias = info.Bias + if id == TIME_ZONE_ID_DAYLIGHT { info.DaylightBias } else { info.StandardBias };
        -bias
    }
}

/// Windows "Show animations in Windows" (reduced motion when off).
pub fn system_animations_enabled() -> bool {
    let mut enabled: i32 = 1;
    unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut enabled as *mut i32 as *mut c_void, 0);
    }
    enabled != 0
}

/// Colours the native caption to match the app (Windows 11; ignored elsewhere).
pub fn style_caption(hwnd: isize, caption_rgb: [u8; 3], text_rgb: [u8; 3], border_rgb: [u8; 3]) {
    let colorref = |c: [u8; 3]| u32::from(c[0]) | (u32::from(c[1]) << 8) | (u32::from(c[2]) << 16);
    let hwnd = hwnd as *mut c_void;
    unsafe {
        let dark: i32 = 1;
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const i32 as *const c_void, 4);
        for (attr, value) in [
            (DWMWA_CAPTION_COLOR, colorref(caption_rgb)),
            (DWMWA_TEXT_COLOR, colorref(text_rgb)),
            (DWMWA_BORDER_COLOR, colorref(border_rgb)),
        ] {
            DwmSetWindowAttribute(hwnd, attr, &value as *const u32 as *const c_void, 4);
        }
    }
}

/// Native Save dialog; runs modal to `owner`. Call off the render thread.
pub fn save_file_dialog(owner: Option<isize>, default_name: &str) -> Option<PathBuf> {
    let filter: Vec<u16> = "Log files (*.ndjson)\0*.ndjson\0\0".encode_utf16().collect();
    let title = wide("Export all logs");
    let extension = wide("ndjson");
    let mut file = [0u16; 1024];
    for (slot, unit) in file.iter_mut().zip(default_name.encode_utf16()) {
        *slot = unit;
    }
    unsafe {
        let mut dialog: OPENFILENAMEW = std::mem::zeroed();
        dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        dialog.hwndOwner = owner.map_or(ptr::null_mut(), |h| h as *mut c_void);
        dialog.lpstrFilter = filter.as_ptr();
        dialog.lpstrFile = file.as_mut_ptr();
        dialog.nMaxFile = file.len() as u32;
        dialog.lpstrTitle = title.as_ptr();
        dialog.lpstrDefExt = extension.as_ptr();
        dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
        if GetSaveFileNameW(&mut dialog) == 0 {
            return None;
        }
    }
    let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file[..len])))
}

/// Opens the normal Client Logs (its own launcher decides single-instance).
pub fn open_client_logs(root: &Path) -> bool {
    let launcher = root.join("Client Logs.bat");
    launcher.is_file()
        && std::process::Command::new("cmd")
            .args(["/c", "start", "\"\"", "/min"])
            .arg(&launcher)
            .current_dir(root)
            .spawn()
            .is_ok()
}

/// A client process seen in the feed: executable identity and liveness.
#[derive(Clone)]
pub struct ClientIdentity {
    pub image: Option<String>,
    pub alive: bool,
}

impl ClientIdentity {
    pub fn file_name(&self) -> Option<&str> {
        self.image.as_deref().and_then(|p| p.rsplit(['\\', '/']).next())
    }
    /// Up to two parent folders, enough to tell installs apart.
    pub fn folder_hint(&self) -> Option<String> {
        let path = self.image.as_deref()?;
        let parts: Vec<&str> = path.split(['\\', '/']).collect();
        (parts.len() >= 3).then(|| format!("{}\\{}", parts[parts.len() - 3], parts[parts.len() - 2]))
    }
}

struct Watched {
    handle: HANDLE,
    identity: ClientIdentity,
}

/// Holds a SYNCHRONIZE handle per client PID so a reused PID cannot be
/// mistaken for the original process.
#[derive(Default)]
pub struct ClientWatch {
    clients: HashMap<u32, Watched>,
}

// Process handles are plain kernel handles, owned and closed here.
unsafe impl Send for ClientWatch {}

impl ClientWatch {
    pub fn identity(&mut self, pid: u32) -> &ClientIdentity {
        self.clients.entry(pid).or_insert_with(|| unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
            let mut image = None;
            if !handle.is_null() {
                let mut buffer = [0u16; 1024];
                let mut len = buffer.len() as u32;
                if QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len) != 0 {
                    image = Some(String::from_utf16_lossy(&buffer[..len as usize]));
                }
            }
            let alive = !handle.is_null() && WaitForSingleObject(handle, 0) != WAIT_OBJECT_0;
            Watched { handle, identity: ClientIdentity { image, alive } }
        });
        &self.clients[&pid].identity
    }

    /// Re-checks liveness of every watched client (cheap, no blocking).
    pub fn refresh(&mut self) {
        for watched in self.clients.values_mut() {
            if watched.identity.alive {
                watched.identity.alive =
                    !watched.handle.is_null() && unsafe { WaitForSingleObject(watched.handle, 0) } != WAIT_OBJECT_0;
            }
        }
    }

    pub fn alive_count(&self) -> usize {
        self.clients.values().filter(|w| w.identity.alive).count()
    }

    pub fn is_alive(&self, pid: u32) -> bool {
        self.clients.get(&pid).is_some_and(|watched| watched.identity.alive)
    }

    pub fn clear(&mut self) {
        for watched in self.clients.values() {
            if !watched.handle.is_null() {
                unsafe { CloseHandle(watched.handle) };
            }
        }
        self.clients.clear();
    }
}

impl Drop for ClientWatch {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::windows::process::CommandExt, process::{Child, Command, Stdio}};

    struct TestClient(Child);

    impl Drop for TestClient {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn exited_process_leaves_the_live_set_but_keeps_its_identity() {
        let mut client = TestClient(Command::new("cmd.exe")
            .args(["/D", "/C", "set /p client_logs_test_wait="])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .creation_flags(0x0800_0000).spawn().unwrap());
        let pid = client.0.id();
        let mut watch = ClientWatch::default();
        let image = watch.identity(pid).image.clone();
        let current_pid = std::process::id();
        watch.identity(current_pid);
        assert!(watch.is_alive(pid));
        assert_eq!(watch.alive_count(), 2);
        client.0.kill().unwrap();
        client.0.wait().unwrap();
        watch.refresh();
        assert!(!watch.is_alive(pid));
        assert!(watch.is_alive(current_pid));
        assert_eq!(watch.alive_count(), 1);
        assert_eq!(watch.identity(pid).image, image);
    }
}
