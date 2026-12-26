// Copyright 2019 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::bit_helper::BitHelper;
use crate::cpu_leaf::*;

// The APIC ID shift in leaf 0xBh specifies the number of bits to shit the x2APIC ID to get a
// unique topology of the next level. This allows 64 logical processors/package.
const LEAFBH_INDEX1_APICID: u32 = 6;

const XTILECFG: u32 = 1 << 17;
const XTILEDATA: u32 = 1 << 18;
const XFEATURE_MASK_XTILE: u32 = XTILECFG | XTILEDATA;
const AMX_FEATURES_EDX: u32 = (1 << 22) | (1 << 24) | (1 << 25);

// Older KVM kernels can expose XTILECFG without XTILEDATA when the latter
// requires an explicit xstate permission. XSETBV requires both bits or neither.
// Do not advertise AMX instructions when their required state is unavailable.
fn mask_incomplete_amx(entries: &mut [kvm_cpuid_entry2]) {
    let xcr0 = entries
        .iter()
        .find(|entry| entry.function == 0xD && entry.index == 0)
        .map_or(0, |entry| {
            (u64::from(entry.edx) << 32) | u64::from(entry.eax)
        });
    let xtile = xcr0 as u32 & XFEATURE_MASK_XTILE;
    if xtile == XFEATURE_MASK_XTILE {
        return;
    }

    // CPUID.0DH:0 ECX is the maximum standard-format XSAVE size. Recompute it
    // from the remaining user-state components when removing XTILE state.
    // KVM updates the current-size EBX fields when setting the vCPU CPUID.
    let remaining = xcr0 & !u64::from(XFEATURE_MASK_XTILE);
    let mut xsave_size = 576; // Legacy region (512 bytes) and XSAVE header (64 bytes).
    if xtile != 0 {
        for entry in entries.iter() {
            if entry.function == 0xD
                && (2..64).contains(&entry.index)
                && remaining & (1u64 << entry.index) != 0
                && entry.ecx & 1 == 0
            {
                xsave_size = xsave_size.max(entry.ebx + entry.eax);
            }
        }
    }

    for entry in entries.iter_mut() {
        match (entry.function, entry.index) {
            (0x7, 0) => entry.edx &= !AMX_FEATURES_EDX,
            (0x7, 1) => {
                entry.eax &= !(1 << 21); // AMX-FP16
                entry.edx &= !(1 << 8); // AMX-COMPLEX
            }
            (0xD, 0) if xtile != 0 => {
                entry.eax &= !XFEATURE_MASK_XTILE;
                entry.ebx = entry.ebx.min(xsave_size);
                entry.ecx = xsave_size;
            }
            (0xD, 17 | 18) | (0x1D | 0x1E, _) => {
                // XTILE state component, tile palette and TMUL information.
                entry.eax = 0;
                entry.ebx = 0;
                entry.ecx = 0;
                entry.edx = 0;
            }
            _ => {}
        }
    }
}

pub fn update_feature_info_entry(
    entry: &mut kvm_cpuid_entry2,
    vm_spec: &VmSpec,
) -> Result<(), Error> {
    use crate::cpu_leaf::leaf_0x1::*;

    common::update_feature_info_entry(entry, vm_spec)?;

    // enable X2APIC bit
    #[cfg(feature = "tdx")]
    if entry.index == 0x1 {
        println!("adjusting 0x1 index feature");
        entry.ecx &= 1 << 21;
    }

    entry.ecx.write_bit(ecx::TSC_DEADLINE_TIMER_BITINDEX, true);

    Ok(())
}

#[cfg(feature = "tdx")]
pub fn update_kvm_features(entry: &mut kvm_cpuid_entry2, _vm_spec: &VmSpec) -> Result<(), Error> {
    // KVM feature bits
    const NOP_IO_RELAY: u32 = 1;
    const PV_UNHALT: u32 = 1;
    const PV_TLB_FLUSH: u32 = 9;
    const PV_SEND_IPI: u32 = 11;
    const POLL_CONTROL: u32 = 12;
    const PV_SCHED_YIELD: u32 = 13;
    const MSI_EXT_DEST_ID: u32 = 15;

    // These features are not supported by TDX
    entry.eax &= (1 << NOP_IO_RELAY)
        | (1 << PV_UNHALT)
        | (1 << PV_TLB_FLUSH)
        | (1 << PV_SEND_IPI)
        | (1 << POLL_CONTROL)
        | (1 << PV_SCHED_YIELD)
        | (1 << MSI_EXT_DEST_ID);
    Ok(())
}

