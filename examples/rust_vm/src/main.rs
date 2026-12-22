//! Simple example demonstrating the msb_krun Rust API.
//!
//! Prerequisites:
//! - libkrunfw shared library (set KRUNFW_PATH or install system-wide), or a kernel image file
//!   (set KRUN_KERNEL_PATH: an ELF `vmlinux` on x86_64, a raw `Image` on aarch64 and riscv64)
//! - Optionally an initramfs (set KRUN_INITRAMFS_PATH; on x86_64 only with KRUN_KERNEL_PATH)
//! - A Linux rootfs directory for the guest (set KRUN_ROOTFS_PATH to override rootfs-minimal)
//!
//! On macOS, the binary must be codesigned with the hypervisor entitlement:
//!   cd examples && make rust_vm

#[cfg(not(feature = "tee"))]
use std::path::PathBuf;

use msb_krun::{KernelFormat, Result, VmBuilder};

//--------------------------------------------------------------------------------------------------
// Constants
//--------------------------------------------------------------------------------------------------

const KERNEL_PATH_ENV: &str = "KRUN_KERNEL_PATH";
const INITRAMFS_PATH_ENV: &str = "KRUN_INITRAMFS_PATH";
#[cfg(not(feature = "tee"))]
const ROOTFS_PATH_ENV: &str = "KRUN_ROOTFS_PATH";
#[cfg(not(feature = "tee"))]
const DEFAULT_ROOTFS_DIR: &str = "rootfs-minimal";

//--------------------------------------------------------------------------------------------------
// Functions
//--------------------------------------------------------------------------------------------------

fn main() -> Result<()> {
    env_logger::init();

    #[cfg(not(feature = "tee"))]
    let rootfs_path = rootfs_path();

    #[cfg(not(feature = "tee"))]
    eprintln!("Entering VM (rootfs={})", rootfs_path.display());
    #[cfg(feature = "tee")]
    eprintln!("Entering VM");

    let builder = VmBuilder::new()
        .machine(|m| m.vcpus(2).memory_mib(1024))
        .kernel(|k| {
            let k = match std::env::var_os(KERNEL_PATH_ENV) {
                Some(kernel_path) => k.kernel(kernel_path, kernel_format()),
                None => k.krunfw_path(default_krunfw_path()),
            };
            match std::env::var_os(INITRAMFS_PATH_ENV) {
                Some(initramfs_path) => k.initramfs_path(initramfs_path),
                None => k,
            }
        });

    #[cfg(not(feature = "tee"))]
    let builder = builder.fs(|fs| fs.root(&rootfs_path));

    // A successful enter never returns; only initialization errors reach the caller.
    match builder
        .exec(|e| {
            e.path("/bin/echo")
                .args(["Hello from libkrun VM!"])
                .env("HOME", "/root")
        })
        .on_exit(|exit_code| {
            eprintln!("[on_exit] VM exiting with code {exit_code}");
        })
        .build()?
        .enter()? {}
}

fn default_krunfw_path() -> String {
    std::env::var("KRUNFW_PATH").unwrap_or_else(|_| {
        #[cfg(target_os = "macos")]
        {
            "libkrunfw.5.dylib".to_string()
        }
        #[cfg(target_os = "linux")]
        {
            "libkrunfw.so.5".to_string()
        }
        #[cfg(target_os = "windows")]
        {
            "libkrunfw.dll".to_string()
        }
    })
}

fn kernel_format() -> KernelFormat {
    if cfg!(target_arch = "x86_64") {
        KernelFormat::Elf
    } else {
        KernelFormat::Raw
    }
}

#[cfg(not(feature = "tee"))]
fn rootfs_path() -> PathBuf {
    std::env::var(ROOTFS_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| default_rootfs_path())
}

#[cfg(not(feature = "tee"))]
fn default_rootfs_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(DEFAULT_ROOTFS_DIR)
        .join(std::env::consts::ARCH)
}
