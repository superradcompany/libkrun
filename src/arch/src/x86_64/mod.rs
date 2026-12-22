// Copyright 2018 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0
//
// Portions Copyright 2017 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the THIRD-PARTY file.

#[cfg(target_os = "linux")]
mod gdt;
/// Contains logic for setting up Advanced Programmable Interrupt Controller (local version).
#[cfg(target_os = "linux")]
pub mod interrupts;
/// Layout for the x86_64 system.
pub mod layout;
#[cfg(not(feature = "tee"))]
mod mptable;
/// Logic for configuring x86_64 model specific registers (MSRs).
#[cfg(target_os = "linux")]
pub mod msr;
/// Logic for configuring x86_64 registers.
#[cfg(target_os = "linux")]
pub mod regs;

use crate::x86_64::layout::{EBDA_START, FIRST_ADDR_PAST_32BITS, MMIO_MEM_START};
#[cfg(feature = "tee")]
use crate::x86_64::layout::{FIRMWARE_SIZE, FIRMWARE_START};
use crate::{ArchMemoryInfo, InitrdConfig};
#[cfg(not(feature = "tee"))]
use arch_gen::x86::bootparam::E820_RESERVED;
use arch_gen::x86::bootparam::{boot_params, E820_RAM};
use utils::align_upwards;
use vm_memory::Bytes;
use vm_memory::{Address, ByteValued, GuestAddress, GuestMemoryMmap};

// This is a workaround to the Rust enforcement specifying that any implementation of a foreign
// trait (in this case `ByteValued`) where:
// *    the type that is implementing the trait is foreign or
// *    all of the parameters being passed to the trait (if there are any) are also foreign
// is prohibited.
#[derive(Copy, Clone, Default)]
struct BootParamsWrapper(boot_params);

// It is safe to initialize BootParamsWrap which is a wrapper over `boot_params` (a series of ints).
unsafe impl ByteValued for BootParamsWrapper {}

#[cfg(not(feature = "tee"))]
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct PvhStartInfo {
    magic: u32,
    version: u32,
    flags: u32,
    nr_modules: u32,
    modlist_paddr: u64,
    cmdline_paddr: u64,
    rsdp_paddr: u64,
    memmap_paddr: u64,
    memmap_entries: u32,
    reserved: u32,
}

#[cfg(not(feature = "tee"))]
unsafe impl ByteValued for PvhStartInfo {}

#[cfg(not(feature = "tee"))]
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct PvhModuleEntry {
    paddr: u64,
    size: u64,
    cmdline_paddr: u64,
    reserved: u64,
}

#[cfg(not(feature = "tee"))]
unsafe impl ByteValued for PvhModuleEntry {}

#[cfg(not(feature = "tee"))]
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct PvhMemmapEntry {
    addr: u64,
    size: u64,
    type_: u32,
    reserved: u32,
}

#[cfg(not(feature = "tee"))]
unsafe impl ByteValued for PvhMemmapEntry {}

/// Errors thrown while configuring x86_64 system.
#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid e820 setup params.
    E820Configuration,
    /// Error writing MP table to memory.
    #[cfg(not(feature = "tee"))]
    MpTableSetup(mptable::Error),
    /// Error writing PVH start information to guest memory.
    #[cfg(not(feature = "tee"))]
    PvhStartInfoSetup,
    /// Error writing the zero page of guest memory.
    ZeroPageSetup,
    /// Failed to compute initrd address.
    InitrdAddress,
}

