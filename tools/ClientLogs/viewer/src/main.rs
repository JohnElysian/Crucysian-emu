#![windows_subsystem = "windows"]
//! Crucysian Client Logs: the native live viewer for every EVE client's
//! LogServer and LogLite output on this PC.
use logui::{PRODUCT, app::ClientLogsApp, shell, winsys};

fn main() -> eframe::Result {
    logui::install_crash_report("viewer");
    let instance = match winsys::find_emulator_root() {
        Some(root) => match shell::claim(&root) {
            Some(claimed) => Some(claimed),
            // Another Client Logs is open: it was asked to come forward.
            None => return Ok(()),
        },
        None => None,
    };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(PRODUCT)
            .with_app_id("Crucysian.ClientLogs")
            .with_inner_size([1480.0, 940.0])
            .with_min_inner_size([1180.0, 760.0])
            .with_icon(logui::window_icon()),
        centered: true,
        ..Default::default()
    };
    eframe::run_native("Crucysian Client Logs", options, Box::new(move |cc| Ok(Box::new(ClientLogsApp::new(cc, instance)))))
}
