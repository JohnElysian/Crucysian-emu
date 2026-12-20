use super::*;
use crate::settings;
use std::{
    fs::{self, File},
    io::Write,
    os::windows::io::FromRawHandle,
    path::Path,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        Cryptography::CRYPTPROTECT_LOCAL_MACHINE,
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
const MAGIC: &[u8] = b"CP-local-owner-1\0";

fn current_sid() -> Result<String> {
    // SAFETY: the query-only handle is closed on both outcomes. Native SID
    // storage fits the aligned buffer (TOKEN_USER and SECURITY_MAX_SID_SIZE).
    unsafe {
        let mut token = null_mut();
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0,
            "Cannot identify owner"
        );
        let mut info = [0usize; 128];
        let mut length = 0;
        let ok = GetTokenInformation(
            token,
            TokenUser,
            info.as_mut_ptr().cast(),
            size_of_val(&info) as u32,
            &mut length,
        );
        CloseHandle(token);
        ensure!(
            ok != 0 && length as usize >= size_of::<TOKEN_USER>(),
            "Cannot read Windows owner"
        );
        let sid = (*(info.as_ptr() as *const TOKEN_USER)).User.Sid;
        let mut out = null_mut();
        ensure!(
            ConvertSidToStringSidW(sid, &mut out) != 0,
            "No owner identity"
        );
        let mut n = 0;
        while *out.add(n) != 0 {
            n += 1;
        }
        let name = String::from_utf16(std::slice::from_raw_parts(out, n));
        LocalFree(out.cast());
        Ok(name?)
    }
}

pub fn open_seed(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    if let Some(sealed) = bytes.strip_prefix(MAGIC) {
        let clear = unprotect(sealed)?;
        let sid = current_sid()?;
        ensure!(
            clear.len() == 32 + sid.len() && clear[32..] == *sid.as_bytes(),
            "Only the enrolled Windows owner can run Player Bots"
        );
        Ok(Zeroizing::new(clear[..32].to_vec()))
    } else {
        unprotect(bytes)
    }
}
// An SSH host and the interactive desktop can use different logon sessions.
// Bind local management to the actual owner, independent of the default
// descriptor inherited by the host process. Never grant a group access.
fn with_owner_access<T>(
    sid: &str,
    create: impl FnOnce(&mut SECURITY_ATTRIBUTES) -> Result<T>,
) -> Result<T> {
    let descriptor: Vec<_> = format!("D:P(A;;FA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: The descriptor is terminated and stays allocated until the
    // synchronous creation call has returned, including on an OS error.
    unsafe {
        let mut d = null_mut();
        ensure!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                descriptor.as_ptr(),
                SDDL_REVISION_1,
                &mut d,
                null_mut()
            ) != 0,
            "Cannot protect the host file"
        );
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: d,
            bInheritHandle: 0,
        };
        let result = create(&mut attributes);
        LocalFree(d);
        result
    }
}
pub(crate) fn owner_pipe(
    path: &str,
    first: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    with_owner_access(&current_sid()?, |attributes| {
        let mut options = ServerOptions::new();
        options
            .reject_remote_clients(true)
            .first_pipe_instance(first);
        // SAFETY: the native attributes and their owner descriptor live
        // for the full synchronous CreateNamedPipeW call.
        unsafe {
            options
                .create_with_security_attributes_raw(path, std::ptr::from_mut(attributes).cast())
                .context("Could not open the local Player Bots owner channel")
        }
    })
}
fn private_file(path: &str, sid: &str) -> Result<File> {
    let path: Vec<_> = path.encode_utf16().chain([0]).collect();
    // SAFETY: The path is terminated, attributes valid for this call, and
    // ownership of the new, non-inheritable handle passes to File once.
    with_owner_access(sid, |attributes| unsafe {
        let handle = CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_NONE,
            attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(File::from_raw_handle(handle))
    })
}
pub fn enrol() -> Result<()> {
    let _guard = settings::lock("configure.lock")?;
    ensure!(
        !Path::new(settings::OWNER).try_exists()?,
        "An owner is already enrolled. It has not been replaced."
    );
    let sid = current_sid()?;
    let mut key = Zeroizing::new(settings::random::<32>()?.to_vec());
    key.extend_from_slice(sid.as_bytes());
    let blob = crypt(&key, true, CRYPTPROTECT_LOCAL_MACHINE)?;
    let mut contents = MAGIC.to_vec();
    contents.extend_from_slice(&blob);
    ensure!(
        *open_seed(&contents)? == key[..32],
        "This Windows session cannot protect a pilot identity"
    );
    let tmp = format!(
        "runtime/pilots/{}.pending",
        settings::hex(&settings::random::<12>()?)
    );
    let mut file = private_file(&tmp, &sid)?;
    let outcome = (|| -> Result<()> {
        file.write_all(&contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, settings::OWNER)?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome?;
    println!(
        "Dedicated host enrolled for this Windows account. Paid API keys still require user protection."
    );
    Ok(())
}