/// Returns a Vec of the valid memory addresses.
/// These should be used to configure the GuestMemoryMmap structure for the platform.
/// Make a hole for the kernel region that will be injected directly from libkrunfw's
/// mapping, and reserve an SHM region for virtio-fs.
#[cfg(not(feature = "tee"))]
pub fn arch_memory_regions(
    size: usize,
    kernel_load_addr: Option<u64>,
    kernel_size: usize,
    initrd_size: u64,
    firmware_size: Option<usize>,
) -> (ArchMemoryInfo, Vec<(GuestAddress, usize)>) {
    let page_size = utils::page_size();

    let size = align_upwards!(size, page_size);

    // It's safe to cast MMIO_MEM_START to usize because it fits in a u32 variable
    // (It points to an address in the 32 bit space).
    let (ram_below_gap, ram_above_gap, ram_last_addr, shm_start_addr, regions, firmware_addr) =
        match size.checked_sub(MMIO_MEM_START as usize) {
            // case1: guest memory fits before the gap
            None | Some(0) => {
                let shm_start_addr = FIRST_ADDR_PAST_32BITS;

                let (ram_last_addr, mut regions) = if let Some(kernel_load_addr) = kernel_load_addr
                {
                    if size < (kernel_load_addr + kernel_size as u64) as usize {
                        panic!("Kernel doesn't fit in RAM");
                    }

                    let ram_last_addr = kernel_load_addr + kernel_size as u64 + size as u64;
                    (
                        ram_last_addr,
                        vec![
                            (GuestAddress(0), kernel_load_addr as usize),
                            (GuestAddress(kernel_load_addr + kernel_size as u64), size),
                        ],
                    )
                } else {
                    let ram_last_addr = size as u64;
                    (ram_last_addr, vec![(GuestAddress(0), size)])
                };

                let firmware_addr = if let Some(firmware_size) = firmware_size {
                    let firmware_start = layout::FIRST_ADDR_PAST_32BITS - firmware_size as u64;
                    regions.push((GuestAddress(firmware_start), firmware_size));
                    firmware_start
                } else {
                    0
                };

                (
                    size as u64,
                    0,
                    ram_last_addr,
                    shm_start_addr,
                    regions,
                    firmware_addr,
                )
            }

            // case2: guest memory extends beyond the gap
            Some(remaining) => {
                let ram_last_addr = FIRST_ADDR_PAST_32BITS + remaining as u64;
                let shm_start_addr = ((ram_last_addr / 0x4000_0000) + 1) * 0x4000_0000;

                let mut regions = if let Some(kernel_load_addr) = kernel_load_addr {
                    vec![
                        (GuestAddress(0), kernel_load_addr as usize),
                        (
                            GuestAddress(kernel_load_addr + kernel_size as u64),
                            (MMIO_MEM_START - (kernel_load_addr + kernel_size as u64)) as usize,
                        ),
                        (GuestAddress(FIRST_ADDR_PAST_32BITS), remaining),
                    ]
                } else {
                    vec![
                        (GuestAddress(0), MMIO_MEM_START as usize),
                        (GuestAddress(FIRST_ADDR_PAST_32BITS), remaining),
                    ]
                };

                let firmware_addr = if let Some(firmware_size) = firmware_size {
                    let firmware_start = layout::FIRST_ADDR_PAST_32BITS - firmware_size as u64;
                    regions.insert(
                        regions.len() - 1,
                        (GuestAddress(firmware_start), firmware_size),
                    );
                    firmware_start
                } else {
                    0
                };

                (
                    MMIO_MEM_START,
                    remaining as u64,
                    ram_last_addr,
                    shm_start_addr,
                    regions,
                    firmware_addr,
                )
            }
        };
    let info = ArchMemoryInfo {
        ram_below_gap,
        ram_above_gap,
        ram_last_addr,
        shm_start_addr,
        page_size,
        initrd_addr: ram_last_addr.saturating_sub(initrd_size),
        firmware_addr,
    };
    (info, regions)
}

