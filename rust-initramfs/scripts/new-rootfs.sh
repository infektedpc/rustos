#!/bin/sh
# new-rootfs.sh — create the skeleton RustOS Linux-target rootfs.
#
# Usage: ./scripts/new-rootfs.sh <rootfs-dir> [tok-ui-runtime-dir]
#
# Creates the directory layout, the /init and /bin/sh symlinks,
# and copies in the desktop service manifest + shell-host
# config. With a tok-ui runtime dir argument (the checkout's
# runtime/ folder), also copies the shell components, demo
# files component, and prelude into usr/share/tok-ui/ — the
# layout the host config and runtime expect
# (shell/../demo/files.* resolves inside usr/share/tok-ui).
#
# The static binaries are NOT included — copy them in
# afterwards (desktop session set):
#
#   cp <rust-init static build>  <rootfs-dir>/bin/rust-init
#   cp <initctl rust-seat>       <rootfs-dir>/bin/
#   cp <rust-services>           <rootfs-dir>/bin/
#   cp <rust-shell-host>         <rootfs-dir>/bin/
#   cp <tok-ui runtime>          <rootfs-dir>/bin/tok-ui-runtime
#   ./scripts/fetch-busybox.sh --target riscv64 --out <rootfs-dir>/bin/busybox
#
# No token or services config goes in the image: the
# `provision` one-shot generates them into /run at boot.
#
# Then validate: cargo run -- check --rootfs <rootfs-dir>
# and pack:    cargo run -- build --rootfs <rootfs-dir> --out initramfs.cpio
set -eu

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: $0 <rootfs-dir> [tok-ui-runtime-dir]" >&2
    exit 2
fi

ROOT="$1"
TOK_UI_RUNTIME="${2:-}"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
CRATE_DIR=$(dirname "$SCRIPT_DIR")

mkdir -p "$ROOT/bin" "$ROOT/etc/rust-init" "$ROOT/etc/rust-shell-host" \
    "$ROOT/usr/share/tok-ui/shell" "$ROOT/usr/share/tok-ui/demo" \
    "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/tmp" "$ROOT/run" "$ROOT/root"

cp "$CRATE_DIR/rootfs/etc/rust-init/services.toml" "$ROOT/etc/rust-init/services.toml"
cp "$CRATE_DIR/rootfs/etc/rust-init/services-launcher.toml" "$ROOT/etc/rust-init/services-launcher.toml"
cp "$CRATE_DIR/rootfs/etc/rust-shell-host/host.toml" "$ROOT/etc/rust-shell-host/host.toml"

if [ -n "$TOK_UI_RUNTIME" ]; then
    cp "$TOK_UI_RUNTIME"/shell/*.tui "$TOK_UI_RUNTIME"/shell/*.js "$ROOT/usr/share/tok-ui/shell/"
    cp "$TOK_UI_RUNTIME"/demo/files.tui "$TOK_UI_RUNTIME"/demo/files.js "$ROOT/usr/share/tok-ui/demo/"
    cp "$TOK_UI_RUNTIME/prelude.js" "$ROOT/usr/share/tok-ui/prelude.js"
    echo "tok-ui shell components copied from $TOK_UI_RUNTIME"
else
    echo "note: no tok-ui runtime dir given; usr/share/tok-ui/ is empty"
    echo "      (re-run with the tok-ui checkout's runtime/ dir to fill it)"
fi

# /init is what the kernel execs as PID 1; /bin/sh is what the
# terminal spawns. Both are symlinks so there is one copy of
# each binary to keep static.
ln -sfn bin/rust-init "$ROOT/init"
ln -sfn busybox "$ROOT/bin/sh"

echo "rootfs skeleton created at $ROOT"
echo "next: copy the static binaries into $ROOT/bin/, then:"
echo "  cargo run -- check --rootfs $ROOT"
