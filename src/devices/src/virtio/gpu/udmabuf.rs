//! Linux `/dev/udmabuf` scatter-gather validation and page-restricted dmabuf export.
//!
//! Exports only the validated, page-aligned, bounds-checked guest physical memory ranges from
//! `MAP_SHARED`, `F_SEAL_SHRINK`-sealed `memfd` guest RAM regions, never exposing the full VM
//! RAM file descriptor to external host consumers.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use rutabaga_gfx::{RutabagaDescriptor, RutabagaHandle, RUTABAGA_MEM_HANDLE_TYPE_DMABUF};
use vm_memory::{Address, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Maximum number of scatter-gather entries accepted in one `UDMABUF_CREATE_LIST` request.
pub(crate) const MAX_UDMABUF_ITEMS: usize = 16_384;

/// Maximum total byte size of a single guest-backed `udmabuf` export (256 MiB).
pub(crate) const MAX_UDMABUF_BYTES: u64 = 256 * 1024 * 1024;

// Linux UAPI `<linux/udmabuf.h>` definitions.
const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;
const UDMABUF_IOCTL_MAGIC: libc::c_ulong = b'u' as libc::c_ulong;
const UDMABUF_CREATE_LIST_NR: libc::c_ulong = 0x43;
// `_IOW('u', 0x43, struct udmabuf_create_list)` where `sizeof(udmabuf_create_list) == 8`.
const UDMABUF_CREATE_LIST: libc::c_ulong =
    (1u64 << 30) | (8u64 << 16) | (UDMABUF_IOCTL_MAGIC << 8) | UDMABUF_CREATE_LIST_NR;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UdmabufCreateItem {
    pub memfd: u32,
    pub __pad: u32,
    pub offset: u64,
    pub size: u64,
}

#[repr(C)]
struct UdmabufCreateListHeader {
    flags: u32,
    count: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UdmabufValidationError {
    EmptyScatterGather,
    TooManyEntries,
    ZeroBlobSize,
    BlobTooLarge,
    UnalignedBlobSize,
    ZeroEntryLength,
    UnalignedEntry,
    AddressOverflow,
    SizeMismatch,
    MissingBackingRegion,
    CrossesRegionBoundary,
    NotSharedMemfd,
    MissingShrinkSeal,
    FileBoundsExceeded,
}

fn host_page_size() -> io::Result<u64> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory side effects.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(page as u64)
}

/// Validates a guest physical scatter-gather list against `mem` and builds the exact
/// `udmabuf_create_item` list referencing only the validated `MAP_SHARED` + `F_SEAL_SHRINK`
/// backing pages.
pub(crate) fn validate_and_build_udmabuf_items(
    mem: &GuestMemoryMmap,
    vecs: &[(GuestAddress, usize)],
    expected_blob_size: u64,
    page_size: u64,
) -> Result<Vec<UdmabufCreateItem>, UdmabufValidationError> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(UdmabufValidationError::UnalignedBlobSize);
    }
    if vecs.is_empty() {
        return Err(UdmabufValidationError::EmptyScatterGather);
    }
    if vecs.len() > MAX_UDMABUF_ITEMS {
        return Err(UdmabufValidationError::TooManyEntries);
    }
    if expected_blob_size == 0 {
        return Err(UdmabufValidationError::ZeroBlobSize);
    }
    if expected_blob_size > MAX_UDMABUF_BYTES {
        return Err(UdmabufValidationError::BlobTooLarge);
    }
    if !expected_blob_size.is_multiple_of(page_size) {
        return Err(UdmabufValidationError::UnalignedBlobSize);
    }

    let mut items: Vec<UdmabufCreateItem> = Vec::with_capacity(vecs.len());
    let mut total_bytes: u64 = 0;
    let mut validated_fd_len: Option<(RawFd, u64)> = None;

    for &(gpa, len) in vecs {
        let len_u64 = len as u64;
        if len_u64 == 0 {
            return Err(UdmabufValidationError::ZeroEntryLength);
        }
        let addr = gpa.raw_value();
        if !addr.is_multiple_of(page_size) || !len_u64.is_multiple_of(page_size) {
            return Err(UdmabufValidationError::UnalignedEntry);
        }
        let end_addr = addr
            .checked_add(len_u64)
            .ok_or(UdmabufValidationError::AddressOverflow)?;

        let region = mem
            .find_region(gpa)
            .ok_or(UdmabufValidationError::MissingBackingRegion)?;

        let region_start = region.start_addr().raw_value();
        let region_end = region_start
            .checked_add(region.len())
            .ok_or(UdmabufValidationError::AddressOverflow)?;
        if end_addr > region_end {
            return Err(UdmabufValidationError::CrossesRegionBoundary);
        }

        // Reject MAP_PRIVATE / anonymous / non-file-backed mappings outright.
        if (region.flags() & libc::MAP_SHARED) == 0 {
            return Err(UdmabufValidationError::NotSharedMemfd);
        }
        let file_offset = region
            .file_offset()
            .ok_or(UdmabufValidationError::NotSharedMemfd)?;
        let raw_fd = file_offset.file().as_raw_fd();
        let memfd_u32 =
            u32::try_from(raw_fd).map_err(|_| UdmabufValidationError::NotSharedMemfd)?;

        let file_len = match validated_fd_len {
            Some((cached_fd, cached_len)) if cached_fd == raw_fd => cached_len,
            _ => {
                let len = verify_sealed_shared_memfd(file_offset.file())?;
                validated_fd_len = Some((raw_fd, len));
                len
            }
        };

        let rel_offset = addr - region_start;
        let backing_offset = file_offset
            .start()
            .checked_add(rel_offset)
            .ok_or(UdmabufValidationError::AddressOverflow)?;
        if !backing_offset.is_multiple_of(page_size) {
            return Err(UdmabufValidationError::UnalignedEntry);
        }
        let backing_end = backing_offset
            .checked_add(len_u64)
            .ok_or(UdmabufValidationError::AddressOverflow)?;
        if backing_end > file_len {
            return Err(UdmabufValidationError::FileBoundsExceeded);
        }

        total_bytes = total_bytes
            .checked_add(len_u64)
            .ok_or(UdmabufValidationError::AddressOverflow)?;

        // Coalesce adjacent contiguous ranges in the same memfd to keep the ioctl payload compact.
        let coalesced = if let Some(prev) = items.last_mut() {
            if prev.memfd == memfd_u32 && prev.offset.checked_add(prev.size) == Some(backing_offset)
            {
                prev.size += len_u64;
                true
            } else {
                false
            }
        } else {
            false
        };
        if !coalesced {
            items.push(UdmabufCreateItem {
                memfd: memfd_u32,
                __pad: 0,
                offset: backing_offset,
                size: len_u64,
            });
        }
    }

    if total_bytes != expected_blob_size {
        return Err(UdmabufValidationError::SizeMismatch);
    }

    Ok(items)
}

