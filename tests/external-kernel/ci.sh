#!/usr/bin/env bash
# Builds the libkrunfw vmlinux and boots examples/rust_vm with it through KRUN_KERNEL_PATH.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
firmware=$(cd "${EXTERNAL_KERNEL_FIRMWARE_DIR:?set EXTERNAL_KERNEL_FIRMWARE_DIR to a libkrunfw checkout}" && pwd)
kernel=$(sed -n 's/^KERNEL_VERSION = //p' "$firmware/Makefile")

case "${1:-}" in
  build)
    (cd "$firmware" && make -j "$(nproc)" "$kernel/vmlinux")
    # The committed src/devices/init (/init.krun) is an aarch64 binary.
    make -C "$repo" -B init/init
    cargo build --locked --manifest-path "$repo/Cargo.toml" -p rust_vm
    ;;
  run)
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export KRUN_KERNEL_PATH="$firmware/$kernel/vmlinux"
    # The exit status is 0 even after a guest kernel panic, so check the guest console (\r\n lines).
    boot() {
      timeout --kill-after=10s 120s \
        cargo run --locked --manifest-path "$repo/Cargo.toml" -p rust_vm </dev/null 2>&1 | tee "$work/console.log"
      tr -d '\r' <"$work/console.log" | grep -qx "$1"
    }
    boot 'Hello from libkrun VM!'

    rootfs=$repo/examples/rust_vm/rootfs-minimal/x86_64
    printf '#!/bin/busybox sh\necho "Hello from the initramfs!"\n/bin/busybox poweroff -f\n' >"$work/init"
    cat >"$work/initramfs.list" <<LIST
dir /dev 0755 0 0
nod /dev/console 0600 0 0 c 5 1
dir /bin 0755 0 0
dir /lib 0755 0 0
file /bin/busybox $rootfs/bin/busybox 0755 0 0
file /lib/ld-musl-x86_64.so.1 $rootfs/lib/ld-musl-x86_64.so.1 0755 0 0
file /init $work/init 0755 0 0
LIST
    "$firmware/$kernel/usr/gen_init_cpio" "$work/initramfs.list" >"$work/initramfs.cpio"
    # Output before /init.krun reaches the host as `init_or_kernel` error logs.
    KRUN_INITRAMFS_PATH="$work/initramfs.cpio" boot '\[.* ERROR init_or_kernel\] Hello from the initramfs!'
    ;;
  *) echo 'usage: ci.sh build|run' >&2; exit 2 ;;
esac