/// Returns a Vec of the valid memory addresses.
/// These should be used to configure the GuestMemoryMmap structure for the platform.
/// For SEV, don't make a hole for the kernel, as it needs to be copied instead of injected,
/// don't reserve an SHM region, as virtio-fs is not supported, and reserve a small 64K
/// region for the BIOS.
#[cfg(feature = "tee")]
pub fn arch_memory_regions(
    size: usize,
    kernel_load_addr: Option<u64>,
    kernel_size: usize,
    _initrd_size: u64,
    _firmware_size: Option<usize>,
) -> (ArchMemoryInfo, Vec<(GuestAddress, usize)>) {
    let page_size = utils::page_size();

    let size = align_upwards!(size, page_size);
    if let Some(kernel_load_addr) = kernel_load_addr {
        if size < (kernel_load_addr + kernel_size as u64) as usize {
            panic!("Kernel doesn't fit in RAM");
        }
    }

    // It's safe to cast MMIO_MEM_START to usize because it fits in a u32 variable
    // (It points to an address in the 32 bit space).
    let (ram_below_gap, ram_above_gap, ram_last_addr, shm_start_addr, regions) =
        match size.checked_sub(MMIO_MEM_START as usize) {
            // case1: guest memory fits before the gap
            None | Some(0) => {
                let ram_last_addr = size as u64;
                let shm_start_addr = 0u64;
                (
                    size as u64,
                    0,
                    ram_last_addr,
                    shm_start_addr,
                    vec![
                        (GuestAddress(0), size),
                        (GuestAddress(FIRMWARE_START), FIRMWARE_SIZE as usize),
                    ],
                )
            }
            // case2: guest memory extends beyond the gap
            Some(remaining) => {
                let ram_last_addr = FIRST_ADDR_PAST_32BITS + remaining as u64;
                let shm_start_addr = 0u64;
                (
                    MMIO_MEM_START,
                    remaining as u64,
                    ram_last_addr,
                    shm_start_addr,
                    vec![
                        (GuestAddress(0), MMIO_MEM_START as usize),
                        (GuestAddress(FIRMWARE_START), FIRMWARE_SIZE as usize),
                        (GuestAddress(FIRST_ADDR_PAST_32BITS), remaining),
                    ],
                )
            }
        };
    let info = ArchMemoryInfo {
        ram_below_gap,
        ram_above_gap,
        ram_last_addr,
        shm_start_addr,
        page_size,
        initrd_addr: layout::INITRD_SEV_START,
        firmware_addr: 0,
    };
    (info, regions)
}

/// Parameters that describe the kernel's x86_64 boot configuration.
#[derive(Clone, Copy)]
pub struct SystemBootConfig<'a> {
    /// Address of the kernel command line in guest memory.
    pub cmdline_addr: GuestAddress,
    /// Command line size, including its null terminator.
    pub cmdline_size: usize,
    /// Optional initrd loaded into guest memory.
    pub initrd: Option<&'a InitrdConfig>,
    /// Whether to use the PVH boot protocol.
    pub pvh: bool,
}

