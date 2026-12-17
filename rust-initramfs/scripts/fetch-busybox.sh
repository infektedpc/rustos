#!/bin/sh
# fetch-busybox.sh — get a static BusyBox into the rootfs.
#
# Usage:
#   ./scripts/fetch-busybox.sh --target riscv64 --out rootfs/bin/busybox
#   ./scripts/fetch-busybox.sh --target x86_64 --out rootfs/bin/busybox
#   ./scripts/fetch-busybox.sh --target x86_64 --url <url> --out rootfs/bin/busybox
#
# Default (no --url) builds BusyBox 1.37.0 from source:
# downloads the tarball from busybox.net/downloads, runs
# `make defconfig`, enables CONFIG_STATIC, and cross-compiles
# with the musl toolchain for the target. Needs on PATH:
#   riscv64: riscv64-linux-musl-gcc
#   x86_64:  x86_64-linux-musl-gcc
#
# Two BusyBox quirks, both bitten on 2026-12-09:
#   - `make defconfig` prompts interactively for every symbol,
#     so it is run with stdin closed (</dev/null) to take defaults.
#   - BusyBox has no `olddefconfig` target (that is a Linux kernel
#     target); the non-interactive equivalent here is
#     `make silentoldconfig`, also with stdin closed.
#   - BusyBox 1.37.0 defaults SHA1/SHA256_HWACCEL on, but the
#     accelerated code is x86-only assembly (hash_*_hwaccel_x86*.S):
#     on any other arch the build fails in libbb/hash_md5_sha.c
#     with 'sha1_process_block64_shaNI' undeclared, because the
#     declarations are guarded by __i386__/__x86_64__ while the
#     uses are guarded only by the config option. A shell does
#     not need SHA acceleration, so both options are switched
#     off below before silentoldconfig.
#
# --url <url> downloads a static binary from a URL the caller
# supplies (e.g. one picked from busybox.net/downloads/binaries/,
# whose per-version directories hold the static builds) instead
# of building. No download URL is hard-coded here: the exact
# file name in that listing changes per release, so pick it from
# the listing rather than trusting a guessed path. For RISC-V
# there is no official prebuilt in that listing — build from
# source, or use the rCore prebuilts (rcore-os/busybox-prebuilts)
# for that platform.
#
# Either way the result is verified with `file`: it must say
# "statically linked". A dynamic binary is rejected here, and
# again by `rust-initramfs check` — a bare initramfs has no
# loader, so a dynamic /bin/sh cannot exec at boot.
set -eu

TARGET=""
OUT=""
URL=""
VERSION="1.37.0"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --target) TARGET="$2"; shift 2 ;;
        --out) OUT="$2"; shift 2 ;;
        --url) URL="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,32p' "$0"
            exit 0
            ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$TARGET" ] || [ -z "$OUT" ]; then
    echo "usage: $0 --target riscv64|x86_64 --out <path> [--url <prebuilt-url>] [--version $VERSION]" >&2
    exit 2
fi

case "$TARGET" in
    riscv64) CROSS="riscv64-linux-musl-"; ARCH="riscv" ;;
    x86_64) CROSS="x86_64-linux-musl-"; ARCH="x86_64" ;;
    *) echo "unknown target: $TARGET (want riscv64 or x86_64)" >&2; exit 2 ;;
esac

command -v file >/dev/null 2>&1 || { echo "file is required (to verify the binary is static)" >&2; exit 1; }

verify_static() {
    # $1 = path to check. `file` must say "statically linked" or
    # "static-pie linked". Musl toolchains default to PIE, so
    # `-static` produces a static-PIE binary: fully static, no
    # interpreter, and it execs in a bare initramfs just like a
    # plain static binary. (Seen on 2026-12-09: the riscv64 musl
    # build was rejected by the old check even though it was
    # static — `file` reported "static-pie linked".)
    info=$(file -b "$1")
    case "$info" in
        *"statically linked"*|*"static-pie linked"*)
            ;;
        *)
            echo "error: $1 is not statically linked:" >&2
            echo "$info" >&2
            echo "a dynamic BusyBox cannot exec in a bare initramfs" >&2
            exit 1
            ;;
    esac
    chmod 755 "$1"
    echo "static BusyBox installed at $1"
    file "$1"
}

if [ -n "$URL" ]; then
    command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 || { echo "curl or wget is required to download a prebuilt BusyBox" >&2; exit 1; }
    echo "downloading $URL ..."
    if command -v curl >/dev/null 2>&1; then
        curl -fL "$URL" -o "$OUT"
    else
        wget -O "$OUT" "$URL"
    fi
    verify_static "$OUT"
    exit 0
fi

# Build from source.
command -v "${CROSS}gcc" >/dev/null 2>&1 || { echo "error: ${CROSS}gcc not found on PATH (the musl cross toolchain for $TARGET)" >&2; exit 1; }
command -v make >/dev/null 2>&1 || { echo "make is required" >&2; exit 1; }
command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 || { echo "curl or wget is required to fetch the BusyBox source" >&2; exit 1; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT INT TERM
TARBALL="$WORK/busybox-$VERSION.tar.bz2"
URL="https://busybox.net/downloads/busybox-$VERSION.tar.bz2"
echo "downloading $URL ..."
if command -v curl >/dev/null 2>&1; then
    curl -fL "$URL" -o "$TARBALL"
else
    wget -O "$TARBALL" "$URL"
fi
tar -xf "$TARBALL" -C "$WORK"
cd "$WORK/busybox-$VERSION"
# defconfig, then static: the one config change that matters
# for an initramfs (no loader, so the binary must not need one).
# stdin closed: BusyBox defconfig prompts for every symbol, and
# with stdin closed it takes the default for each instead.
make defconfig < /dev/null
if grep -q "^# CONFIG_STATIC is not set" .config; then
    sed -i 's/^# CONFIG_STATIC is not set/CONFIG_STATIC=y/' .config
elif grep -q "^CONFIG_STATIC=n" .config; then
    sed -i 's/^CONFIG_STATIC=n/CONFIG_STATIC=y/' .config
fi
# silentoldconfig (not olddefconfig: BusyBox has no such target —
# `make olddefconfig` fails with "No rule to make target") applies
# the edited .config non-interactively, defaults for anything new.
# SHA HWACCEL off first (see header): its code is x86-only, and
# leaving it on breaks the build on RISC-V with an undeclared
# sha1_process_block64_shaNI error in libbb/hash_md5_sha.c.
sed -i 's/^CONFIG_SHA1_HWACCEL=y/# CONFIG_SHA1_HWACCEL is not set/' .config
sed -i 's/^CONFIG_SHA256_HWACCEL=y/# CONFIG_SHA256_HWACCEL is not set/' .config
make silentoldconfig < /dev/null
make -j"$(nproc 2>/dev/null || echo 4)" ARCH="$ARCH" CROSS_COMPILE="$CROSS"
verify_static "$WORK/busybox-$VERSION/busybox"
cp "$WORK/busybox-$VERSION/busybox" "$OUT"
chmod 755 "$OUT"
echo "static BusyBox installed at $OUT"