#[cfg(feature = "tdx")]
pub fn update_0xd_for_tdx(entry: &mut kvm_cpuid_entry2, _vm_spec: &VmSpec) -> Result<(), Error> {
    if entry.function == 0xD && entry.index == 1 {
        entry.ecx &= !(1 << 15);
        const XFEATURE_MASK_CET: u32 = (1 << 11) | (1 << 12);
        if entry.ecx & XFEATURE_MASK_CET > 0 {
            entry.ecx |= XFEATURE_MASK_CET;
        }
    }

    Ok(())
}

fn update_deterministic_cache_entry(
    entry: &mut kvm_cpuid_entry2,
    vm_spec: &VmSpec,
) -> Result<(), Error> {
    use crate::cpu_leaf::leaf_0x4::*;

    common::update_cache_parameters_entry(entry, vm_spec)?;

    // Put all the cores in the same socket
    entry.eax.write_bits_in_range(
        &eax::MAX_CORES_PER_PACKAGE_BITRANGE,
        u32::from(vm_spec.cpu_count - 1),
    );

    Ok(())
}

fn update_power_management_entry(
    entry: &mut kvm_cpuid_entry2,
    _vm_spec: &VmSpec,
) -> Result<(), Error> {
    use crate::cpu_leaf::leaf_0x6::*;

    entry.eax.write_bit(eax::TURBO_BOOST_BITINDEX, false);
    // Clear X86 EPB feature. No frequency selection in the hypervisor.
    entry.ecx.write_bit(ecx::EPB_BITINDEX, false);

    Ok(())
}

fn update_perf_mon_entry(entry: &mut kvm_cpuid_entry2, _vm_spec: &VmSpec) -> Result<(), Error> {
    // Architectural Performance Monitor Leaf
    // Disable PMU
    entry.eax = 0;
    entry.ebx = 0;
    entry.ecx = 0;
    entry.edx = 0;

    Ok(())
}

fn update_extended_cache_topology_entry(
    entry: &mut kvm_cpuid_entry2,
    vm_spec: &VmSpec,
) -> Result<(), Error> {
    use crate::cpu_leaf::leaf_0xb::*;

    //reset eax, ebx, ecx
    entry.eax = 0_u32;
    entry.ebx = 0_u32;
    entry.ecx = 0_u32;
    // EDX bits 31..0 contain x2APIC ID of current logical processor
    // x2APIC increases the size of the APIC ID from 8 bits to 32 bits
    entry.edx = u32::from(vm_spec.cpu_id);
    match entry.index {
        // Thread Level Topology; index = 0
        0 => {
            // To get the next level APIC ID, shift right with at most 1 because we have
            // maximum 2 hyperthreads per core that can be represented by 1 bit.
            entry.eax.write_bits_in_range(
                &eax::APICID_BITRANGE,
                (vm_spec.cpu_count > 1 && vm_spec.ht_enabled) as u32,
            );
            // When cpu_count == 1 or HT is disabled, there is 1 logical core at this level
            // Otherwise there are 2
            entry.ebx.write_bits_in_range(
                &ebx::NUM_LOGICAL_PROCESSORS_BITRANGE,
                1 + (vm_spec.cpu_count > 1 && vm_spec.ht_enabled) as u32,
            );

            entry.ecx.write_bits_in_range(&ecx::LEVEL_TYPE_BITRANGE, {
                if vm_spec.cpu_count == 1 {
                    // There are no hyperthreads for 1 VCPU, set the level type = 2 (Core)
                    LEVEL_TYPE_CORE
                } else {
                    LEVEL_TYPE_THREAD
                }
            });
        }
        // Core Level Processor Topology; index = 1
        1 => {
            entry
                .eax
                .write_bits_in_range(&eax::APICID_BITRANGE, LEAFBH_INDEX1_APICID);
            entry
                .ecx
                .write_bits_in_range(&ecx::LEVEL_NUMBER_BITRANGE, entry.index);
            if vm_spec.cpu_count == 1 {
                // For 1 vCPU, this level is invalid
                entry
                    .ecx
                    .write_bits_in_range(&ecx::LEVEL_TYPE_BITRANGE, LEVEL_TYPE_INVALID);
            } else {
                entry.ebx.write_bits_in_range(
                    &ebx::NUM_LOGICAL_PROCESSORS_BITRANGE,
                    u32::from(vm_spec.cpu_count),
                );
                entry
                    .ecx
                    .write_bits_in_range(&ecx::LEVEL_TYPE_BITRANGE, LEVEL_TYPE_CORE);
            }
        }
        // Core Level Processor Topology; index >=2
        // No other levels available; This should already be set to correctly,
        // and it is added here as a "re-enforcement" in case we run on
        // different hardware
        level => {
            entry.ecx = level;
        }
    }

    Ok(())
}

