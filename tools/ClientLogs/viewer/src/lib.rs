//! Crucysian Client Logs viewer: live feed, event store, the two views
//! (Monolith and Event Horizon) over one shared core, Windows integration,
//! fonts, painting helpers and the app icon.
pub mod app;
pub mod feed;
pub mod fonts;
pub mod horizon;
pub mod icon;
pub mod inspect;
pub mod kit;
pub mod monolith;
pub mod paint;
pub mod raw;
pub mod session;
pub mod shell;
pub mod sky;
pub mod store;
pub mod winsys;

/// Product wording shared by every presentation (no client-era branding:
/// the logger accepts every EVE client's LogLite and LogServer feed).
pub const PRODUCT: &str = "Client Logs";
pub const BRAND: &str = "CRUCYSIAN";

/// Bounded crash diagnostics, like the original viewer's: a panic writes
/// one small report to `_local/client-logs` (never any client records).
pub fn install_crash_report(app: &'static str) {
    const MAX_REPORT: usize = 16 * 1024;
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(root) = winsys::find_emulator_root() {
            let dir = root.join("_local").join("client-logs");
            let _ = std::fs::create_dir_all(&dir);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let mut text = format!("{app} stopped: {info}\n\n{}", std::backtrace::Backtrace::force_capture());
            text.truncate(paint::limit(&text, MAX_REPORT).len());
            let _ = std::fs::write(dir.join(format!("redesign-{app}-panic-{stamp}.txt")), text);
        }
        previous(info);
    }));
}

/// The window/taskbar icon, drawn at runtime from the same source as the .ico.
pub fn window_icon() -> eframe::egui::IconData {
    eframe::egui::IconData {
        rgba: icon::render_rgba(icon::WINDOW_ICON_SIZE),
        width: icon::WINDOW_ICON_SIZE,
        height: icon::WINDOW_ICON_SIZE,
    }
}

/// The native HWND behind an eframe window, for caption colours and dialogs.
pub fn window_hwnd(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}
