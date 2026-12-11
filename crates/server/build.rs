//! Marks a developer's own copy, where the login benchmarks may reach the game port
//! (src/game_port.rs). It is the one that holds the universe builder's source, as in
//! scripts/program.bat; the programs given to players are built without it.
use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(developer_copy)");
    // Watched only where it exists: cargo rebuilds every time for a missing file.
    println!("cargo::rerun-if-changed=build.rs");
    let marker = "../builder/Cargo.toml";
    if Path::new(marker).is_file() {
        println!("cargo::rerun-if-changed={marker}");
        println!("cargo::rustc-cfg=developer_copy");
    }
}
