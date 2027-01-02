# rust-initramfs — the RustOS Linux-target initramfs

Builds and checks the initramfs for the **Linux session
stack** of RustOS: a Linux kernel boots, runs `rust-init`
as PID 1 from the initramfs, and `rust-init` supervises the
seat daemon, the compositor, the launcher, and the terminal
— and the terminal runs `/bin/sh` in a pty.

That shell is the whole point of this crate. Until now
there was no initramfs anywhere in this repo: no cpio
writer, no rootfs layout, and no way to tell whether a
rootfs would even boot. The terminal README said the
initramfs "has no shell yet" — this crate is the fix for
that, at least the part that can be built and tested on a
host. The actual BusyBox binary still has to be built or
downloaded on a machine with a cross toolchain (see
below); this crate packs it, and refuses to pack a
dynamically linked one.

## Two targets — read this first

RustOS is two systems sharing a name, and this crate
belongs to only one of them:

- **Linux target (this crate):** Linux kernel + `rust-init`
  + seat + compositor + shell + terminal, booted from this
  initramfs. Linux syscalls, `/proc`, seccomp, DRM — all
  fine here.
- **Bare-metal target (`rustos-kernel`):** no initramfs at
  all. The kernel embeds its userspace ELFs directly
  (`rustos-kernel/build.rs`). Nothing in this crate touches
  it, and no assumption from here leaks into it.

## Rootfs layout

`scripts/new-rootfs.sh <dir>` creates this layout; copy
the static binaries in, then `check` it.

| Path | What it is |
|---|---|
| `init` | Symlink to `bin/rust-init` — the kernel execs `/init` as PID 1 |
| `bin/rust-init` | `rust-init`, static musl build (`-C target-feature=+crt-static`, see `rust-init/README.md`) |
| `bin/busybox` | BusyBox, static build (see below) |
| `bin/sh` | Symlink to `busybox` — the terminal's shell |
| `bin/initctl`, `bin/rust-seat`, `bin/rust-compositor`, `bin/rust-shell`, `bin/rust-terminal` | The rest of the session stack (warnings if missing, not errors) |
| `etc/rust-init/services.toml` | Service manifest (copied from `rust-init/examples/services.toml`; without it `rust-init` falls back to its built-in services) |
| `proc/`, `sys/`, `dev/`, `tmp/` | Mount points — `rust-init` Stage 0 creates them if missing, so they are warnings only |

`/dev/console` is not in the layout: the kernel opens the
console before `/init` runs, and `/dev` itself is a
devtmpfs mounted by `rust-init` Stage 0.

## Getting a static BusyBox

BusyBox is GPL-2.0 software, built from source or taken
as a prebuilt static binary. Two routes, both run on
the development workstation (this sandbox has no cross toolchain and no
network for the download):

**Route 1 — build from source (recommended for RISC-V,
the primary target).** `scripts/fetch-busybox.sh` does
this: it downloads the source tarball from
`busybox.net/downloads`, runs `make defconfig`, enables
`CONFIG_STATIC`, and cross-compiles it.

```bash
# RISC-V 64 (primary target):
./scripts/fetch-busybox.sh --target riscv64 --out rootfs/bin/busybox
# x86_64 (second build):
./scripts/fetch-busybox.sh --target x86_64 --out rootfs/bin/busybox
```

That needs the matching musl cross compiler on `PATH`
(`riscv64-linux-musl-gcc` / `x86_64-linux-musl-gcc`).
The script verifies the result with `file`: it must say
`statically linked`. A dynamically linked BusyBox is
useless here — there is no loader in a bare initramfs —
and `rust-initramfs check` rejects it with the
interpreter path named.

**Route 2 — prebuilt static binary.** BusyBox publishes
static builds at `busybox.net/downloads/binaries/` (the
`latest/` directory, and per-version directories such as
`1.35.0-x86_64-linux-musl/`). Those cover x86; for RISC-V
there is no official prebuilt in that listing, so build
from source, or use the rCore project's prebuilt BusyBox
binaries (`rcore-os/busybox-prebuilts`, built with a musl
toolchain — see its README for the matching platform).
Whichever route, run `check` afterwards: it is the test
that the binary is really static, for the right machine.

