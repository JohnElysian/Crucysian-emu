//! Windows shell integration: one Client Logs per user and install (the
//! original viewer's mutex and wake-event names, so developer launches still
//! coordinate with it) and the notification-area icon used while hidden.
use eframe::egui;
use std::{
    ffi::c_void,
    path::Path,
    ptr,
    sync::{Mutex, OnceLock, mpsc},
    thread,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
    UI::{
        Shell::{NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW},
        WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos,
            GetMessageW, GetSystemMetrics, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_STRING, MSG,
            PostMessageW, RegisterClassW, SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON,
            TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
        },
    },
};

const TRAY_CALLBACK: u32 = WM_APP + 1;
const TRAY_SHOW: u32 = WM_APP + 2;
const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;
const ICON_RESOURCE: u16 = 1;
const TIP: &str = "Crucysian Client Logs";

/// What the shell asks the window to do.
pub enum ShellEvent {
    Restore,
    Quit,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_into(target: &mut [u16], text: &str) {
    let room = target.len() - 1;
    for (slot, unit) in target.iter_mut().zip(text.encode_utf16().take(room)) {
        *slot = unit;
    }
}

/// Held for the process lifetime; owning it means this is the instance.
pub struct Instance {
    _mutex: usize,
}

/// Claims the single instance. If another Client Logs already runs, asks
/// it to come forward and returns `None`.
pub fn claim(root: &Path) -> Option<(Instance, [usize; 2])> {
    let suffix = crate::winsys::identity_suffix(root)?;
    let wake = wide(&format!("Local\\CrucysianLogsWake-{suffix}"));
    let attach = wide(&format!("Local\\CrucysianLogsAttach-{suffix}"));
    let name = wide(&format!("Local\\CrucysianLogs-{suffix}"));
    unsafe {
        let wake = CreateEventW(ptr::null(), 0, 0, wake.as_ptr());
        let attach = CreateEventW(ptr::null(), 0, 0, attach.as_ptr());
        let mutex = CreateMutexW(ptr::null(), 1, name.as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            if !wake.is_null() {
                SetEvent(wake);
            }
            return None;
        }
        Some((Instance { _mutex: mutex as usize }, [wake as usize, attach as usize]))
    }
}

/// Wakes the window when another launch (or a developer attach) asks.
pub fn watch_requests(events: [usize; 2], ctx: egui::Context, tx: mpsc::Sender<ShellEvent>) {
    if events.iter().any(|&e| e == 0) {
        return;
    }
    thread::spawn(move || {
        let handles = [events[0] as HANDLE, events[1] as HANDLE];
        loop {
            let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if result > 1 {
                return;
            }
            if tx.send(ShellEvent::Restore).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    });
}

struct TrayShared {
    tx: Mutex<mpsc::Sender<ShellEvent>>,
    ctx: egui::Context,
    balloon: Mutex<Option<String>>,
}

static TRAY: OnceLock<TrayShared> = OnceLock::new();

/// Notification-area icon, shown only while the window is hidden.
pub struct Tray {
    hwnd: usize,
}

impl Tray {
    pub fn show(&self, balloon: &str) {
        if let Some(shared) = TRAY.get()
            && let Ok(mut slot) = shared.balloon.lock()
        {
            *slot = Some(balloon.to_owned());
        }
        unsafe { PostMessageW(self.hwnd as HWND, TRAY_SHOW, 0, 0) };
    }

    /// Removes the icon now (also safe while the process is exiting).
    pub fn hide(&self) {
        let data = icon_data(self.hwnd as HWND);
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.hide();
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = 1;
    data
}

unsafe extern "system" fn tray_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = TRAY.get() else { return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) } };
    let send = |event: ShellEvent| {
        if let Ok(tx) = shared.tx.lock() {
            let _ = tx.send(event);
        }
        shared.ctx.request_repaint();
    };
    match message {
        TRAY_SHOW => {
            let mut data = icon_data(hwnd);
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = TRAY_CALLBACK;
            data.hIcon = unsafe {
                let module = GetModuleHandleW(ptr::null());
                let icon = LoadImageW(
                    module,
                    ICON_RESOURCE as usize as *const u16,
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    LR_DEFAULTCOLOR,
                );
                if icon.is_null() { LoadIconW(ptr::null_mut(), IDI_APPLICATION) } else { icon as _ }
            };
            copy_into(&mut data.szTip, TIP);
            unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
            if let Some(text) = shared.balloon.lock().ok().and_then(|mut b| b.take()) {
                data.uFlags = NIF_INFO;
                copy_into(&mut data.szInfoTitle, "Client Logs");
                copy_into(&mut data.szInfo, &text);
                data.dwInfoFlags = NIIF_INFO;
                unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
            }
            0
        }
        TRAY_CALLBACK => {
            match (lparam & 0xFFFF) as u32 {
                WM_LBUTTONDBLCLK => send(ShellEvent::Restore),
                WM_RBUTTONUP | WM_CONTEXTMENU => unsafe {
                    let menu = CreatePopupMenu();
                    let open = wide("Open Client Logs");
                    let quit = wide("Quit Client Logs");
                    AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
                    AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
                    let mut point = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut point);
                    SetForegroundWindow(hwnd);
                    let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, point.x, point.y, 0, hwnd, ptr::null()) as usize;
                    DestroyMenu(menu);
                    PostMessageW(hwnd, WM_NULL, 0, 0);
                    match chosen {
                        MENU_OPEN => send(ShellEvent::Restore),
                        MENU_QUIT => send(ShellEvent::Quit),
                        _ => {}
                    }
                },
                _ => {}
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Starts the tray thread (its own hidden window and message loop).
pub fn spawn_tray(ctx: egui::Context, tx: mpsc::Sender<ShellEvent>) -> Option<Tray> {
    if TRAY.set(TrayShared { tx: Mutex::new(tx), ctx, balloon: Mutex::new(None) }).is_err() {
        return None;
    }
    let (ready_tx, ready_rx) = mpsc::channel::<usize>();
    thread::Builder::new()
        .name("client-logs-tray".into())
        .spawn(move || unsafe {
            let class = wide("CrucysianClientLogsTray");
            let module = GetModuleHandleW(ptr::null());
            let mut window_class: WNDCLASSW = std::mem::zeroed();
            window_class.lpfnWndProc = Some(tray_proc);
            window_class.hInstance = module;
            window_class.lpszClassName = class.as_ptr();
            RegisterClassW(&window_class);
            let title = wide(TIP);
            let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), 0, 0, 0, 0, 0, ptr::null_mut(), ptr::null_mut(), module, ptr::null::<c_void>());
            let _ = ready_tx.send(hwnd as usize);
            if hwnd.is_null() {
                return;
            }
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        })
        .ok()?;
    let hwnd = ready_rx.recv().ok()?;
    (hwnd != 0).then_some(Tray { hwnd })
}
