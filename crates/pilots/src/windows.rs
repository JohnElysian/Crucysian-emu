//! Windows user protection and machine counters. No credentials on the command line.
#![allow(unsafe_code)]
use anyhow::{Context, Result, ensure};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{FILETIME, LocalFree},
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPT_STRING_BASE64, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        CryptStringToBinaryW, CryptUnprotectData,
    },
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use zeroize::{Zeroize, Zeroizing};

pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = crypt(data, true, 0)?;
    Ok(std::mem::take(&mut *out))
}
pub fn unprotect(data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    crypt(data, false, 0)
}

fn crypt(data: &[u8], protect: bool, scope: u32) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        !data.is_empty() && data.len() <= 512 * 1024,
        "Invalid protected data size"
    );
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input lives for the duration of this synchronous read-only call.
    // DPAPI allocates the result with LocalAlloc. No interactive prompt.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN | scope,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    ensure!(
        ok != 0 && !output.pbData.is_null(),
        "Use the Windows account that configured Player Bots"
    );
    // SAFETY: on success DPAPI owns a writable allocation of cbData bytes until LocalFree.
    unsafe {
        let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let value = Zeroizing::new(buffer.to_vec());
        buffer.zeroize();
        LocalFree(output.pbData.cast());
        Ok(value)
    }
}

mod activity;
/// Some dedicated hosts have no interactive profile. Device encryption is
/// available only by explicit enrolment and only for a newly generated seed.
/// The private file ACL and embedded SID restrict its use to that Windows user.
/// API keys never use this path.
mod headless;
mod volume;
pub(crate) use activity::VolumeActivity;
pub(crate) use headless::owner_pipe;
pub use headless::{enrol, open_seed};

pub fn decode_envelope(encoded: &str) -> Result<Vec<u8>> {
    ensure!(
        (16..=8192).contains(&encoded.len())
            && encoded.is_ascii()
            && encoded
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c)),
        "Invalid protected key"
    );
    let input = encoded.encode_utf16().collect::<Vec<_>>();
    let mut n = input.len() as u32;
    let mut bytes = vec![0; input.len()];
    // SAFETY: the input has the explicit number of UTF-16 units, the destination
    // has n bytes and both live until the synchronous decode returns.
    let ok = unsafe {
        CryptStringToBinaryW(
            input.as_ptr(),
            input.len() as u32,
            CRYPT_STRING_BASE64,
            bytes.as_mut_ptr(),
            &mut n,
            null_mut(),
            null_mut(),
        )
    };
    ensure!(ok != 0, "Invalid protected key");
    bytes.truncate(n as usize);
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct Resident {
    pub pilots_mib: u64,
    pub server_mib: u64,
}

/// Only count resident, private pages. The working sets overlap, and
/// committed bytes may already be paged out. A host with an older OS
/// simply uses its current free memory when reopening Setup.
pub(crate) fn live_memory_mib(server: u32) -> Option<Resident> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2},
            Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    fn resident(handle: HANDLE) -> Option<u64> {
        let mut info = PROCESS_MEMORY_COUNTERS_EX2 {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
            ..Default::default()
        };
        let cb = info.cb;
        // SAFETY: The caller retains the handle for the entire call. EX2
        // starts with the required counters. Its size matches the buffer.
        let ok = unsafe { K32GetProcessMemoryInfo(handle, (&raw mut info).cast(), cb) };
        (ok != 0
            && info.PrivateWorkingSetSize > 0
            && info.PrivateWorkingSetSize <= info.WorkingSetSize)
            .then_some(info.PrivateWorkingSetSize as u64)
    }
    // SAFETY: Only the verified local server and this process are sampled.
    // The pseudo handle is borrowed and the query handle is closed once.
    let own = resident(unsafe { GetCurrentProcess() })?;
    if server == std::process::id() {
        return Some(Resident {
            pilots_mib: own >> 20,
            server_mib: 0,
        });
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server) };
    if handle.is_null() {
        return None;
    }
    let game = resident(handle);
    // SAFETY: We still own this handle and won't query it after this point.
    unsafe { CloseHandle(handle) };
    Some(Resident {
        pilots_mib: own >> 20,
        server_mib: game? >> 20,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct Host {
    pub threads: usize,
    pub seek_penalty: Option<bool>,
    pub ram_mib: u64,
    pub available_mib: u64,
    total: u64,
    idle: u64,
}
impl Host {
    pub fn now() -> Result<Self> {
        let mut m = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: all pointers refer to valid caller-owned structures and sizes.
        unsafe {
            ensure!(
                GlobalMemoryStatusEx(&mut m) != 0
                    && GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0,
                "Windows could not report system load"
            );
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        Ok(Self {
            threads: std::thread::available_parallelism()
                .context("processor count")?
                .get(),
            seek_penalty: volume::seek_penalty(),
            ram_mib: m.ullTotalPhys >> 20,
            available_mib: m.ullAvailPhys >> 20,
            total: ticks(kernel) + ticks(user),
            idle: ticks(idle),
        })
    }
    pub fn busy_since(self, then: Self) -> Option<u8> {
        let total = self.total.checked_sub(then.total)?;
        if total == 0 {
            return None;
        }
        let busy = total.saturating_sub(self.idle.checked_sub(then.idle)?);
        Some(((busy * 100 + total / 2) / total).min(100) as u8)
    }
    pub fn label(&self) -> String {
        format!(
            "{} logical processors · {:.1} GB RAM · {:.1} GB available{}",
            self.threads,
            self.ram_mib as f64 / 1024.,
            self.available_mib as f64 / 1024.,
            if self.seek_penalty == Some(true) {
                " · HDD pacing"
            } else {
                ""
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "needs Windows private working set counters"]
    fn reads_own_resident_pages_without_counting_the_process_twice() {
        let size = live_memory_mib(std::process::id()).expect("Windows EX2 working set");
        assert!(size.pilots_mib <= Host::now().unwrap().ram_mib);
        assert_eq!(size.server_mib, 0);
        assert!(live_memory_mib(0).is_none());
    }

    #[test]
    fn protected_data_round_trip_and_wrong_input() -> Result<()> {
        let clear = b"only a non-secret test marker";
        let cipher = protect(clear)?;
        assert_ne!(cipher, clear);
        assert_eq!(&**unprotect(&cipher)?, clear);
        assert!(unprotect(b"not a DPAPI envelope").is_err());
        assert!(decode_envelope("not-base64").is_err());
        Ok(())
    }
}
