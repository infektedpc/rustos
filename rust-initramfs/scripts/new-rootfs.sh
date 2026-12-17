#!/bin/sh
# new-rootfs.sh — create the skeleton RustOS Linux-target rootfs.
#
# Usage: ./scripts/new-rootfs.sh <rootfs-dir>
#
# Creates the directory layout, the /init and /bin/sh symlinks,
# and copies in the service manifest. The static binaries are
# NOT included — copy them in afterwards:
#
#   cp <rust-init static build>  <rootfs-dir>/bin/rust-init
#   ./scripts/fetch-busybox.sh --target riscv64 --out <rootfs-dir>/bin/busybox
#   cp <rust-seat rust-compositor rust-shell rust-terminal> <rootfs-dir>/bin/
#
# Then validate: cargo run -- check --rootfs <rootfs-dir>
# and pack:    cargo run -- build --rootfs <rootfs-dir> --out initramfs.cpio
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <rootfs-dir>" >&2
    exit 2
fi

ROOT="$1"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
CRATE_DIR=$(dirname "$SCRIPT_DIR")

mkdir -p "$ROOT/bin" "$ROOT/etc/rust-init" "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/tmp" "$ROOT/run"

cp "$CRATE_DIR/rootfs/etc/rust-init/services.toml" "$ROOT/etc/rust-init/services.toml"

# /init is what the kernel execs as PID 1; /bin/sh is what the
# terminal spawns. Both are symlinks so there is one copy of
# each binary to keep static.
ln -sfn bin/rust-init "$ROOT/init"
ln -sfn busybox "$ROOT/bin/sh"

echo "rootfs skeleton created at $ROOT"
echo "next: copy the static binaries into $ROOT/bin/, then:"
echo "  cargo run -- check --rootfs $ROOT"
