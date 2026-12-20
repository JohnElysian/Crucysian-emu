//! A single metadata query against the volume containing this universe.
//! Unknown devices keep normal adaptive pacing. Never run a write benchmark
//! during Setup or request access to the contents of a physical disk.
#![allow(unsafe_code)]
use std::{
    ffi::OsString,
    fs::OpenOptions,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::AsRawHandle,
    },
    path::{Component, Path, Prefix},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Storage::FileSystem::{GetVolumeNameForVolumeMountPointW, GetVolumePathNameW},
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
            STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
        },
    },
};

fn local(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(p))
        if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn mount_point(path: &Path) -> Option<Vec<u16>> {
    let absolute = std::path::absolute(path).ok()?;
    if !local(&absolute) {
        return None;
    }
    // On a new installation even the runtime directory may not exist.
    let target = absolute
        .ancestors()
        .find(|p| p.exists())?
        .canonicalize()
        .ok()?;
    if !local(&target) {
        return None;
    }
    let file: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    let mut mount = vec![0u16; 32768];
    // SAFETY: file is NUL terminated and mount is a writable buffer of
    // the given size in wide characters.
    if unsafe { GetVolumePathNameW(file.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return None;
    }
    mount.truncate(mount.iter().position(|&v| v == 0)? + 1);
    Some(mount)
}

fn letter(root: &Path) -> Option<char> {
    let mut parts = root.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let (Prefix::Disk(c) | Prefix::VerbatimDisk(c)) = prefix.kind() else {
        return None;
    };
    // A volume mounted in a directory has no reliable drive-letter
    // counter. Never report the parent volume or all drives combined.
    (parts.next() == Some(Component::RootDir) && parts.next().is_none() && c.is_ascii_alphabetic())
        .then(|| char::from(c.to_ascii_uppercase()))
}

/// Drive letter for a per-volume counter, if there is one.
pub fn drive(path: &Path) -> Option<char> {
    let mount = mount_point(path)?;
    letter(Path::new(&OsString::from_wide(mount.strip_suffix(&[0])?)))
}

/// Only a confirmed local storage property can select seek-bound pacing.
pub fn seek_penalty(path: &Path) -> Option<bool> {
    let mount = mount_point(path)?;
    let mut name = [0u16; 64];
    // SAFETY: mount includes its NUL terminator. The destination buffer
    // remains live for the call and its length is in wide characters.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(mount.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    } == 0
    {
        return None;
    }
    let end = name.iter().position(|&c| c == 0)?;
    let volume = name[..end].strip_suffix(&[b'\\' as u16])?;
    let handle = OpenOptions::new()
        .access_mode(0)
        .open(OsString::from_wide(volume))
        .ok()?;
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut result = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0;
    // SAFETY: synchronous property query using a zero-access metadata
    // handle and correctly sized, aligned input and output descriptors.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut result).cast(),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    (ok != 0).then(|| decode(result, returned)).flatten()
}

fn decode(info: DEVICE_SEEK_PENALTY_DESCRIPTOR, bytes: u32) -> Option<bool> {
    let minimum = size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32;
    if bytes < minimum || info.Version < minimum || info.Size < minimum {
        return None;
    }
    match info.IncursSeekPenalty {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_actual_drive_root_selects_a_per_volume_counter() {
        assert_eq!(letter(Path::new(r"c:\")), Some('C'));
        assert_eq!(letter(Path::new(r"\\?\D:\")), Some('D'));
        assert_eq!(letter(Path::new(r"C:\Mounted volume\")), None);
        assert_eq!(letter(Path::new(r"\\fileserver\share\")), None);
        assert_eq!(letter(Path::new(r"D:")), None);
    }
    #[test]
    fn only_confirmed_storage_properties_choose_a_profile() {
        let size = size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32;
        let mut info = DEVICE_SEEK_PENALTY_DESCRIPTOR {
            Version: size,
            Size: size,
            IncursSeekPenalty: 1,
        };
        assert_eq!(decode(info, size), Some(true));
        assert_eq!(decode(info, size - 1), None);
        info.IncursSeekPenalty = 0;
        assert_eq!(decode(info, size), Some(false));
        info.IncursSeekPenalty = 2;
        assert_eq!(decode(info, size), None);
        assert_eq!(decode(Default::default(), size), None);
        assert!(local(Path::new(r"C:\Crucysian")));
        assert!(local(Path::new(r"\\?\D:\Emulator")));
        assert!(!local(Path::new(r"\\fileserver\share")));
    }
}