/// Configures the system and should be called once per vm before starting vcpu threads.
///
/// # Arguments
///
/// * `guest_mem` - The memory to be used by the guest.
/// * `boot_config` - The kernel command line, initrd, and boot protocol.
/// * `num_cpus` - Number of virtual CPUs the guest will have.
/// * `ioapic_num_pins` - Number of redirection entries exposed by the active IOAPIC.
#[allow(unused_variables)]
pub fn configure_system(
    guest_mem: &GuestMemoryMmap,
    arch_memory_info: &ArchMemoryInfo,
    boot_config: SystemBootConfig<'_>,
    num_cpus: u8,
    ioapic_num_pins: usize,
) -> super::Result<()> {
    let SystemBootConfig {
        cmdline_addr,
        cmdline_size,
        initrd,
        pvh,
    } = boot_config;
    const KERNEL_BOOT_FLAG_MAGIC: u16 = 0xaa55;
    const KERNEL_HDR_MAGIC: u32 = 0x5372_6448;
    const KERNEL_LOADER_OTHER: u8 = 0xff;
    const KERNEL_MIN_ALIGNMENT_BYTES: u32 = 0x0100_0000; // Must be non-zero.
    let first_addr_past_32bits = GuestAddress(FIRST_ADDR_PAST_32BITS);
    let end_32bit_gap_start = GuestAddress(MMIO_MEM_START);

    let himem_start = GuestAddress(layout::HIMEM_START);

    // Note that this puts the mptable at the last 1k of Linux's 640k base RAM
    #[cfg(not(feature = "tee"))]
    mptable::setup_mptable(guest_mem, num_cpus, ioapic_num_pins).map_err(Error::MpTableSetup)?;

    #[cfg(not(feature = "tee"))]
    if pvh {
        configure_pvh(guest_mem, arch_memory_info, cmdline_addr, initrd)?;
        return Ok(());
    }

    let mut params: BootParamsWrapper = BootParamsWrapper(boot_params::default());

    params.0.hdr.type_of_loader = KERNEL_LOADER_OTHER;
    params.0.hdr.boot_flag = KERNEL_BOOT_FLAG_MAGIC;
    params.0.hdr.header = KERNEL_HDR_MAGIC;
    params.0.hdr.cmd_line_ptr = cmdline_addr.raw_value() as u32;
    params.0.hdr.cmdline_size = cmdline_size as u32;

    params.0.hdr.kernel_alignment = KERNEL_MIN_ALIGNMENT_BYTES;
    if let Some(initrd_config) = initrd {
        params.0.hdr.ramdisk_image = initrd_config.address.raw_value() as u32;
        params.0.hdr.ramdisk_size = initrd_config.size as u32;
    }

    if cfg!(feature = "tdx") {
        // number of 4k pages
        params.0.hdr.syssize = (arch_memory_info.ram_last_addr / 4096) as u32;
        // nuymber of vCPUs
        params.0.hdr.root_flags = num_cpus as u16;

        add_e820_entry(&mut params.0, 0, EBDA_START - 0x10000, E820_RAM)?;
    } else {
        if cfg!(feature = "tee") {
            params.0.hdr.syssize = num_cpus as u32;
        }
        add_e820_entry(&mut params.0, 0, EBDA_START, E820_RAM)?;
    }

    let last_addr = GuestAddress(arch_memory_info.ram_last_addr);
    if last_addr < end_32bit_gap_start {
        add_e820_entry(
            &mut params.0,
            himem_start.raw_value(),
            // it's safe to use unchecked_offset_from because
            // mem_end > himem_start
            last_addr.unchecked_offset_from(himem_start) + 1,
            E820_RAM,
        )?;
    } else {
        add_e820_entry(
            &mut params.0,
            himem_start.raw_value(),
            // it's safe to use unchecked_offset_from because
            // end_32bit_gap_start > himem_start
            end_32bit_gap_start.unchecked_offset_from(himem_start),
            E820_RAM,
        )?;

        if last_addr > first_addr_past_32bits {
            add_e820_entry(
                &mut params.0,
                first_addr_past_32bits.raw_value(),
                // it's safe to use unchecked_offset_from because
                // mem_end > first_addr_past_32bits
                last_addr.unchecked_offset_from(first_addr_past_32bits) + 1,
                E820_RAM,
            )?;
        }
    }

    let zero_page_addr = GuestAddress(layout::ZERO_PAGE_START);
    guest_mem
        .write_obj(params, zero_page_addr)
        .map_err(|_| Error::ZeroPageSetup)?;

    Ok(())
}

