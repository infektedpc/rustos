# RustOS

An AI-agentic desktop operating system in Rust: Linux session stack
and bare-metal kernel.

[![Licence: GPL-3.0-or-later](https://img.shields.io/badge/licence-GPL--3.0--or--later-blue.svg)](LICENSE)

## Overview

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
   to a GUI today (see *Usage / quick start*).
2. **The bare-metal kernel** (`rustos-*` crates) — a from-scratch
   no_std kernel for RISC-V 64 (OpenSBI S-mode; x86_64 second build)
   with its own scheduler, memory, drivers, filesystem, and userspace.
   Linux assumptions (syscalls, DRM, namespaces) do not leak into it.

## Features

- Linux session stack: PID 1 supervisor, seat daemon, Wayland
  compositor (wgpu with software fallback), launcher, terminal,
  and file manager windows.
- Capability-gated hardware services: principal registry, approval
  cards for grant requests, hash-chained audit log.
- tok-ui desktop host: frame intake, cursor compositing, DRM
  scanout, evdev input translation, per-boot token provisioning.
- Bare-metal no_std kernel for RISC-V 64 (x86_64 second build):
  scheduler, memory, drivers, filesystem, IPC, and userspace
  shell, compositor, terminal, and coreutils.
- Build tooling: image builder, installer, QEMU runner, toolchain
  checker, and initramfs builder/validator.

## Status

State as of 2026-12-18.

**Proven on hardware (the development workstation, QEMU):** the Linux session stack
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
including click-Terminal and PTY `echo`. The riscv64-linux build of
the tok-ui runtime has since landed in the Tok lane (tokc
riscv64-linux target, tok-js interpreter mode on RISC-V, and
`tok-ui/runtime/build-riscv.sh` producing a static `tok-ui-runtime`
binary — all pushed 2026-12-18). What remains is the on-box proof:
build that binary on the development workstation, pack it into the rootfs, and boot.
Until that photo exists, the launcher session below is the proven
path.

## Architecture

### Linux session stack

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

### Bare-metal kernel tree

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

## Usage / quick start

There are two sessions you can boot, both from the same initramfs
machinery:

- **Launcher session** — compositor + launcher + terminal. This is
  the proven path: it booted to a GUI in QEMU on the development workstation on
  2026-12-18. Start here.
- **Desktop session** — the tok-ui mockup desktop (launcher, taskbar,
  terminal, files, draggable windows) hosted by `rust-shell-host`.
  Wired and sandbox-proven; the riscv64-linux tok-ui runtime build
  has landed, so the guide below can be followed now — the on-box
  boot itself is the proof still owed (see *State* above).

The shape of every boot is the same: build static riscv64 binaries
on the host, assemble a rootfs directory, pack it into an initramfs,
and boot a RISC-V Linux kernel with that initramfs in QEMU. The
kernel unpacks the initramfs, runs `/init` (which is `rust-init`) as
PID 1, and `rust-init` starts the session services from a TOML
manifest. Nothing is installed anywhere; the whole system is the
kernel image plus one `.cpio` file.

Paths below use a reference home-directory layout. If you are on
another machine, substitute your kernel image, toolchain, and
checkout paths — everything else is identical.

### Prerequisites, and how to check each one

You need four things on the host. Check all four before building;
each check is read-only.

**1. QEMU with the RISC-V system emulator and a GTK display.**

```sh
which qemu-system-riscv64
qemu-system-riscv64 --version
```

Success: a path and a version line. If `which` prints nothing, QEMU
is not installed or not on `PATH` — install your distro's
`qemu-system-riscv` (name varies) package first.

**2. A RISC-V Linux kernel image with the graphics stack built in.**

The guest has no module loading — there is nothing in the initramfs
to load modules with — so DRM and the virtio-gpu driver must be
compiled into the kernel itself (`=y`, not `=m`):

- `CONFIG_DRM=y`
- `CONFIG_DRM_VIRTIO_GPU=y`
- `CONFIG_DRM_VIRTIO_GPU_KMS=y`
- plus virtio-pci and virtio input support

In the reference layout the kernel tree and image are:

```
~/Workspace/riscvlinux/linux/
~/Workspace/riscvlinux/linux/arch/riscv/boot/Image
```

Check the image exists and the config symbols are built in:

```sh
ls -la ~/Workspace/riscvlinux/linux/arch/riscv/boot/Image
grep -E 'CONFIG_DRM=|CONFIG_DRM_VIRTIO_GPU=|CONFIG_DRM_VIRTIO_GPU_KMS=' \
  ~/Workspace/riscvlinux/linux/.config
```

Success: the `Image` file listed (tens of MB), and all three
symbols showing `=y`. If any shows `=m`, the GPU will appear in the
guest with no driver and no `/dev/dri/card0` — that is exactly what
happened on the first boot attempt. Fix by setting the symbols to
`y` in the kernel config and rebuilding the kernel image. If you
have no kernel tree, any riscv64 `Image` with those symbols built
in works.

**3. The riscv64 musl cross toolchain.**

Guest binaries are built static against musl so the initramfs needs
no dynamic loader. In the reference layout the toolchain lives at
`/opt/riscv64-linux-musl-cross`. It is added to `PATH` in
`~/.bashrc`, but a terminal opened before that line was added will
not have it — this has bitten before. In the terminal you will
build in, run:

```sh
export PATH=/opt/riscv64-linux-musl-cross/bin:$PATH
which riscv64-linux-musl-gcc
```

Success: `/opt/riscv64-linux-musl-cross/bin/riscv64-linux-musl-gcc`.
If `which` prints nothing, the toolchain is not at that path on
this machine; find or install a riscv64 musl cross toolchain and
export its `bin/` directory instead. Keep using the same terminal
for the rest of the guide, or re-run the export in each new one.

**4. Rust with the riscv64 musl target.**

```sh
rustup target list --installed | grep riscv64gc-unknown-linux-musl
```

Success: the target name printed. If not:

```sh
rustup target add riscv64gc-unknown-linux-musl
```

### Step 1: Get the code

In the reference layout the checkout is
`~/Workspace/rustos`. Pull the latest:

```sh
cd ~/Workspace/rustos
git pull
git log --oneline -1
```

On a fresh machine, clone `infektedpc/rustos` from GitHub and `cd`
into it instead. Either way, every command from here on runs from
the repo root unless the step says otherwise. One warning from
experience: files sent through chat land on the sender's device,
not on this box — if a step expects a file, check it is actually
here with `ls` before assuming a download arrived.

### Step 2: Build the session binaries (static, riscv64 musl)

Four crates make the launcher session: `rust-init` (which also
produces the `rust-seat` daemon and the `initctl` client),
`rust-compositor`, `rust-shell`, and `rust-terminal`. Build all
four with one loop:

```sh
export PATH=/opt/riscv64-linux-musl-cross/bin:$PATH
cd ~/Workspace/rustos
for c in rust-init rust-compositor rust-shell rust-terminal; do echo "== $c"; (cd $c && CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER=riscv64-linux-musl-gcc RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target riscv64gc-unknown-linux-musl) || break; done; echo BUILD_DONE
```

What the incantation means, in plain words: build for
`riscv64gc-unknown-linux-musl`, link with the musl cross gcc, and
`+crt-static` makes the result a fully static binary with no
dynamic loader dependency — the only kind that can run in a bare
initramfs.

This takes a few minutes the first time (dependencies compile from
scratch); later builds are incremental. Success is `BUILD_DONE` as
the last line with no `error` above it. Each crate's binaries land
in `<crate>/target/riscv64gc-unknown-linux-musl/release/`. Note
that `rust-seat` and `initctl` live in **rust-init's** target
folder, not their own — they are extra binaries of the `rust-init`
crate, and they are the two easiest to forget when copying.

If it fails: `linker ... not found` or `riscv64-linux-musl-gcc: No
such file` means the toolchain is not on `PATH` in this terminal
(re-run the export from prerequisite 3). `can't find crate` /
target errors usually mean the rustup target from prerequisite 4
is missing. The loop stops at the first failing crate (`|| break`),
so fix that crate's error and re-run the whole loop; finished
crates rebuild instantly.

### Step 3: Assemble the rootfs

The rootfs is just a directory that will become the guest's `/`.
A script creates the skeleton — `bin/`, `etc/rust-init/`,
`etc/rust-shell-host/`, `usr/share/tok-ui/`, the mount points
`proc/ sys/ dev/ tmp/ run/ root/`, the `/init` symlink to
`bin/rust-init`, the `/bin/sh` symlink to `busybox`, and copies of
both service manifests and the shell-host config:

```sh
sh rust-initramfs/scripts/new-rootfs.sh /tmp/rustos-rootfs
```

Two things to know. First, scripts are invoked via `sh` on purpose:
snapshot pushes can land them without the executable bit (mode
644), so `./script.sh` can fail with `Permission denied` while
`sh script.sh` always works. Second, the script prints
`note: no tok-ui runtime dir given; usr/share/tok-ui/ is empty` —
expected for the launcher session; the desktop session passes a
second argument (below).

Now copy the six binaries in:

```sh
cp rust-init/target/riscv64gc-unknown-linux-musl/release/rust-init rust-init/target/riscv64gc-unknown-linux-musl/release/rust-seat rust-init/target/riscv64gc-unknown-linux-musl/release/initctl /tmp/rustos-rootfs/bin/
cp rust-compositor/target/riscv64gc-unknown-linux-musl/release/rust-compositor rust-shell/target/riscv64gc-unknown-linux-musl/release/rust-shell rust-terminal/target/riscv64gc-unknown-linux-musl/release/rust-terminal /tmp/rustos-rootfs/bin/
```

Then BusyBox, which provides `/bin/sh` for the terminal. The fetch
script downloads the BusyBox 1.37.0 source and cross-compiles it
static (needs `make` and `curl` or `wget` on the host, and the
musl toolchain on `PATH`):

```sh
sh rust-initramfs/scripts/fetch-busybox.sh --target riscv64 --out /tmp/rustos-rootfs/bin/busybox
```

This takes a bit and prints a wall of config prompts as it
configures — that is normal, the script answers them with defaults
(stdin closed). Success is the last line:
`static BusyBox installed at /tmp/rustos-rootfs/bin/busybox`.

Last, pick the session manifest. `new-rootfs.sh` installs the
**desktop** manifest as `etc/rust-init/services.toml` by default,
because the desktop is where this is headed — but the proven boot
today is the launcher session, so swap its manifest in:

```sh
cp /tmp/rustos-rootfs/etc/rust-init/services-launcher.toml /tmp/rustos-rootfs/etc/rust-init/services.toml
```

The launcher manifest starts four services: `seat-manager`
(`rust-seat`, opens the GPU and input devices), `compositor`
(after the seat, receives the GPU/input fds from it), `shell` (the
launcher window), and `terminal`. Forgetting the swap means
`rust-init` tries to start the desktop services (`provision`,
`rust-services`, `shell-host`) whose binaries are not in this
rootfs — visible in the boot log as services failing to spawn.

### Step 4: Validate and pack the initramfs

`rust-initramfs` checks the rootfs before packing. The hard
requirements are `/init` and `/bin/sh`: both must exist, resolve,
be executable, and be **static** ELFs — a bare initramfs has no
dynamic loader, so a dynamic binary simply cannot exec. Everything
else (desktop binaries, manifests, mount dirs) is a warning by
name, not an error.

```sh
cd rust-initramfs
cargo run --release -- check --rootfs /tmp/rustos-rootfs
cargo run --release -- build --rootfs /tmp/rustos-rootfs --out /tmp/initramfs.cpio
cargo run --release -- list --archive /tmp/initramfs.cpio
cd ..
```

Expected output shape:

- `check` prints `ok: /tmp/rustos-rootfs is a valid initramfs
  rootfs`. Warnings about missing desktop binaries
  (`bin/rust-services`, `bin/rust-shell-host`, `bin/tok-ui-runtime`)
  are expected in the launcher session. An `error:` line — missing
  file, or `dynamically linked (interpreter ...)` naming the
  loader — means stop and fix that binary; `build` will refuse
  until you do. A dynamic binary almost always means it was built
  without the musl target or without `+crt-static` (step 2), or
  BusyBox was built without `CONFIG_STATIC` (the fetch script
  handles that; a hand-built BusyBox may not).
- `build` prints `initramfs: N entries, M bytes ->
  /tmp/initramfs.cpio` (17 entries, about 6.4 MB, for the launcher
  session as proven).
- `list` prints one line per entry — mode, size, name — with
  `[static ELF]` after each executable. Confirm `bin/busybox`,
  `bin/rust-init`, `bin/rust-seat`, `bin/rust-compositor`,
  `bin/rust-shell`, and `bin/rust-terminal` are all there and all
  say `[static ELF]`, plus the `init` and `bin/sh` symlinks.

One operational note: a rootfs and initramfs under `/tmp` do not
survive a host reboot. The built binaries in each crate's
`target/` do survive, so after a reboot you only re-run steps 3–4
(skeleton, copies, BusyBox, manifest swap, pack) — a couple of
minutes, no recompiling.

### Step 5: Boot

```sh
qemu-system-riscv64 -machine virt -m 512M -kernel ~/Workspace/riscvlinux/linux/arch/riscv/boot/Image -initrd /tmp/initramfs.cpio -append "console=ttyS0" -device virtio-gpu-pci -device virtio-keyboard-pci -device virtio-mouse-pci -display gtk -serial stdio
```

In plain words: a RISC-V `virt` machine with 512 MB, the kernel
`Image` and our initramfs, kernel console on the serial line (which
is printed in this terminal thanks to `-serial stdio`), a
virtio GPU plus virtio keyboard and mouse over PCI, and the guest
display in a GTK window. All three virtio devices matter: without
the GPU there is no display, without keyboard/mouse the seat has
no input. Leave this terminal alone while it runs — it is the
guest's serial console. **Ctrl-C here stops QEMU.**

### Step 6: Read the boot log

The serial log in the terminal tells the whole story. In order,
the lines that matter:

1. Kernel boot, then `Run /init as init process` — the kernel
   unpacked the initramfs and exec'd `rust-init` as PID 1.
2. `[init]` lines: the supervisor loading the manifest (4 services
   for the launcher session) and starting them in dependency order.
   `waiting for dependencies` lines at the very start are normal —
   the compositor waits for the seat socket, shell and terminal
   wait for the compositor.
3. `[seat] device gpu (gpu) opened`, `[seat] device input0 (input)
   opened`, then `[seat] listening on /run/seat.sock, 2 device(s)
   configured, 2 available` — the seat daemon has the GPU and
   keyboard and is serving their fds. If it says `0 available` or
   the GPU failed to open, the kernel lacks the built-in DRM /
   virtio-gpu driver (prerequisite 2) or the QEMU command is
   missing a `-device`.
4. `[seat] warning: VT_GETSTATE on /dev/tty0 failed: Not a tty
   (os error 25) (VT detection disabled)` — **expected and
   harmless.** The guest console is serial (`console=ttyS0`) and
   there is no working virtual terminal, so Ctrl+Alt+Fn session
   switching is disabled. Nothing else is affected.
5. `[compositor] real backend failed (no wgpu adapter: ...);
   falling back to software rendering` — **expected in QEMU, not
   an error.** The guest has no Mesa/Vulkan stack, so no wgpu
   adapter exists; the compositor automatically falls back to the
   `drm+cpu` software backend (CPU rasterizer writing to the DRM
   dumb-buffer scanout). On real hardware with Mesa, the same
   binary takes the wgpu path.
6. `[wayland] listening on /run/wayland-0` and
   `[compositor] backend drm+cpu up: 640x480` — the compositor
   owns the display. 640×480 is the mode the virtio-gpu connector
   prefers under QEMU; that is the expected size, not a fault.
7. `[wayland] mapped window "RustOS Terminal" 640x400 at (0, 40)`
   and `[wayland] mapped window "RustOS Launcher" 640x400 at
   (0, 40)` — both windows exist. They map at the same position,
   launcher on top.

And in the QEMU window: the **RUSTOS launcher** painted — title,
ticking clock, and the service list (`seat-manager`, `compositor`,
`shell`, `terminal`, all `RUNNING`), with a footer reading
`UP/DOWN SELECT - ENTER LAUNCH - ESC QUIT`. If the log reached
step 7 but the window is black, see *Troubleshooting* — that exact
symptom was a missing framebuffer flush, fixed in 64c7b29; make
sure you pulled.

### Step 7: Use it

Click into the QEMU window first so it grabs the keyboard and
mouse (the title bar reminds you: **Ctrl+Alt+G releases the
grab** when you want your host pointer back).

- **Up/Down arrows** move the selection in the launcher. The
  serial log echoes each key (`[compositor] key KEY_UP Pressed`)
  — noisy but a handy proof input is flowing.
- **Enter** launches the selected service. Enter on a service that
  is already running is refused, visibly, in the launcher footer
  (`FAILED: SERVICE 'TERMINAL' IS ALREADY RUNNING`) — that refusal
  is correct behaviour, not a bug.
- **Esc quits the launcher and reveals the terminal** underneath.
  There is no Alt-Tab and no click-to-raise yet; focus is simply
  the topmost window, and the launcher mapped last. Esc is the way
  to the terminal today. The launcher exits cleanly and does not
  respawn (its restart policy is `OnFailure`).
- In the terminal you get a BusyBox shell prompt (`#`). Type
  `echo hi` and Enter: `hi` comes back. That one line proves the
  whole chain — kernel, PID 1, seat, compositor, Wayland,
  terminal, PTY/devpts, BusyBox. Lowercase renders properly; the
  font has real `a`–`z` glyphs.
- **Ctrl-C in the host terminal** (the one running QEMU, not the
  guest terminal) stops the machine. There is no guest shutdown
  command yet; killing QEMU is the off switch, and since the
  rootfs is a RAM initramfs there is nothing to corrupt.

### Desktop session (tok-ui shell)

The desktop session replaces the compositor/launcher/terminal trio
with the tok-ui shell — the mockup desktop: launcher, taskbar with
clock, terminal, files, sysinfo, settings, draggable/resizable
windows with controls on the right in Windows order (green line
minimize, yellow square maximize, red circle-with-X close),
approval cards for agent grant requests — hosted by
`rust-shell-host` and gated by `rust-services`.

Honest state: this session is **wired and sandbox-proven**
(assembled rootfs, provision → services → host spawns the real
runtime → click Terminal → PTY `echo`, at 960×640 and 640×480),
but it has **not yet booted on the development workstation**. The riscv64-linux
runtime build it was waiting on has landed in the Tok lane
(pushed 2026-12-18), so this section is ready to follow as
written — building the runtime on the box and booting it is the
remaining proof.

#### How the desktop boot works

Four services, in dependency order (this is the default
`services.toml` that `new-rootfs.sh` installs — no manifest swap):

```
seat-manager   rust-seat: gpu + input0 (keyboard) + input1 (mouse)
provision      one-shot (restart = "Never"): per-boot token -> /run
rust-services  capability gate + principal registry + audit log
shell-host     owns scanout + input, spawns/respawns tok-ui-runtime
               at the display's real mode size
```

Plain-words version: the seat hands the GPU and input device fds
to the shell host (there is no compositor in this session — the
host owns the screen directly, composites the cursor, translates
evdev keyboard/mouse into runtime input, and flushes each frame
with the same dirty-framebuffer call the compositor needed).

The token story matters, so here it is plainly. The desktop's
components do not touch hardware directly; they ask
`rust-services`, and every request needs a capability grant
(`files:read:/`, `process:run`, and so on) attached to an
identity. The human session's identity is created fresh at every
boot by the `provision` one-shot: it reads 32 bytes from
`/dev/urandom`, writes a services config containing only the
token's SHA-256 hash (`/run/rust-services.toml`), and writes the
token itself to `/run/shell-host-token` with mode 0600. The host
passes the token to the runtime on file descriptors 3 and 4 —
never in argv, never in the environment, never visible to
components. **No secret is baked into the initramfs image**, the
token rotates every power-on, and no agent identity is provisioned
by default. `rust-init` treats the one-shot correctly: exit 0
means completed, which releases the services waiting on it; a
failed provision blocks its dependents visibly instead of letting
the desktop start ungated.

#### Assemble the desktop rootfs

Build the two extra Rust crates alongside the launcher set:

```sh
export PATH=/opt/riscv64-linux-musl-cross/bin:$PATH
cd ~/Workspace/rustos
for c in rust-init rust-services rust-shell-host; do echo "== $c"; (cd $c && CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER=riscv64-linux-musl-gcc RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target riscv64gc-unknown-linux-musl) || break; done; echo BUILD_DONE
```

Create the skeleton **with the tok-ui runtime directory as the
second argument**, which copies the shell components, the demo
files component, and the prelude into `usr/share/tok-ui/`:

```sh
sh rust-initramfs/scripts/new-rootfs.sh /tmp/rustos-rootfs /path/to/tok-ui/runtime
```

Success prints `tok-ui shell components copied from
/path/to/tok-ui/runtime` and `rootfs skeleton created at
/tmp/rustos-rootfs`. If it prints the `note: no tok-ui runtime
dir given` line instead, the second argument was missing and
`usr/share/tok-ui/` is empty — the desktop will have no
components to run.

Copy the binaries in. The desktop set is `rust-init`, `initctl`,
`rust-seat`, `rust-services`, `rust-shell-host`, BusyBox, and the
tok-ui runtime as `bin/tok-ui-runtime`:

```sh
cp rust-init/target/riscv64gc-unknown-linux-musl/release/rust-init rust-init/target/riscv64gc-unknown-linux-musl/release/rust-seat rust-init/target/riscv64gc-unknown-linux-musl/release/initctl /tmp/rustos-rootfs/bin/
cp rust-services/target/riscv64gc-unknown-linux-musl/release/rust-services rust-shell-host/target/riscv64gc-unknown-linux-musl/release/rust-shell-host /tmp/rustos-rootfs/bin/
sh rust-initramfs/scripts/fetch-busybox.sh --target riscv64 --out /tmp/rustos-rootfs/bin/busybox
```

The runtime binary itself comes from the tok-ui checkout. Pull
`tok-lang`, `tok-js` and `tok-ui` as sibling checkouts (the build
script looks for `../../tok-lang` and `../../tok-js` relative to
`tok-ui/runtime/`; override with `TOK_LANG` / `TOK_JS` if yours
live elsewhere), then build it. The script uses the RISC-V musl
cross compiler at `/opt/riscv64-linux-musl-cross/bin/` by default
(override with `RISCV_CC`), links static, and writes the binary
as `tok-ui-runtime` in `tok-ui/runtime/`. Run it with `sh` — the
snapshot push lands scripts without the executable bit:

```sh
cd /path/to/tok-ui/runtime && sh build-riscv.sh
cp /path/to/tok-ui/runtime/tok-ui-runtime /tmp/rustos-rootfs/bin/tok-ui-runtime
```

Success prints `built tok-ui-runtime (… bytes, riscv64-linux
static)`. tok-js runs interpreter-only in this build (its JIT
emits x86-64), which is expected, not a fallback.

Do **not** swap the manifest this time — the default
`services.toml` is the desktop one. The resulting rootfs layout:

```
/init -> bin/rust-init
/bin/sh -> busybox
/bin/rust-init  /bin/initctl  /bin/rust-seat
/bin/rust-services  /bin/rust-shell-host  /bin/tok-ui-runtime
/bin/busybox
/etc/rust-init/services.toml            (desktop manifest)
/etc/rust-init/services-launcher.toml   (kept, unused)
/etc/rust-shell-host/host.toml          (host config)
/usr/share/tok-ui/shell/                (launcher/taskbar/terminal/
/usr/share/tok-ui/demo/                  files/sysinfo/settings
/usr/share/tok-ui/prelude.js             components + prelude)
/proc /sys /dev /tmp /run /root         (mount points / scratch)
```

`host.toml` is worth a look before booting: `scanout = "drm"` with
`gpu_fd = 3` and `input_fds = [4, 5]` (the seat fd order from the
manifest: gpu, input0, input1), `spawn_runtime = true`,
`runtime_bin = "/bin/tok-ui-runtime"`, `shell_dir` and `prelude`
pointing into `usr/share/tok-ui/`, sockets under `/run`,
`token_file = "/run/shell-host-token"` (the per-boot file
`provision` writes — the token is deliberately not in this
config), and `roots = ["/"]`, the granted file root, which is the
whole initramfs today and narrows when a real home directory
exists. The `width`/`height` in the file are only a fallback
viewport; with DRM scanout the hardware mode wins and the runtime
is spawned at the mode size.

Validate and pack exactly as in step 4 of the launcher guide.
This time `check` should print `ok:` with **no** missing-desktop-
binary warnings; a warning naming `bin/tok-ui-runtime` or
`usr/share/tok-ui/shell/` means a copy above was missed. `list`
should show every binary `[static ELF]`, including
`bin/tok-ui-runtime`.

#### Boot and use the desktop

Same QEMU command as the launcher session, except give the guest
**2 GB** (`-m 2G`): the tok-ui runtime reserves a 512 MiB arena
plus the tokui library's 64 MiB arena up front (621,293,568 bytes
total), which a 512M guest refuses — on-box 2026-12-18 that showed
as `__vm_enough_memory: tok-ui-runtime ... not enough memory` and
a SIGSEGV respawn loop. The project decision of 2026-12-19 was to keep the 512 MiB
arena and boot with 2G rather than shrink the arena. The
desktop success lines in the serial log, in order:

```
[init] provision completed (one-shot)
[shell-host] session provisioned: ...
[shell-host] DRM mode 640x480
[shell-host] runtime spawned pid N at 640x480
[shell-host] runtime hello 640x480
[shell-host] frame N presented
```

What each proves: `provision` generated the per-boot token and
config; the host took the display at its real mode (640×480 under
QEMU — the shell is cramped at that size, labels ellipsize, but
functional); the runtime started at that exact size and said
hello over the live protocol; frames are reaching the scanout.

In the QEMU window you should see the desktop painted — launcher,
Files, taskbar with clock, cursor following the mouse. Click
**Terminal**, type `echo hi`, Enter, get `hi` from the PTY shell.
Drag windows by their title bars; the window controls are on the
right in Windows order. If a component asks for a capability it
does not hold, the denial is visible in the UI — never a silent
nothing — and an agent requesting a grant raises an approval card
that only the human session can decide. Ctrl+Alt+G releases the
mouse grab; Ctrl-C in the host terminal stops QEMU.

Full protocol and config detail lives in
`rust-shell-host/README.md` and `rust-services/README.md`.

## Troubleshooting

Real incidents from bringing this up, in the order you are likely
to meet them.

**Black QEMU window, but the log says the compositor is up and
windows are mapped.** The classic. Pixels were being copied into
the scanout dumb buffer without telling the kernel the
framebuffer changed; on virtio-gpu the host then shows the
initial black scanout forever. Fixed by marking the framebuffer
dirty after every present (`DRM_IOCTL_MODE_DIRTYFB`), in both
compositor backends and the shell host — commit 64c7b29. If you
see this, you are running a build from before the fix: `git pull`,
rebuild the compositor (step 2), re-copy, re-pack, reboot.

**`[compositor] real backend failed (no wgpu adapter: ...)`** —
expected in QEMU, not a failure. No Mesa/Vulkan in the guest means
no wgpu adapter; the `drm+cpu` software fallback takes over
automatically. Only worry if the *fallback* also fails and no
`backend drm+cpu up` line follows.

**`[seat] warning: VT_GETSTATE on /dev/tty0 failed`** — harmless.
Serial console, no virtual terminal, Ctrl+Alt+Fn switching
disabled. A kernel VT/console config matter for real hardware,
not a rustos bug.

**GPU present but no `/dev/dri/card0`; seat says 0 devices
available.** The kernel has DRM/virtio-gpu as modules (`=m`)
instead of built in, and the initramfs cannot load modules. Check
the three config symbols (prerequisite 2), set them `=y`, rebuild
the kernel image. Also confirm the QEMU command actually has
`-device virtio-gpu-pci` (and the keyboard/mouse devices) — the
very first boot attempt had no virtio devices at all and the
compositor quite correctly had nothing to drive.

**`riscv64-linux-musl-gcc: command not found` during the build
loop, though it worked yesterday.** The toolchain `PATH` export
lives in `~/.bashrc`; terminals opened before it was added, or
fresh terminals that did not source it, do not have it. Re-run
the export (prerequisite 3) in the terminal you are building in
and confirm with `which riscv64-linux-musl-gcc`.

**`Permission denied` running a script.** Snapshot pushes land
scripts mode 644, without the executable bit. Invoke via `sh`:
`sh rust-initramfs/scripts/new-rootfs.sh ...`. This guide already
does; hand-typed `./` invocations are where it bites.

**`/tmp/rustos-rootfs` or `/tmp/initramfs.cpio` gone.** The host
rebooted and `/tmp` was wiped. Nothing is lost: the static
binaries survive in each crate's `target/` directory. Re-run the
rootfs assembly and pack steps (launcher steps 3–4, or the
desktop assembly) and boot again. To make it survive reboots,
assemble under a persistent path instead of `/tmp` and point
`-initrd` at the packed file there.

**Terminal nowhere to be seen; only the launcher.** The terminal
window is mapped underneath the launcher at the same position,
and focus is the topmost window — there is no Alt-Tab or
click-to-raise yet. Press **Esc**: the launcher quits cleanly and
the terminal is revealed. Enter on the launcher's `terminal` row
will not help; it is already running and the launch is refused,
visibly, by design.

**Display is only 640×480.** That is the preferred mode the
virtio-gpu connector advertises under QEMU, and both sessions
take the connector's preferred mode. Expected today; the tok-ui
shell is cramped at that size. A bigger mode is a QEMU/kernel
mode-list matter, not a session fault.

**`check` rejects a binary as dynamically linked.** The error
names the interpreter it found. A bare initramfs has no dynamic
loader, so that binary could never exec. Rebuild it the step-2
way (musl target + `+crt-static`); for BusyBox use the fetch
script, which sets `CONFIG_STATIC=y` and also switches off the
x86-only SHA hardware acceleration that otherwise breaks the
riscv64 build. Note the checker accepts both plain static and
static-pie binaries — musl's default PIE output is fine.

**A file you were sent is not on this box.** Downloads from chat
land on the device running the chat (a tablet), not on the operator's
box. Verify arrival with `ls` before building on a file; prefer
pulling from git or patching in place over transferred files.

**Services failing to spawn right after `rust-init` starts.**
Almost always the wrong manifest for the rootfs contents: desktop
manifest with launcher binaries, or the reverse. The launcher
session needs the manifest swap in step 3; the desktop session
must not have it. Check
`/tmp/rustos-rootfs/etc/rust-init/services.toml` against the
binaries actually in `/tmp/rustos-rootfs/bin/`.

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
- The desktop session's on-box boot is pending the riscv64-linux
  tok-ui runtime binary landing from the Tok lane; until then the
  launcher session is the bootable GUI.

## Development

Build and test from the tree root with the orchestrator:

```sh
cargo run --manifest-path rustos-build/Cargo.toml -- test
cargo run --manifest-path rustos-build/Cargo.toml -- build --arch all
```

`test` runs each crate's host test suite and reports per-crate
results; `build --arch all` builds the x86_64 and riscv64 images.
Individual crates also build and test with plain `cargo test` in
their directories. The bare-metal kernel is no_std and builds for
`riscv64gc-unknown-none-elf` (primary) and `x86_64-unknown-none`.

## Documentation

- Per-crate `README.md` files document each component's contract.
- [Style guide](docs/STYLE.md) — the design, documentation, and
  coding style this project follows.

## Licence

SPDX-License-Identifier: GPL-3.0-or-later. See [LICENSE](LICENSE).
Every crate in this tree carries `license = "GPL-3.0-or-later"` in
its `Cargo.toml`; vendored third-party code under
`rustos-bootloader/vendor/` keeps its own upstream licences.