fn verify_sealed_shared_memfd(file: &File) -> Result<u64, UdmabufValidationError> {
    let fd = file.as_raw_fd();
    // SAFETY: `F_GETFL` reads open file status flags without modifying state.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 || (fl & libc::O_ACCMODE) != libc::O_RDWR {
        return Err(UdmabufValidationError::NotSharedMemfd);
    }

    // SAFETY: `F_GET_SEALS` only succeeds on memfds created with `MFD_ALLOW_SEALING`.
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(UdmabufValidationError::NotSharedMemfd);
    }
    if (seals & libc::F_SEAL_SHRINK) == 0 {
        return Err(UdmabufValidationError::MissingShrinkSeal);
    }

    let meta = file
        .metadata()
        .map_err(|_| UdmabufValidationError::FileBoundsExceeded)?;
    Ok(meta.len())
}

/// Returns `true` if at least one guest RAM region in `mem` is backed by a `MAP_SHARED`,
/// `O_RDWR`, `F_SEAL_SHRINK`-sealed `memfd` suitable for `/dev/udmabuf` export.
pub(crate) fn guest_memory_supports_udmabuf(mem: &GuestMemoryMmap) -> bool {
    mem.iter().any(|region| {
        (region.flags() & libc::MAP_SHARED) != 0
            && region
                .file_offset()
                .is_some_and(|fo| verify_sealed_shared_memfd(fo.file()).is_ok())
    })
}

/// Host `/dev/udmabuf` handle factory cached inside [`super::virtio_gpu::VirtioGpu`].
pub(crate) struct HostUdmabufDriver {
    dev: File,
    page_size: u64,
}

