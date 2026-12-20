use std::collections::BTreeMap;

use arch::ArchMemoryInfo;
use utils::align_upwards;
use vm_memory::GuestAddress;

#[derive(Debug)]
pub enum Error {
    DuplicatedGpuRegion,
    OutOfSpace,
}

#[derive(Clone)]
pub struct ShmRegion {
    pub guest_addr: GuestAddress,
    pub size: usize,
    /// Host virtual address for device SHM regions allocated outside `GuestMemoryMmap`.
    /// When `None`, the region is backed inside `GuestMemoryMmap` and resolved via
    /// `guest_memory.get_host_address(guest_addr)`.
    #[allow(dead_code)]
    pub host_addr: Option<u64>,
    /// Whether this SHM aperture should be registered read-only in KVM (`KVM_MEM_READONLY`).
    #[allow(dead_code)]
    pub read_only: bool,
}

pub struct ShmManager {
    next_guest_addr: u64,
    page_size: usize,
    fs_regions: BTreeMap<usize, ShmRegion>,
    gpu_region: Option<ShmRegion>,
}

impl ShmManager {
    pub fn new(info: &ArchMemoryInfo) -> ShmManager {
        Self {
            next_guest_addr: info.shm_start_addr,
            page_size: info.page_size,
            fs_regions: BTreeMap::new(),
            gpu_region: None,
        }
    }

    /// First guest address above every window this manager has handed out.
    pub fn next_guest_addr(&self) -> u64 {
        self.next_guest_addr
    }

    pub fn fs_regions_vec(&self) -> Vec<(GuestAddress, usize)> {
        self.fs_regions
            .values()
            .map(|region| (region.guest_addr, region.size))
            .collect()
    }

    pub fn regions(&self) -> Vec<(GuestAddress, usize)> {
        let mut regions = self.fs_regions_vec();

        if let Some(region) = &self.gpu_region {
            regions.push((region.guest_addr, region.size));
        }

        regions
    }

    #[cfg(not(any(feature = "tee", feature = "aws-nitro")))]
    pub fn fs_region(&self, index: usize) -> Option<&ShmRegion> {
        self.fs_regions.get(&index)
    }

    #[cfg(all(target_os = "linux", not(feature = "tee")))]
    pub fn fs_regions_mut(&mut self) -> impl Iterator<Item = &mut ShmRegion> {
        self.fs_regions.values_mut()
    }

    #[cfg(feature = "gpu")]
    pub fn gpu_region(&self) -> Option<&ShmRegion> {
        self.gpu_region.as_ref()
    }

    #[cfg(all(target_os = "linux", not(feature = "tee")))]
    pub fn gpu_region_mut(&mut self) -> Option<&mut ShmRegion> {
        self.gpu_region.as_mut()
    }

    fn create_region(&mut self, size: usize, read_only: bool) -> Result<ShmRegion, Error> {
        let size = align_upwards!(size, self.page_size);

        let region = ShmRegion {
            guest_addr: GuestAddress(self.next_guest_addr),
            size,
            host_addr: None,
            read_only,
        };

        if let Some(addr) = self.next_guest_addr.checked_add(size as u64) {
            self.next_guest_addr = addr;
            Ok(region)
        } else {
            Err(Error::OutOfSpace)
        }
    }

    pub fn create_gpu_region(&mut self, size: usize) -> Result<(), Error> {
        if self.gpu_region.is_some() {
            Err(Error::DuplicatedGpuRegion)
        } else {
            self.gpu_region = Some(self.create_region(size, false)?);
            Ok(())
        }
    }

    #[cfg(not(feature = "tee"))]
    pub fn create_fs_region(
        &mut self,
        index: usize,
        size: usize,
        read_only: bool,
    ) -> Result<(), Error> {
        let region = self.create_region(size, read_only)?;
        self.fs_regions.insert(index, region);
        Ok(())
    }
}
