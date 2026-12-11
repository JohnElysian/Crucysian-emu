#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

fn main() {
    crucysian_client_logs::run_cli(false);
}