impl HostUdmabufDriver {
    /// Opens `/dev/udmabuf` if present and accessible on the host.
    pub(crate) fn open() -> io::Result<Self> {
        let page_size = host_page_size()?;
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/udmabuf")?;
        Ok(Self { dev, page_size })
    }

    /// Creates a page-restricted host dmabuf wrapping only the validated guest RAM ranges.
    pub(crate) fn create_guest_dmabuf(
        &self,
        mem: &GuestMemoryMmap,
        vecs: &[(GuestAddress, usize)],
        blob_size: u64,
    ) -> Result<RutabagaHandle, String> {
        let items = validate_and_build_udmabuf_items(mem, vecs, blob_size, self.page_size)
            .map_err(|e| format!("invalid guest udmabuf scatter-gather list: {e:?}"))?;

        let count = u32::try_from(items.len())
            .map_err(|_| "udmabuf scatter-gather count overflow".to_owned())?;

        // Build contiguous `struct udmabuf_create_list` + flexible array `list[]` in a u64-aligned
        // allocation so alignment satisfies both `UdmabufCreateListHeader` (4) and
        // `UdmabufCreateItem` (8).
        let header_bytes = std::mem::size_of::<UdmabufCreateListHeader>();
        let items_bytes = items.len() * std::mem::size_of::<UdmabufCreateItem>();
        let total_u64s = (header_bytes + items_bytes).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; total_u64s];
        let hdr = UdmabufCreateListHeader {
            flags: UDMABUF_FLAGS_CLOEXEC,
            count,
        };
        // SAFETY: `buf` is 8-byte aligned and sized for `UdmabufCreateListHeader` followed by
        // `items.len()` contiguous `UdmabufCreateItem` structs.
        unsafe {
            let base = buf.as_mut_ptr().cast::<u8>();
            std::ptr::write(base.cast::<UdmabufCreateListHeader>(), hdr);
            std::ptr::copy_nonoverlapping(
                items.as_ptr(),
                base.add(header_bytes).cast::<UdmabufCreateItem>(),
                items.len(),
            );
        }

        // SAFETY: `self.dev` is `/dev/udmabuf` and `buf` holds a valid `udmabuf_create_list`
        // matching `hdr.count` items whose `memfd` descriptors remain open in `mem` across the
        // ioctl.
        let dmabuf_fd =
            unsafe { libc::ioctl(self.dev.as_raw_fd(), UDMABUF_CREATE_LIST as _, buf.as_ptr()) };
        if dmabuf_fd < 0 {
            let err = io::Error::last_os_error();
            return Err(format!("UDMABUF_CREATE_LIST ioctl failed: {err}"));
        }