#[cfg(not(feature = "tee"))]
fn configure_pvh(
    guest_mem: &GuestMemoryMmap,
    arch_memory_info: &ArchMemoryInfo,
    cmdline_addr: GuestAddress,
    initrd: Option<&InitrdConfig>,
) -> Result<(), Error> {
    const XEN_HVM_START_MAGIC_VALUE: u32 = 0x336e_c578;

    let mut modules = Vec::new();
    if let Some(initrd) = initrd {
        modules.push(PvhModuleEntry {
            paddr: initrd.address.raw_value(),
            size: initrd.size as u64,
            ..Default::default()
        });
    }

    let mut memmap = Vec::new();
    add_pvh_memmap_entry(&mut memmap, 0, mptable::MPTABLE_START, E820_RAM);
    add_pvh_memmap_entry(
        &mut memmap,
        mptable::MPTABLE_START,
        layout::RSDP_ADDR - mptable::MPTABLE_START,
        E820_RESERVED,
    );

    let first_addr_past_32bits = GuestAddress(FIRST_ADDR_PAST_32BITS);
    let end_32bit_gap_start = GuestAddress(MMIO_MEM_START);
    let himem_start = GuestAddress(layout::HIMEM_START);
    let last_addr = GuestAddress(arch_memory_info.ram_last_addr);
    if last_addr < end_32bit_gap_start {
        add_pvh_memmap_entry(
            &mut memmap,
            himem_start.raw_value(),
            last_addr.unchecked_offset_from(himem_start),
            E820_RAM,
        );
    } else {
        add_pvh_memmap_entry(
            &mut memmap,
            himem_start.raw_value(),
            end_32bit_gap_start.unchecked_offset_from(himem_start),
            E820_RAM,
        );
        if last_addr > first_addr_past_32bits {
            add_pvh_memmap_entry(
                &mut memmap,
                first_addr_past_32bits.raw_value(),
                last_addr.unchecked_offset_from(first_addr_past_32bits),
                E820_RAM,
            );
        }
    }

    let start_info = PvhStartInfo {
        magic: XEN_HVM_START_MAGIC_VALUE,
        version: 1,
        nr_modules: modules.len() as u32,
        modlist_paddr: if modules.is_empty() {
            0
        } else {
            layout::MODLIST_START
        },
        cmdline_paddr: cmdline_addr.raw_value(),
        memmap_paddr: layout::MEMMAP_START,
        memmap_entries: memmap.len() as u32,
        ..Default::default()
    };

    guest_mem
        .write_obj(start_info, GuestAddress(layout::PVH_INFO_START))
        .map_err(|_| Error::PvhStartInfoSetup)?;
    for (index, module) in modules.iter().enumerate() {
        let offset = (index * std::mem::size_of::<PvhModuleEntry>()) as u64;
        guest_mem
            .write_obj(*module, GuestAddress(layout::MODLIST_START + offset))
            .map_err(|_| Error::PvhStartInfoSetup)?;
    }
    for (index, entry) in memmap.iter().enumerate() {
        let offset = (index * std::mem::size_of::<PvhMemmapEntry>()) as u64;
        guest_mem
            .write_obj(*entry, GuestAddress(layout::MEMMAP_START + offset))
            .map_err(|_| Error::PvhStartInfoSetup)?;
    }

    Ok(())
}

#[cfg(not(feature = "tee"))]
fn add_pvh_memmap_entry(memmap: &mut Vec<PvhMemmapEntry>, addr: u64, size: u64, type_: u32) {
    memmap.push(PvhMemmapEntry {
        addr,
        size,
        type_,
        reserved: 0,
    });
}

