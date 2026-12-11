//! Page in the whole server executable at startup.
//!
//! After a restart, the first call of each kind ran 2-3x slower than the second
//! with the same SQL (9 Nov 2026: first cargo Add 2.2 ms vs 1.1 ms, first /dsolar
//! 3.9 ms vs 1.8 ms) even with every SQL statement compiled ahead: the code it runs
//! is paged in from the executable on first use. A longer startup is better than
//! any in-game wait, so every committed, readable page of this image is read once
//! here. It only reads.

/// Pages of this executable's image touched; 0 where the platform has no image walk.
pub fn prefault_image() -> usize {
    #[cfg(windows)]
    {
        windows::prefault()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

// Reading this process's own mapped image needs raw pointers and one Win32 call,
// as console_ui does for its console handles.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::ffi::c_void;

    #[repr(C)]
    struct MemoryBasicInformation {
        base_address: *mut c_void,
        allocation_base: *mut c_void,
        allocation_protect: u32,
        partition_id: u16,
        region_size: usize,
        state: u32,
        protect: u32,
        kind: u32,
    }
    const MEM_COMMIT: u32 = 0x1000;
    const PAGE_GUARD: u32 = 0x100;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE: usize = 4096;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualQuery(
            address: *const c_void,
            buffer: *mut MemoryBasicInformation,
            length: usize,
        ) -> usize;
    }
    unsafe extern "C" {
        /// The linker's symbol for this image's base address.
        static __ImageBase: u8;
    }

    pub(super) fn prefault() -> usize {
        // SAFETY: __ImageBase is the start of this mapped image; the PE headers are
        // read in place, and only pages VirtualQuery reports committed and readable
        // (not guard, not no-access) are read, each once, by a volatile byte read.
        unsafe {
            let base = &raw const __ImageBase;
            let e_lfanew = std::ptr::read_unaligned(base.add(0x3C) as *const u32) as usize;
            let nt = base.add(e_lfanew);
            if std::ptr::read_unaligned(nt as *const u32) != 0x0000_4550 {
                return 0;
            }
            // IMAGE_NT_HEADERS: signature (4) + IMAGE_FILE_HEADER (20), then the optional
            // header, whose SizeOfImage sits at offset 56 in PE32 and PE32+ alike.
            let size = std::ptr::read_unaligned(nt.add(24 + 56) as *const u32) as usize;
            let end = base as usize + size;
            let mut at = base as usize;
            let mut touched = 0;
            let mut sum = 0u8;
            while at < end {
                let mut info = std::mem::zeroed::<MemoryBasicInformation>();
                if VirtualQuery(
                    at as *const c_void,
                    &mut info,
                    std::mem::size_of::<MemoryBasicInformation>(),
                ) == 0
                {
                    break;
                }
                let region_end = (info.base_address as usize + info.region_size).min(end);
                let readable = info.state == MEM_COMMIT
                    && info.protect & (PAGE_GUARD | PAGE_NOACCESS) == 0
                    && info.protect != 0;
                if readable {
                    let mut page = at;
                    while page < region_end {
                        sum = sum.wrapping_add(std::ptr::read_volatile(page as *const u8));
                        touched += 1;
                        page += PAGE;
                    }
                }
                if region_end <= at {
                    break;
                }
                at = region_end;
            }
            std::hint::black_box(sum);
            touched
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_running_image_is_walked_without_faulting() {
        let pages = super::prefault_image();
        assert!(cfg!(not(windows)) || pages > 100, "{pages} pages");
    }
}
