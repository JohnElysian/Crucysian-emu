//! Embeds the generated Client Logs icon as the executables' Windows icon.
//! A binary .res is written directly (no resource script or preprocessor),
//! then converted to a COFF object by windres. Without windres the build
//! still succeeds and the window icon is set at runtime instead.
#[allow(dead_code)]
#[path = "src/icon.rs"]
mod icon;

use std::{env, fs, path::PathBuf, process::Command};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANGUAGE_EN_US: u16 = 0x0409;
const ICON_FLAGS: u16 = 0x1010;
const GROUP_FLAGS: u16 = 0x1030;

fn header(out: &mut Vec<u8>, data_size: u32, kind: u16, name: u16, flags: u16) {
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&LANGUAGE_EN_US.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

fn pad(out: &mut Vec<u8>) {
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico = icon::ico_bytes();
    fs::write(out_dir.join("ClientLogs.ico"), &ico).expect("write icon");

    // Re-read the directory we just wrote so .ico and .res always agree.
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut res = Vec::new();
    header(&mut res, 0, 0, 0, 0);
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for index in 0..count {
        let entry = &ico[6 + index * 16..6 + (index + 1) * 16];
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap());
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        let id = index as u16 + 1;
        header(&mut res, size, RT_ICON, id, ICON_FLAGS);
        res.extend_from_slice(&ico[offset..offset + size as usize]);
        pad(&mut res);
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    header(&mut res, group.len() as u32, RT_GROUP_ICON, 1, GROUP_FLAGS);
    res.extend_from_slice(&group);
    pad(&mut res);
    fs::write(out_dir.join("ClientLogs.res"), &res).expect("write res");

    let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = Command::new(windres)
        .current_dir(&out_dir)
        .args(["--input-format=res", "--output-format=coff", "-i", "ClientLogs.res", "-o", "ClientLogs.res.o"])
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", out_dir.join("ClientLogs.res.o").display());
        }
        _ => println!("cargo:warning=windres unavailable; the exe keeps the default file icon (window icon is still set at runtime)"),
    }
}
