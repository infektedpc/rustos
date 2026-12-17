# RustOS

RustOS is an operating system written in Rust for RISC-V 64 (primary
target; x86_64 as a second build). This repository is a snapshot of the
whole RustOS tree: one directory per tool/crate, plus `rust-init`, the
Linux PID 1 prototype for the Linux-compatible direction.

## Layout

- `rustos-kernel` — the kernel (RISC-V 64 / OpenSBI S-mode, x86_64 second build)
- `rustos-build` — build orchestrator (`rustos-build test`, `rustos-build build`, `rustos-build build --arch all`)
- `rustos-hal`, `rustos-scheduler`, `rustos-memory`, `rustos-drivers`, `rustos-storage`, `rustos-fs`, `rustos-net`, `rustos-ipc`, `rustos-syscall`, `rustos-libc` — kernel-side crates
- `rustos-sh`, `rustos-hello`, `rustos-coreutils`, `rustos-init`, `rustos-compositor`, `rustos-gui`, `rustos-terminal`, `rustos-fb`, `rustos-tty` — userspace and desktop
- `rust-init` — Linux userspace PID 1 prototype (polling + rustix, service supervision, TOML manifests). Linux-targeted; not part of the bare-metal kernel boot.
- `rust-initramfs` — Linux-target initramfs tool: builds and checks the `newc` cpio initramfs (static `/init` + static BusyBox `/bin/sh`) the Linux session stack boots from. Linux-targeted; not part of the bare-metal kernel boot.
- `rustos-bootloader`, `rustos-image`, `rustos-installer`, `rustos-runner`, `rustos-toolchain`, `rustos-users`, `rustos-power`, `rustos-process`, `rustos-interrupts`, `rustos-netapps`, `rustos-nic`, `rustos-nvme`, `rustos-usb` — the rest of the toolset

## State

Snapshot of the round-11 gate tree (rounds 1–11, `BOOT_STARTED` guard,
`tp` restore, `handle_ecall` null-frame fail-safe, net-init stack fix)
plus `rust-init`. Disk images, build outputs, and fix diffs are not
included. This is a flattened snapshot commit; local per-repo history
is not transferred.
