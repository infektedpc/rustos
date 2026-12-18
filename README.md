# RustOS

RustOS is a fusion of Rust and Linux, headed toward an **AI agentic
OS**: a desktop built from web components, hooked into a hardware
services layer, where human and agent work in the same session
through the same capability gate — same desktop in a browser over
the internet or straight on real hardware, Linux underneath for
drivers and networking.

There are **two targets sharing a name**, and they stay separate:

1. **The Linux session stack** (`rust-*` crates) — userspace on a
   Linux kernel: PID 1, seat, compositor, launcher/terminal, hardware
   services, and the tok-ui desktop host. This is the part that boots
   to a GUI today (see *Running it*).
2. **The bare-metal kernel** (`rustos-*` crates) — a from-scratch
   no_std kernel for RISC-V 64 (OpenSBI S-mode; x86_64 second build)
   with its own scheduler, memory, drivers, filesystem, and userspace.
   Linux assumptions (syscalls, DRM, namespaces) do not leak into it.

## Linux session stack

| Crate | What it is |
|---|---|
| `rust-init` | PID 1 supervisor + seat daemon (`rust-seat`) + `initctl`. TOML service manifests, dependency/readiness ordering, restart policies (including one-shot `Never`), devpts/proc/sys/dev mounts, capability fd-passing from the seat. |
| `rust-compositor` | Wayland compositor on DRM/KMS. wgpu backend when a GPU stack exists in the guest, automatic `drm+cpu` software fallback (CPU rasterizer + dumb-buffer scanout) when it doesn't. |
| `rust-shell` | Launcher window: lists supervisor services, Up/Down + Enter to launch, Esc quits. |
| `rust-terminal` | Terminal window running `/bin/sh` in a PTY (devpts), scrollback search, mixed-case font. |
| `rust-files` | File manager window. |
| `rust-initramfs` | Builds/checks/lists the `newc` cpio initramfs the stack boots from; rootfs skeleton + BusyBox fetch scripts. |
| `rust-services` | Hardware services + principal registry: capability-gated files/processes/system/seat over NDJSON, identities with expiry/revoke, approval-card grant flow, hash-chained audit log. See its README. |
| `rust-shell-host` | Host for the tok-ui desktop: frame intake, cursor compositing, DRM scanout, evdev input translation, per-boot token provisioning, runtime spawn/respawn. See its README. |

## Bare-metal kernel tree

- `rustos-kernel` — the kernel; `rustos-build` — build orchestrator
  (`rustos-build test`, `rustos-build build`, `rustos-build build --arch all`)
- `rustos-hal`, `rustos-scheduler`, `rustos-memory`, `rustos-drivers`,
  `rustos-storage`, `rustos-fs`, `rustos-net`, `rustos-ipc`,
  `rustos-syscall`, `rustos-libc` — kernel-side crates
- `rustos-sh`, `rustos-hello`, `rustos-coreutils`, `rustos-init`,
  `rustos-compositor`, `rustos-gui`, `rustos-terminal`, `rustos-fb`,
  `rustos-tty` — bare-metal userspace and desktop
- `rustos-bootloader`, `rustos-image`, `rustos-installer`,
  `rustos-runner`, `rustos-toolchain`, `rustos-users`, `rustos-power`,
  `rustos-process`, `rustos-interrupts`, `rustos-netapps`,
  `rustos-nic`, `rustos-nvme`, `rustos-usb` — the rest of the toolset

## State (2026-12-18)

