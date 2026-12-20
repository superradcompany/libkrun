//! Sealed `MAP_SHARED` `memfd`-backed guest RAM for single-instance VMs.
//!
//! Creates a single anonymous Linux `memfd` sealed with `F_SEAL_SHRINK` and maps each guest
//! RAM region with `PROT_READ | PROT_WRITE` and `MAP_SHARED`. Because the descriptor is sealed
//! against shrinking, host subsystems (such as `/dev/udmabuf`) can safely pin page ranges from
//! this backing without risking host `SIGBUS`.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use vm_memory::mmap::MmapRegionBuilder;
use vm_memory::{FileOffset, GuestAddress, GuestMemoryMmap, GuestRegionMmap};

fn host_page_size() -> io::Result<u64> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory side effects.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(page as u64)
}

/// Allocates a single `F_SEAL_SHRINK`-sealed `memfd` sized for `ranges` and maps each
/// `(guest_addr, length)` slot with `MAP_SHARED`.
pub(crate) fn allocate_shared_guest_memory(
    ranges: &[(GuestAddress, usize)],
) -> io::Result<GuestMemoryMmap> {
    if ranges.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared guest memory requires a nonempty topology",
        ));
    }

    let page = host_page_size()?;

    let mut total_size: u64 = 0;
    let mut offsets = Vec::with_capacity(ranges.len());
    for &(addr, len) in ranges {
        let len_u64 = len as u64;
        if len == 0 || !addr.0.is_multiple_of(page) || !len_u64.is_multiple_of(page) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared guest memory regions must be non-empty and page-aligned",
            ));
        }
        offsets.push(total_size);
        total_size = total_size.checked_add(len_u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared guest memory size overflows u64",
            )
        })?;
    }

    let file = Arc::new(create_sealed_memfd(total_size)?);
    let mut regions = Vec::with_capacity(ranges.len());
    for (&(addr, len), file_offset) in ranges.iter().zip(offsets) {
        let mapping = MmapRegionBuilder::new(len)
            .with_file_offset(FileOffset::from_arc(Arc::clone(&file), file_offset))
            .with_mmap_prot(libc::PROT_READ | libc::PROT_WRITE)
            .with_mmap_flags(libc::MAP_SHARED)
            .build()
            .map_err(io::Error::other)?;
        let region = GuestRegionMmap::new(mapping, addr).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared guest memory region overflows guest address space",
            )
        })?;
        regions.push(region);
    }

    GuestMemoryMmap::from_regions(regions).map_err(io::Error::other)
}

/// Creates a `memfd` of `total_size` bytes sealed with `F_SEAL_SHRINK`.
pub(crate) fn create_sealed_memfd(total_size: u64) -> io::Result<File> {
    let size_i64 = i64::try_from(total_size).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared guest memory size exceeds off_t",
        )
    })?;
    let name = c"msb_krun_guest_ram";
    // SAFETY: `name` is a valid NUL-terminated static C string.
    let raw_fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly created valid FD owned exclusively by `owned`.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `owned` is a valid writable memfd and `size_i64 >= 0`.
    if unsafe { libc::ftruncate(owned.as_raw_fd(), size_i64) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `owned` was created with `MFD_ALLOW_SEALING`; `F_SEAL_SHRINK` guarantees the
    // backing file can never be truncated while mapped or exported via `/dev/udmabuf`.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(File::from(owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;
    use vm_memory::{Bytes, GuestMemoryBackend, GuestMemoryRegion};

    #[test]
    fn shared_guest_memory_is_map_shared_and_sealed_against_shrink() {
        let page = host_page_size().unwrap() as usize;
        let ranges = [
            (GuestAddress(0x10000), page * 2),
            (GuestAddress(0x8000_0000), page * 4),
        ];
        let mem = allocate_shared_guest_memory(&ranges).unwrap();
        assert_eq!(mem.num_regions(), 2);

        mem.write_obj(0xdead_beef_u32, GuestAddress(0x8000_0000))
            .unwrap();

        let reg = mem.find_region(GuestAddress(0x8000_0000)).unwrap();
        assert_ne!(reg.flags() & libc::MAP_SHARED, 0);
        let fo = reg.file_offset().expect("MAP_SHARED memfd FileOffset");
        assert_eq!(fo.start(), (page * 2) as u64);

        let fd = fo.file().as_raw_fd();
        // SAFETY: `F_GET_SEALS` queries the seal bitmask on our valid memfd.
        let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
        assert!(seals >= 0 && (seals & libc::F_SEAL_SHRINK) != 0);

        // Shrink must fail with EPERM because F_SEAL_SHRINK is enforced.
        // SAFETY: `fd` is our valid sealed memfd; kernel must reject shrinking with EPERM.
        let shrink_res = unsafe { libc::ftruncate(fd, 0) };
        assert_eq!(shrink_res, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));

        // Writes through GuestMemoryMmap are immediately visible through the memfd (MAP_SHARED).
        let mut word = [0u8; 4];
        fo.file().read_exact_at(&mut word, fo.start()).unwrap();
        assert_eq!(u32::from_ne_bytes(word), 0xdead_beef);
    }

    #[test]
    fn shared_guest_memory_rejects_empty_and_unaligned_ranges() {
        assert!(allocate_shared_guest_memory(&[]).is_err());
        assert!(allocate_shared_guest_memory(&[(GuestAddress(0x1000), 123)]).is_err());
        assert!(allocate_shared_guest_memory(&[(GuestAddress(0x1001), 4096)]).is_err());
        assert!(allocate_shared_guest_memory(&[(GuestAddress(0x1000), 0)]).is_err());
    }
}