## Build / check

```bash
cargo test            # full suite, host
cargo clippy -- -D warnings
cargo fmt --check

# Make a rootfs, copy the static binaries in, validate it:
./scripts/new-rootfs.sh /tmp/rustos-rootfs
cp target/riscv64gc-unknown-linux-musl/release/rust-init /tmp/rustos-rootfs/bin/
./scripts/fetch-busybox.sh --target riscv64 --out /tmp/rustos-rootfs/bin/busybox
cargo run -- check --rootfs /tmp/rustos-rootfs

# Pack it (refuses to build on validation errors):
cargo run -- build --rootfs /tmp/rustos-rootfs --out /tmp/initramfs.cpio

# Inspect or re-check a packed archive:
cargo run -- list --archive /tmp/initramfs.cpio
cargo run -- check --archive /tmp/initramfs.cpio
```

## Validation rules

Errors — the guest fails to boot, or the terminal cannot
spawn a shell:

- `/init` missing, not a file, not executable, not an ELF,
  or dynamically linked (the interpreter is named).
- `/bin/sh` missing, not a file, not executable, not an
  ELF, or dynamically linked. A symlink is followed to its
  target, so `bin/sh -> busybox` checks the BusyBox binary
  itself; a dangling symlink is an error.

Warnings — a service fails to spawn, or a default is used:

- Any of `bin/rust-seat`, `bin/rust-compositor`,
  `bin/rust-shell`, `bin/rust-terminal` missing.
- `etc/rust-init/services.toml` missing (built-in
  services are used instead).
- `proc/`, `sys/`, `dev/`, `tmp/` missing (created at
  boot by `rust-init`).

## Booting it (on-box, QEMU — still owed)

This sandbox has no QEMU, so no boot has been run here.
On the development workstation, with a Linux kernel image for the target:

```bash
# RISC-V 64:
qemu-system-riscv64 -machine virt -m 512M \
  -kernel <linux-Image> -initrd /tmp/initramfs.cpio \
  -append "console=ttyS0" -nographic
# x86_64:
qemu-system-x86_64 -m 512M \
  -kernel <linux-bzImage> -initrd /tmp/initramfs.cpio \
  -append "console=ttyS0" -nographic
```

Expected: `rust-init` prints its boot line, mounts
`/proc` `/sys` `/dev` `/tmp`, starts the seat-manager,
then the compositor, then the shell and the terminal —
and the terminal's window runs `/bin/sh`, so typing
`echo hi` prints `hi`. If the terminal quits instantly,
the shell exited: check `check --archive` first (a
dynamic `/bin/sh` is the usual cause), then the
compositor's Wayland socket.

## Layout

- `src/lib.rs` — cpio writer/parser, rootfs collection,
  ELF static-link check, validation. Std-only.
- `src/main.rs` — the `rust-initramfs` binary:
  `build` / `check` / `list`.
- `tests/cli.rs` — end-to-end CLI tests (check, build,
  list, refusal on an invalid rootfs).
- `scripts/new-rootfs.sh` — create the skeleton layout.
- `scripts/fetch-busybox.sh` — build (or download) a
  static BusyBox into the rootfs.
- `rootfs/etc/rust-init/services.toml` — the manifest the
  skeleton copies in (same as `rust-init`'s example).
- `rootfs/README.md` — the skeleton's own notes.

## What is NOT here

- gzip: the kernel accepts an uncompressed initramfs via
  `-initrd`; `gzip -9 initramfs.cpio` afterwards if size
  matters.
- Device nodes: `/dev` is devtmpfs, mounted by `rust-init`.
- The BusyBox binary itself: it is not in this repo
  (GPL source is fetched at build time by the script).
- Any bare-metal kernel change: the kernel embeds ELFs
  directly and does not read this archive.