pub struct IntelCpuidTransformer {}

impl CpuidTransformer for IntelCpuidTransformer {
    fn process_cpuid(&self, cpuid: &mut CpuId, vm_spec: &VmSpec) -> Result<(), Error> {
        mask_incomplete_amx(cpuid.as_mut_slice());
        self.process_entries(cpuid, vm_spec)
    }

    fn entry_transformer_fn(&self, entry: &mut kvm_cpuid_entry2) -> Option<EntryTransformerFn> {
        match entry.function {
            leaf_0x1::LEAF_NUM => Some(intel::update_feature_info_entry),
            leaf_0x4::LEAF_NUM => Some(intel::update_deterministic_cache_entry),
            leaf_0x6::LEAF_NUM => Some(intel::update_power_management_entry),
            leaf_0xa::LEAF_NUM => Some(intel::update_perf_mon_entry),
            leaf_0xb::LEAF_NUM => Some(intel::update_extended_cache_topology_entry),
            #[cfg(feature = "tdx")]
            leaf_0xd::LEAF_NUM => Some(intel::update_0xd_for_tdx),
            #[cfg(feature = "tdx")]
            0x4000_0001 => Some(intel::update_kvm_features),
            0x8000_0002..=0x8000_0004 => Some(common::update_brand_string_entry),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu_leaf::leaf_0xb::LEVEL_TYPE_CORE;
    use crate::cpu_leaf::leaf_0xb::LEVEL_TYPE_INVALID;
    use crate::cpu_leaf::leaf_0xb::LEVEL_TYPE_THREAD;
    use crate::transformer::VmSpec;
    use kvm_bindings::kvm_cpuid_entry2;

    #[test]
    fn test_mask_incomplete_amx() {
        const OTHER_EDX: u32 = 1 << 10;
        const OTHER_EAX: u32 = 1 << 4;
        const OTHER_XCR0: u32 = 7;
        for xtile in [0, XTILECFG, XTILEDATA, XFEATURE_MASK_XTILE] {
            let size = if xtile & XTILEDATA != 0 {
                9088
            } else if xtile & XTILECFG != 0 {
                896
            } else {
                832
            };
            let mut cpuid = CpuId::new(8).unwrap();
            let entries = cpuid.as_mut_slice();
            entries[0] = kvm_cpuid_entry2 {
                function: 0x7,
                edx: OTHER_EDX | AMX_FEATURES_EDX,
                ..Default::default()
            };
            entries[1] = kvm_cpuid_entry2 {
                function: 0x7,
                index: 1,
                eax: OTHER_EAX | (1 << 21),
                edx: 1 << 8,
                ..Default::default()
            };
            entries[2] = kvm_cpuid_entry2 {
                function: 0xD,
                eax: OTHER_XCR0 | xtile,
                ebx: size,
                ecx: size,
                ..Default::default()
            };
            entries[3] = kvm_cpuid_entry2 {
                function: 0xD,
                index: 2,
                eax: 256,
                ebx: 576,
                ..Default::default()
            };
            entries[4] = kvm_cpuid_entry2 {
                function: 0xD,
                index: 17,
                eax: 64,
                ebx: 832,
                ..Default::default()
            };
            entries[5] = kvm_cpuid_entry2 {
                function: 0xD,
                index: 18,
                eax: 8192,
                ebx: 896,
                ..Default::default()
            };
            entries[6] = kvm_cpuid_entry2 {
                function: 0x1D,
                eax: 1,
                ..Default::default()
            };
            entries[7] = kvm_cpuid_entry2 {
                function: 0x1E,
                ebx: 1,
                ..Default::default()
            };

            let vm_spec = VmSpec::new(0, 1, false).unwrap();
            IntelCpuidTransformer {}
                .process_cpuid(&mut cpuid, &vm_spec)
                .unwrap();
            let entries = cpuid.as_slice();
            assert_eq!((entries[3].eax, entries[3].ebx), (256, 576));
            if xtile == XFEATURE_MASK_XTILE {
                assert_eq!(entries[0].edx, OTHER_EDX | AMX_FEATURES_EDX);
                assert_eq!(entries[1].eax, OTHER_EAX | (1 << 21));
                assert_eq!(entries[1].edx, 1 << 8);
                assert_eq!(entries[2].eax, OTHER_XCR0 | xtile);
                assert_eq!((entries[2].ebx, entries[2].ecx), (size, size));
                assert_eq!(entries[4].eax, 64);
                assert_eq!(entries[5].eax, 8192);
                assert_eq!(entries[6].eax, 1);
                assert_eq!(entries[7].ebx, 1);
            } else {
                assert_eq!(entries[0].edx, OTHER_EDX);
                assert_eq!(entries[1].eax, OTHER_EAX);
                assert_eq!(entries[1].edx, 0);
                assert_eq!(entries[2].eax, OTHER_XCR0);
                assert_eq!((entries[2].ebx, entries[2].ecx), (832, 832));
                for entry in &entries[4..] {
                    assert_eq!((entry.eax, entry.ebx, entry.ecx, entry.edx), (0, 0, 0, 0));
                }
            }
        }
    }

    #[test]
    fn test_amx_xtilecfg_only_regression() {
        let mut entries = [
            kvm_cpuid_entry2 {
                function: 0x7,
                edx: 0xafc14410,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                eax: 0x202e7,
                ecx: 2816,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 2,
                eax: 256,
                ebx: 576,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 5,
                eax: 64,
                ebx: 1088,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 6,
                eax: 512,
                ebx: 1152,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 7,
                eax: 1024,
                ebx: 1664,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 9,
                eax: 8,
                ebx: 2688,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                index: 17,
                eax: 64,
                ebx: 2752,
                ..Default::default()
            },
        ];
        mask_incomplete_amx(&mut entries);
        assert_eq!(entries[0].edx, 0xac814410);
        assert_eq!(entries[1].eax, 0x2e7);
        assert_eq!(entries[1].ecx, 2696);
        assert_eq!((entries[7].eax, entries[7].ebx), (0, 0));
    }

    #[test]
    fn test_non_amx_cpuid_is_unchanged() {
        let mut entries = [
            kvm_cpuid_entry2 {
                function: 0x7,
                edx: 1 << 10,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: 0xD,
                eax: 7,
                ebx: 576,
                ecx: 832,
                ..Default::default()
            },
        ];
        mask_incomplete_amx(&mut entries);
        assert_eq!(entries[0].edx, 1 << 10);
        assert_eq!(
            (entries[1].eax, entries[1].ebx, entries[1].ecx),
            (7, 576, 832)
        );
    }

    #[test]
    fn test_update_feature_info_entry() {
        use crate::cpu_leaf::leaf_0x1::*;

        let vm_spec = VmSpec::new(0, 1, false).expect("Error creating vm_spec");
        let mut entry = kvm_cpuid_entry2 {
            function: leaf_0x1::LEAF_NUM,
            index: 0,
            flags: 0,
            eax: 0,
            ebx: 0,
            ecx: 0,
            edx: 0,
            padding: [0, 0, 0],
        };

        assert!(update_feature_info_entry(&mut entry, &vm_spec).is_ok());

        assert!(entry.ecx.read_bit(ecx::TSC_DEADLINE_TIMER_BITINDEX));
    }

    #[test]
    fn test_update_perf_mon_entry() {
        let vm_spec = VmSpec::new(0, 1, false).expect("Error creating vm_spec");
        let mut entry = kvm_cpuid_entry2 {
            function: leaf_0xa::LEAF_NUM,
            index: 0,
            flags: 0,
            eax: 1,
            ebx: 1,
            ecx: 1,
            edx: 1,
            padding: [0, 0, 0],
        };

        assert!(update_perf_mon_entry(&mut entry, &vm_spec).is_ok());

        assert_eq!(entry.eax, 0);
        assert_eq!(entry.ebx, 0);
        assert_eq!(entry.ecx, 0);
        assert_eq!(entry.edx, 0);
    }

    fn check_update_deterministic_cache_entry(
        cpu_count: u8,
        ht_enabled: bool,
        cache_level: u32,
        expected_max_cores_per_package: u32,
    ) {
        use crate::cpu_leaf::leaf_0x4::*;

        let vm_spec = VmSpec::new(0, cpu_count, ht_enabled).expect("Error creating vm_spec");
        let mut entry = kvm_cpuid_entry2 {
            function: 0x0,
            index: 0,
            flags: 0,
            eax: *(0_u32).write_bits_in_range(&eax::CACHE_LEVEL_BITRANGE, cache_level),
            ebx: 0,
            ecx: 0,
            edx: 0,
            padding: [0, 0, 0],
        };

        assert!(update_deterministic_cache_entry(&mut entry, &vm_spec).is_ok());

        assert!(
            entry
                .eax
                .read_bits_in_range(&eax::MAX_CORES_PER_PACKAGE_BITRANGE)
                == expected_max_cores_per_package
        );
    }

    fn check_update_extended_cache_topology_entry(
        cpu_count: u8,
        ht_enabled: bool,
        index: u32,
        expected_apicid: u32,
        expected_num_logical_processors: u32,
        expected_level_type: u32,
    ) {
        use crate::cpu_leaf::leaf_0xb::*;

        let vm_spec = VmSpec::new(0, cpu_count, ht_enabled).expect("Error creating vm_spec");
        let mut entry = kvm_cpuid_entry2 {
            function: 0x0,
            index,
            flags: 0,
            eax: 0,
            ebx: 0,
            ecx: 0,
            edx: 0,
            padding: [0, 0, 0],
        };

        assert!(update_extended_cache_topology_entry(&mut entry, &vm_spec).is_ok());

        assert!(entry.eax.read_bits_in_range(&eax::APICID_BITRANGE) == expected_apicid);
        assert!(
            entry
                .ebx
                .read_bits_in_range(&ebx::NUM_LOGICAL_PROCESSORS_BITRANGE)
                == expected_num_logical_processors
        );
        assert!(entry.ecx.read_bits_in_range(&ecx::LEVEL_TYPE_BITRANGE) == expected_level_type);
        assert!(entry.ecx.read_bits_in_range(&ecx::LEVEL_NUMBER_BITRANGE) == index);
    }

    #[test]
    fn test_1vcpu_ht_off() {
        // test update_deterministic_cache_entry
        // test L1
        check_update_deterministic_cache_entry(1, false, 1, 0);
        // test L2
        check_update_deterministic_cache_entry(1, false, 2, 0);
        // test L3
        check_update_deterministic_cache_entry(1, false, 3, 0);

        // test update_extended_cache_topology_entry
        // index 0
        check_update_extended_cache_topology_entry(1, false, 0, 0, 1, LEVEL_TYPE_CORE);
        // index 1
        check_update_extended_cache_topology_entry(
            1,
            false,
            1,
            LEAFBH_INDEX1_APICID,
            0,
            LEVEL_TYPE_INVALID,
        );
    }

    #[test]
    fn test_1vcpu_ht_on() {
        // test update_deterministic_cache_entry
        // test L1
        check_update_deterministic_cache_entry(1, true, 1, 0);
        // test L2
        check_update_deterministic_cache_entry(1, true, 2, 0);
        // test L3
        check_update_deterministic_cache_entry(1, true, 3, 0);

        // test update_extended_cache_topology_entry
        // index 0
        check_update_extended_cache_topology_entry(1, true, 0, 0, 1, LEVEL_TYPE_CORE);
        // index 1
        check_update_extended_cache_topology_entry(
            1,
            true,
            1,
            LEAFBH_INDEX1_APICID,
            0,
            LEVEL_TYPE_INVALID,
        );
    }

    #[test]
    fn test_2vcpu_ht_off() {
        // test update_deterministic_cache_entry
        // test L1
        check_update_deterministic_cache_entry(2, false, 1, 1);
        // test L2
        check_update_deterministic_cache_entry(2, false, 2, 1);
        // test L3
        check_update_deterministic_cache_entry(2, false, 3, 1);

        // test update_extended_cache_topology_entry
        // index 0
        check_update_extended_cache_topology_entry(2, false, 0, 0, 1, LEVEL_TYPE_THREAD);
        // index 1
        check_update_extended_cache_topology_entry(
            2,
            false,
            1,
            LEAFBH_INDEX1_APICID,
            2,
            LEVEL_TYPE_CORE,
        );
    }

    #[test]
    fn test_2vcpu_ht_on() {
        // test update_deterministic_cache_entry
        // test L1
        check_update_deterministic_cache_entry(2, true, 1, 1);
        // test L2
        check_update_deterministic_cache_entry(2, true, 2, 1);
        // test L3
        check_update_deterministic_cache_entry(2, true, 3, 1);

        // test update_extended_cache_topology_entry
        // index 0
        check_update_extended_cache_topology_entry(2, true, 0, 1, 2, LEVEL_TYPE_THREAD);
        // index 1
        check_update_extended_cache_topology_entry(
            2,
            true,
            1,
            LEAFBH_INDEX1_APICID,
            2,
            LEVEL_TYPE_CORE,
        );
    }
}