**Proven on hardware (Joel's box, QEMU):** the Linux session stack
boots to a GUI. Kernel → `rust-init` PID 1 → seat (GPU + input) →
compositor on the `drm+cpu` software backend (640×480) → Wayland →
launcher painted with live service list and clock, keyboard
navigation working; Esc quits the launcher to reveal the terminal,
`echo hi` answers in BusyBox `sh` over PTY/devpts. One hard lesson
baked into both present paths: writing pixels into the dumb buffer
is not enough on virtio-gpu — the framebuffer must be marked dirty
(`DRM_IOCTL_MODE_DIRTYFB`) or the host shows black forever.

**Sandbox-proven, on-box boot pending:** the tok-ui desktop session
(launcher/taskbar/terminal/files components, draggable windows,
approval cards) wired end to end — provision → `rust-services` →
`rust-shell-host` → tok-ui runtime — at 960×640 and 640×480,
including click-Terminal and PTY `echo`. The remaining piece is a
riscv64-linux build of the tok-ui runtime (Tok lane: tokc
riscv64-linux target + tok-js interpreter mode; built locally there,
landing separately). Until that binary is in the rootfs, boot the
launcher session below.

## Running it

The proven path boots the **launcher session** in QEMU. Commands are
the exact ones used on Joel's box; adjust paths to your machine.

### Prerequisites

- QEMU with `qemu-system-riscv64` and GTK display.
- A RISC-V Linux kernel `Image` with DRM + virtio-gpu **built in**
  (not modules — there is no module loading in the initramfs):
  `CONFIG_DRM=y`, `CONFIG_DRM_VIRTIO_GPU=y`,
  `CONFIG_DRM_VIRTIO_GPU_KMS=y`, plus virtio-pci and virtio input.
  On Joel's box:
  `/media/infektedpc/1TB/Workspace/riscvlinux/linux/arch/riscv/boot/Image`.
- The riscv64 musl cross toolchain (static binaries for the guest).
  On Joel's box: `/opt/riscv64-linux-musl-cross`.
- Rust with the `riscv64gc-unknown-linux-musl` target installed.

### 1. Build the session binaries (static, riscv64 musl)

```sh
export PATH=/opt/riscv64-linux-musl-cross/bin:$PATH
cd /path/to/rustos
for c in rust-init rust-compositor rust-shell rust-terminal; do
  (cd $c && CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER=riscv64-linux-musl-gcc \
    RUSTFLAGS="-C target-feature=+crt-static" \
    cargo build --release --target riscv64gc-unknown-linux-musl)
done
```

### 2. Assemble the rootfs and pack the initramfs

Scripts are invoked via `sh` on purpose: snapshot pushes can land
them without the executable bit.

```sh
sh rust-initramfs/scripts/new-rootfs.sh /tmp/rustos-rootfs
cp rust-init/target/riscv64gc-unknown-linux-musl/release/rust-init \
   rust-init/target/riscv64gc-unknown-linux-musl/release/rust-seat \
   rust-init/target/riscv64gc-unknown-linux-musl/release/initctl \
   /tmp/rustos-rootfs/bin/
cp rust-compositor/target/riscv64gc-unknown-linux-musl/release/rust-compositor \
   rust-shell/target/riscv64gc-unknown-linux-musl/release/rust-shell \
   rust-terminal/target/riscv64gc-unknown-linux-musl/release/rust-terminal \
   /tmp/rustos-rootfs/bin/
sh rust-initramfs/scripts/fetch-busybox.sh --target riscv64 \
  --out /tmp/rustos-rootfs/bin/busybox
```

`new-rootfs.sh` installs the **desktop** service manifest by
default. For the launcher session, swap in the launcher manifest:

```sh
cp /tmp/rustos-rootfs/etc/rust-init/services-launcher.toml \
   /tmp/rustos-rootfs/etc/rust-init/services.toml
```

Then validate and pack (`check` warns by name about missing desktop
binaries — expected in the launcher session; a missing or dynamic
`/init` or `/bin/sh` is an error and stops the build):

```sh
cd rust-initramfs
cargo run --release -- check --rootfs /tmp/rustos-rootfs
cargo run --release -- build --rootfs /tmp/rustos-rootfs --out /tmp/initramfs.cpio
cargo run --release -- list --archive /tmp/initramfs.cpio
```

Note: a rootfs under `/tmp` does not survive a reboot. Re-run steps
2–3 after one (the binaries in each crate's `target/` do survive).

### 3. Boot

```sh
qemu-system-riscv64 -machine virt -m 512M \
  -kernel /media/infektedpc/1TB/Workspace/riscvlinux/linux/arch/riscv/boot/Image \
  -initrd /tmp/initramfs.cpio \
  -append "console=ttyS0" \
  -device virtio-gpu-pci \
  -device virtio-keyboard-pci \
  -device virtio-mouse-pci \
  -display gtk -serial stdio
```

Success looks like, in the serial log:

```
[seat] listening on /run/seat.sock, 2 device(s) configured, 2 available
[compositor] real backend failed (no wgpu adapter: ...); falling back to software rendering
[wayland] listening on /run/wayland-0
[compositor] backend drm+cpu up: 640x480
[wayland] mapped window "RustOS Terminal" 640x400 at (0, 40)
[wayland] mapped window "RustOS Launcher" 640x400 at (0, 40)
```

…and the RUSTOS launcher painted in the QEMU window: service list
(seat-manager / compositor / shell / terminal, all RUNNING), clock
ticking. Up/Down move the selection, Enter launches (Enter on an
already-running service is refused, visibly). **Esc quits the
launcher and reveals the terminal** — there is no Alt-Tab or
click-to-raise yet; focus is the topmost window. Type `echo hi`,
get `hi`. Ctrl-C in the host terminal stops QEMU.

The wgpu fallback line is expected in QEMU: the guest has no
Mesa/Vulkan, so no wgpu adapter exists and the CPU backend takes
over. On real hardware with a Mesa stack, the same binary uses the
wgpu backend.

### Desktop session (tok-ui shell)

Boot shape, wired and sandbox-proven; on-box boot waits on the
riscv64-linux tok-ui runtime binary (see *State*):

```
seat-manager   gpu + input0 + input1
provision      one-shot: per-boot token -> /run (hash-only config,
               nothing secret baked into the image)
rust-services  capability gate + principal registry + audit
shell-host     owns scanout + input, spawns/respawns tok-ui-runtime
               at the display's real mode size
```

Rootfs layout: `bin/{rust-init,initctl,rust-seat,rust-services,
rust-shell-host,tok-ui-runtime,busybox}`,
`etc/rust-shell-host/host.toml`,
`usr/share/tok-ui/{shell,demo,prelude.js}`. Assemble with
`sh rust-initramfs/scripts/new-rootfs.sh /tmp/rustos-rootfs <tok-ui-checkout>/runtime`
(keep the desktop `services.toml` — no manifest swap), copy the
static binaries in (add `rust-services` and `rust-shell-host` to the
build loop in step 1), build the runtime with
`tok-ui/runtime/build-riscv.sh` once the Tok stack has landed, copy
it to `bin/tok-ui-runtime`, then check/build/boot as above.

Desktop success lines:

```
[init] provision completed (one-shot)
[shell-host] session provisioned: ...
[shell-host] DRM mode 640x480
[shell-host] runtime spawned pid N at 640x480
[shell-host] runtime hello 640x480
[shell-host] frame N presented
```

…with the desktop painted (launcher, Files, taskbar, cursor
following the mouse); click Terminal, `echo hi` → `hi`. Full detail
in `rust-shell-host/README.md`.

## Known limits

- No Alt-Tab / click-to-raise in the launcher session; focus is the
  topmost window, Esc is the way to the terminal.
- `[seat] warning: VT_GETSTATE on /dev/tty0 failed` in the boot log:
  the guest console is serial (`console=ttyS0`) with no working VT,
  so Ctrl+Alt+Fn session switching is disabled. Harmless in QEMU;
  a kernel VT/console config matter on real hardware.
- Default mode is whatever the connector prefers (640×480 under
  QEMU); the tok-ui shell is cramped at that size.
- wgpu acceleration needs a Mesa/Vulkan stack in the guest; the
  `drm+cpu` software backend is the QEMU path and the fallback.
- Scripts may land mode 644 from snapshot pushes — invoke via `sh`.
- A `/tmp` rootfs/initramfs does not survive a host reboot.
