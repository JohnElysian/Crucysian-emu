//! Which program on this PC owns a loopback connection. The real EVE connects straight
//! to the server (or to its link); a tunnel bringing strangers in is another program.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

/// bin/ExeFile.exe of the stock build 360229 client.
const EVE_SHA256: &str = "585b87f3e4556ff1a23164b4898414868ad1c213768e431c5722b80e412c6f66";
const EVE_BYTES: u64 = 564_040;

/// The program at the other end (`peer`) of a loopback connection accepted on `local`.
pub fn peer_program(local: SocketAddr, peer: SocketAddr) -> Result<PathBuf> {
    let (SocketAddr::V4(local), SocketAddr::V4(peer)) = (local, peer) else {
        bail!("not an IPv4 connection")
    };
    ensure!(
        local.ip().is_loopback() && peer.ip().is_loopback(),
        "not a connection inside this PC"
    );
    let owner = windows::connection_owner(peer, local)?
        .context("the connecting program has already gone")?;
    windows::program(owner).context("the connecting program could not be read")
}

/// The program that has `port` on this PC, and its process id.
pub fn listening_program(port: u16) -> Option<(u32, Option<PathBuf>)> {
    let owner = windows::port_owner(port).ok().flatten()?;
    Some((owner, windows::program(owner)))
}

/// This file is the stock EVE client program, byte for byte.
pub fn is_eve(program: &Path) -> bool {
    type Seen = HashMap<PathBuf, (SystemTime, bool)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let Ok(about) = fs::metadata(program) else {
        return false;
    };
    let Ok(changed) = about.modified() else {
        return false;
    };
    if about.len() != EVE_BYTES {
        return false;
    }
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    if let Some((at, eve)) = seen.get(program)
        && *at == changed
    {
        return *eve;
    }
    let mut bytes = Vec::new();
    let eve = fs::File::open(program)
        .and_then(|file| file.take(EVE_BYTES + 1).read_to_end(&mut bytes))
        .is_ok()
        && base16ct::lower::encode_string(&Sha256::digest(&bytes)) == EVE_SHA256;
    seen.insert(program.to_owned(), (changed, eve));
    eve
}

/// The programs running now that this user may look at.
pub fn running_programs() -> Vec<PathBuf> {
    windows::processes()
        .into_iter()
        .filter_map(windows::program)
        .collect()
}

#[allow(unsafe_code)]
mod windows {
    use super::*;
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_CLASS,
            TCP_TABLE_OWNER_PID_CONNECTIONS, TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::AF_INET,
        System::{
            ProcessStatus::K32EnumProcesses,
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
    };

    pub(super) fn connection_owner(from: SocketAddrV4, to: SocketAddrV4) -> Result<Option<u32>> {
        owner(TCP_TABLE_OWNER_PID_CONNECTIONS, |row| {
            address(row.dwLocalAddr, row.dwLocalPort) == from
                && address(row.dwRemoteAddr, row.dwRemotePort) == to
        })
    }
    pub(super) fn port_owner(port: u16) -> Result<Option<u32>> {
        owner(TCP_TABLE_OWNER_PID_LISTENER, |row| {
            address(row.dwLocalAddr, row.dwLocalPort).port() == port
        })
    }
    fn address(ip: u32, port: u32) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::from(u32::from_be(ip)), u16::from_be(port as u16))
    }
    fn owner(
        table: TCP_TABLE_CLASS,
        wanted: impl Fn(&MIB_TCPROW_OWNER_PID) -> bool,
    ) -> Result<Option<u32>> {
        let mut size: u32 = 64 * 1024;
        let mut buffer: Vec<u64> = Vec::new();
        let mut status = ERROR_INSUFFICIENT_BUFFER;
        for _ in 0..8 {
            // Connections may open between the size and the read.
            size += 4096;
            buffer.resize(size as usize / 8 + 1, 0);
            // SAFETY: `size` bytes are writable at `buffer`.
            status = unsafe {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    u32::from(AF_INET),
                    table,
                    0,
                )
            };
            if status != ERROR_INSUFFICIENT_BUFFER {
                break;
            }
        }
        ensure!(
            status == ERROR_SUCCESS,
            "Windows could not list its connections ({status})"
        );
        // SAFETY: Windows filled `buffer` with a table of `dwNumEntries` rows.
        let rows: &[MIB_TCPROW_OWNER_PID] = unsafe {
            let table = buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
            std::slice::from_raw_parts(
                (&raw const (*table).table).cast(),
                (*table).dwNumEntries as usize,
            )
        };
        Ok(rows
            .iter()
            .find(|row| wanted(row))
            .map(|row| row.dwOwningPid)
            .filter(|pid| *pid != 0))
    }

    pub(super) fn program(pid: u32) -> Option<PathBuf> {
        // SAFETY: the handle is closed here, and Windows writes at most `length` units.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let mut name = vec![0u16; 32 * 1024];
            let mut length = name.len() as u32;
            let read = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                name.as_mut_ptr(),
                &mut length,
            );
            CloseHandle(process);
            (read != 0).then(|| OsString::from_wide(&name[..length as usize]).into())
        }
    }

    pub(super) fn processes() -> Vec<u32> {
        let mut ids = vec![0u32; 16 * 1024];
        let mut needed = 0;
        let bytes = (ids.len() * 4) as u32;
        // SAFETY: `bytes` bytes are writable at `ids`.
        if unsafe { K32EnumProcesses(ids.as_mut_ptr(), bytes, &mut needed) } == 0 {
            return Vec::new();
        }
        ids.truncate(needed as usize / 4);
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connections_program_is_found_and_is_not_eve() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let local = listener.local_addr()?;
        let client = std::net::TcpStream::connect(local)?;
        let (_server, peer) = listener.accept()?;
        assert_eq!(client.local_addr()?, peer);
        let program = peer_program(local, peer)?;
        assert_eq!(
            program.canonicalize()?,
            std::env::current_exe()?.canonicalize()?
        );
        assert!(!is_eve(&program));
        assert!(running_programs().contains(&program));
        assert_eq!(
            listening_program(local.port()),
            Some((std::process::id(), Some(program)))
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the locally installed client (CRUCYSIAN_TEST_CLIENT)"]
    fn the_installed_client_is_eve() {
        let client = PathBuf::from(std::env::var_os("CRUCYSIAN_TEST_CLIENT").unwrap());
        assert!(is_eve(&client.join("bin/ExeFile.exe")));
        assert!(!is_eve(&client.join("eve.exe")));
    }
}