        // SAFETY: `dmabuf_fd` is a newly created `O_CLOEXEC` dmabuf FD owned exclusively here.
        let owned = unsafe { OwnedFd::from_raw_fd(dmabuf_fd) };
        let os_handle = RutabagaDescriptor::from(File::from(owned));
        Ok(RutabagaHandle {
            os_handle,
            handle_type: RUTABAGA_MEM_HANDLE_TYPE_DMABUF,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;
    use std::sync::Arc;
    use vm_memory::mmap::MmapRegionBuilder;
    use vm_memory::{FileOffset, GuestRegionMmap};

    fn page_size() -> u64 {
        host_page_size().unwrap()
    }

    fn make_memfd(size: u64, seal_shrink: bool) -> File {
        // SAFETY: static NUL-terminated C string passed to `memfd_create`.
        let raw = unsafe {
            libc::memfd_create(
                c"udmabuf_test".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        assert!(raw >= 0);
        // SAFETY: `raw` is a newly created valid FD owned exclusively here.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `owned` is a valid writable memfd.
        assert_eq!(
            unsafe { libc::ftruncate(owned.as_raw_fd(), size as i64) },
            0
        );
        if seal_shrink {
            // SAFETY: `owned` was created with `MFD_ALLOW_SEALING`.
            assert_eq!(
                unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK,) },
                0
            );
        }
        File::from(owned)
    }

    fn make_guest_mem(
        file: File,
        map_flags: libc::c_int,
        regions: &[(u64, u64, u64)],
    ) -> GuestMemoryMmap {
        let arc = Arc::new(file);
        let mut out = Vec::new();
        for &(gpa, len, foff) in regions {
            let mapping = MmapRegionBuilder::new(len as usize)
                .with_file_offset(FileOffset::from_arc(Arc::clone(&arc), foff))
                .with_mmap_prot(libc::PROT_READ | libc::PROT_WRITE)
                .with_mmap_flags(map_flags)
                .build()
                .unwrap();
            out.push(GuestRegionMmap::new(mapping, GuestAddress(gpa)).unwrap());
        }
        GuestMemoryMmap::from_regions(out).unwrap()
    }

    #[test]
    fn validates_and_coalesces_sealed_shared_memfd_sglist() {
        let page = page_size();
        let file = make_memfd(page * 8, true);
        let expected_fd = file.as_raw_fd() as u32;
        let mem = make_guest_mem(
            file,
            libc::MAP_SHARED,
            &[(0x10_0000, page * 4, 0), (0x20_0000, page * 4, page * 4)],
        );

        let items = validate_and_build_udmabuf_items(
            &mem,
            &[
                (GuestAddress(0x10_0000 + page), page as usize),
                (GuestAddress(0x10_0000 + page * 2), page as usize),
                (GuestAddress(0x20_0000 + page), page as usize),
            ],
            page * 3,
            page,
        )
        .unwrap();

        // First two contiguous entries coalesce into one 2-page item; third stays separate.
        assert_eq!(
            items,
            vec![
                UdmabufCreateItem {
                    memfd: expected_fd,
                    __pad: 0,
                    offset: page,
                    size: page * 2,
                },
                UdmabufCreateItem {
                    memfd: expected_fd,
                    __pad: 0,
                    offset: page * 5,
                    size: page,
                },
            ]
        );
    }

    #[test]
    fn rejects_unsealed_memfd_and_map_private_and_anonymous() {
        let page = page_size();

        // 1. Unsealed MAP_SHARED memfd must be rejected (F_SEAL_SHRINK mandatory).
        let unsealed = make_memfd(page * 4, false);
        let mem_unsealed = make_guest_mem(unsealed, libc::MAP_SHARED, &[(0x10_0000, page * 4, 0)]);
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem_unsealed,
                &[(GuestAddress(0x10_0000), page as usize)],
                page,
                page,
            ),
            Err(UdmabufValidationError::MissingShrinkSeal)
        );

        // 2. Sealed MAP_PRIVATE memfd must be rejected (CoW backing cannot be zero-copy exported).
        let priv_file = make_memfd(page * 4, true);
        let mem_priv = make_guest_mem(priv_file, libc::MAP_PRIVATE, &[(0x10_0000, page * 4, 0)]);
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem_priv,
                &[(GuestAddress(0x10_0000), page as usize)],
                page,
                page,
            ),
            Err(UdmabufValidationError::NotSharedMemfd)
        );

        // 3. Anonymous RAM must be rejected.
        let mem_anon =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0x10_0000), (page * 4) as usize)])
                .unwrap();
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem_anon,
                &[(GuestAddress(0x10_0000), page as usize)],
                page,
                page,
            ),
            Err(UdmabufValidationError::NotSharedMemfd)
        );
    }

    #[test]
    fn rejects_bounds_alignment_overflow_and_size_mismatches() {
        let page = page_size();
        let file = make_memfd(page * 4, true);
        let mem = make_guest_mem(file, libc::MAP_SHARED, &[(0x10_0000, page * 4, 0)]);

        assert_eq!(
            validate_and_build_udmabuf_items(&mem, &[], page, page),
            Err(UdmabufValidationError::EmptyScatterGather)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(0x10_0000), page as usize)],
                0,
                page
            ),
            Err(UdmabufValidationError::ZeroBlobSize)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(0x10_0000), page as usize)],
                page + 1,
                page,
            ),
            Err(UdmabufValidationError::UnalignedBlobSize)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(0x10_0001), page as usize)],
                page,
                page,
            ),
            Err(UdmabufValidationError::UnalignedEntry)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(0x10_0000 + page * 3), (page * 2) as usize)],
                page * 2,
                page,
            ),
            Err(UdmabufValidationError::CrossesRegionBoundary)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(0x10_0000), page as usize)],
                page * 2,
                page,
            ),
            Err(UdmabufValidationError::SizeMismatch)
        );
        assert_eq!(
            validate_and_build_udmabuf_items(
                &mem,
                &[(GuestAddress(u64::MAX - page + 1), (page * 2) as usize)],
                page * 2,
                page,
            ),
            Err(UdmabufValidationError::AddressOverflow)
        );
    }
}