/// Add an e820 region to the e820 map.
/// Returns Ok(()) if successful, or an error if there is no space left in the map.
fn add_e820_entry(
    params: &mut boot_params,
    addr: u64,
    size: u64,
    mem_type: u32,
) -> super::Result<()> {
    if params.e820_entries >= params.e820_map.len() as u8 {
        return Err(Error::E820Configuration);
    }

    params.e820_map[params.e820_entries as usize].addr = addr;
    params.e820_map[params.e820_entries as usize].size = size;
    params.e820_map[params.e820_entries as usize].type_ = mem_type;
    params.e820_entries += 1;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86_64::layout::KVM_IOAPIC_NUM_PINS;
    use arch_gen::x86::bootparam::e820entry;

    const KERNEL_LOAD_ADDR: u64 = 0x0100_0000;
    const KERNEL_SIZE: usize = 0x01E0_0000;

    #[test]
    fn regions_lt_4gb() {
        let (_info, regions) =
            arch_memory_regions(1usize << 29, Some(KERNEL_LOAD_ADDR), KERNEL_SIZE, 0, None);
        assert_eq!(2, regions.len());
        assert_eq!(GuestAddress(0), regions[0].0);
        assert_eq!(KERNEL_LOAD_ADDR as usize, regions[0].1);
        assert_eq!(
            GuestAddress(KERNEL_LOAD_ADDR + KERNEL_SIZE as u64),
            regions[1].0
        );
        assert_eq!(1usize << 29, regions[1].1);
    }

    #[test]
    fn regions_gt_4gb() {
        let (_info, regions) = arch_memory_regions(
            (1usize << 32) + 0x8000,
            Some(KERNEL_LOAD_ADDR),
            KERNEL_SIZE,
            0,
            None,
        );
        assert_eq!(3, regions.len());
        assert_eq!(GuestAddress(0), regions[0].0);
        assert_eq!(KERNEL_LOAD_ADDR as usize, regions[0].1);
        assert_eq!(
            GuestAddress(KERNEL_LOAD_ADDR + KERNEL_SIZE as u64),
            regions[1].0
        );
        assert_eq!(GuestAddress(1u64 << 32), regions[2].0);
    }

    #[test]
    #[cfg(not(feature = "tee"))]
    fn initrd_larger_than_ram_does_not_overflow() {
        let (info, _) = arch_memory_regions(128 << 20, None, 0, 1 << 30, None);
        assert_eq!(info.initrd_addr, 0);
    }

    #[test]
    fn test_system_configuration() {
        let no_vcpus = 4;
        let gm = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let info = ArchMemoryInfo::default();
        let boot_config = SystemBootConfig {
            cmdline_addr: GuestAddress(0),
            cmdline_size: 0,
            initrd: None,
            pvh: false,
        };
        let config_err = configure_system(&gm, &info, boot_config, 1, KVM_IOAPIC_NUM_PINS);
        assert!(config_err.is_err());
        #[cfg(not(feature = "tee"))]
        assert_eq!(
            config_err.unwrap_err(),
            super::Error::MpTableSetup(mptable::Error::NotEnoughMemory)
        );

        // Now assigning some memory that falls before the 32bit memory hole.
        let mem_size = 128 << 20;
        let (arch_mem_info, arch_mem_regions) =
            arch_memory_regions(mem_size, Some(KERNEL_LOAD_ADDR), KERNEL_SIZE, 0, None);
        let gm = GuestMemoryMmap::from_ranges(&arch_mem_regions).unwrap();
        configure_system(
            &gm,
            &arch_mem_info,
            boot_config,
            no_vcpus,
            KVM_IOAPIC_NUM_PINS,
        )
        .unwrap();

        // Now assigning some memory that is equal to the start of the 32bit memory hole.
        let mem_size = 3328 << 20;
        let (arch_mem_info, arch_mem_regions) =
            arch_memory_regions(mem_size, Some(KERNEL_LOAD_ADDR), KERNEL_SIZE, 0, None);
        let gm = GuestMemoryMmap::from_ranges(&arch_mem_regions).unwrap();
        configure_system(
            &gm,
            &arch_mem_info,
            boot_config,
            no_vcpus,
            KVM_IOAPIC_NUM_PINS,
        )
        .unwrap();

        // Now assigning some memory that falls after the 32bit memory hole.
        let mem_size = 3330 << 20;
        let (arch_mem_info, arch_mem_regions) =
            arch_memory_regions(mem_size, Some(KERNEL_LOAD_ADDR), KERNEL_SIZE, 0, None);
        let gm = GuestMemoryMmap::from_ranges(&arch_mem_regions).unwrap();
        configure_system(
            &gm,
            &arch_mem_info,
            boot_config,
            no_vcpus,
            KVM_IOAPIC_NUM_PINS,
        )
        .unwrap();
    }

    #[cfg(not(feature = "tee"))]
    #[test]
    fn test_pvh_system_configuration_writes_boot_info_and_initrd() {
        let memory_size = 128 << 20;
        let guest_mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), memory_size)]).unwrap();
        let arch_memory_info = ArchMemoryInfo {
            ram_last_addr: memory_size as u64,
            ..Default::default()
        };
        let initrd = Some(InitrdConfig {
            address: GuestAddress(0x0200_0000),
            size: 4096,
        });

        configure_system(
            &guest_mem,
            &arch_memory_info,
            SystemBootConfig {
                cmdline_addr: GuestAddress(layout::CMDLINE_START),
                cmdline_size: 12,
                initrd: initrd.as_ref(),
                pvh: true,
            },
            1,
            KVM_IOAPIC_NUM_PINS,
        )
        .unwrap();

        let start_info: PvhStartInfo = guest_mem
            .read_obj(GuestAddress(layout::PVH_INFO_START))
            .unwrap();
        assert_eq!(start_info.magic, 0x336e_c578);
        assert_eq!(start_info.version, 1);
        assert_eq!(start_info.nr_modules, 1);
        assert_eq!(start_info.modlist_paddr, layout::MODLIST_START);
        assert_eq!(start_info.cmdline_paddr, layout::CMDLINE_START);
        assert_eq!(start_info.memmap_paddr, layout::MEMMAP_START);
        assert_eq!(start_info.memmap_entries, 3);

        let module: PvhModuleEntry = guest_mem
            .read_obj(GuestAddress(layout::MODLIST_START))
            .unwrap();
        assert_eq!(module.paddr, 0x0200_0000);
        assert_eq!(module.size, 4096);

        let first_map: PvhMemmapEntry = guest_mem
            .read_obj(GuestAddress(layout::MEMMAP_START))
            .unwrap();
        let second_map: PvhMemmapEntry = guest_mem
            .read_obj(GuestAddress(layout::MEMMAP_START + 24))
            .unwrap();
        let third_map: PvhMemmapEntry = guest_mem
            .read_obj(GuestAddress(layout::MEMMAP_START + 48))
            .unwrap();
        assert_eq!(first_map.addr, 0);
        assert_eq!(first_map.size, mptable::MPTABLE_START);
        assert_eq!(first_map.type_, E820_RAM);
        assert_eq!(second_map.addr, mptable::MPTABLE_START);
        assert_eq!(second_map.type_, E820_RESERVED);
        assert_eq!(third_map.addr, layout::HIMEM_START);
        assert_eq!(
            third_map.addr + third_map.size,
            arch_memory_info.ram_last_addr
        );
        assert_eq!(third_map.type_, E820_RAM);
    }

    #[test]
    fn test_add_e820_entry() {
        let e820_map = [(e820entry {
            addr: 0x1,
            size: 4,
            type_: 1,
        }); 128];

        let expected_params = boot_params {
            e820_map,
            e820_entries: 1,
            ..Default::default()
        };

        let mut params: boot_params = Default::default();
        add_e820_entry(
            &mut params,
            e820_map[0].addr,
            e820_map[0].size,
            e820_map[0].type_,
        )
        .unwrap();
        assert_eq!(
            format!("{:?}", params.e820_map[0]),
            format!("{:?}", expected_params.e820_map[0])
        );
        assert_eq!(params.e820_entries, expected_params.e820_entries);

        // Exercise the scenario where the field storing the length of the e820 entry table is
        // is bigger than the allocated memory.
        params.e820_entries = params.e820_map.len() as u8 + 1;
        assert!(add_e820_entry(
            &mut params,
            e820_map[0].addr,
            e820_map[0].size,
            e820_map[0].type_
        )
        .is_err());
    }
}
