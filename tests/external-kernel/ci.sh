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
    log=$(mktemp)
    KRUN_KERNEL_PATH="$firmware/$kernel/vmlinux" timeout --kill-after=10s 120s \
      cargo run --locked --manifest-path "$repo/Cargo.toml" -p rust_vm </dev/null | tee "$log"
    # The exit status is 0 even after a guest kernel panic, so check the guest console.
    grep -qx 'Hello from libkrun VM!' "$log"
    ;;
  *) echo 'usage: ci.sh build|run' >&2; exit 2 ;;
esac
