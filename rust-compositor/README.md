# rust-compositor — RustOS Linux compositor, first slice

The first real consumer of the supervisor's `SeatAccess`
capabilities: it takes its GPU and input fds from the seat,
modesets the display with DRM/KMS, renders one frame with wgpu,
and reads evdev input in a frame loop.

Built from Part 3(b) + Part 3(c) of the design spec in
`~/workspace/goals/rustos-operating-system-build/LINUX_COMPAT_DESIGN.md`
(Stage 3 of the boot-to-desktop pipeline), and from the seat
handoff the supervisor already provides
(`rust-init`, `SeatAccess`).

## The fd contract

The supervisor spawns it with:

```toml
[[service]]
name = "compositor"
exec = "rust-compositor"
after = ["seat-manager"]
restart = "OnFailure"
capabilities = ["SeatAccess(gpu)", "SeatAccess(input0)"]
```

- **fd 3 = GPU** (`/dev/dri/card0` via the seat) — the backend
  modesets on it.
- **fd 4 = input** (`/dev/input/event0` via the seat) — evdev
  key events are read off it and logged.
- **Seat socket** (`/run/seat.sock` by default, `--seat-socket`
  to override) — used to re-request inputs after a session
  switch; see below.

The binary takes the same numbers as flags (`--gpu-fd`,
`--input-fd`, defaults 3 and 4). Both fds are validated with
`fstat` at startup: a closed or bogus number fails with a clear
error instead of starting half-blind.

## What this slice does

1. **Modeset** — the first connected DRM connector's preferred
   mode (single output only).
2. **One real frame** — Pluto's palette: dark grey `#2E2E2E`
   base, a `#3E88FF` top bar, an `#A1C0EB` stripe under it, and
   a `#CF7DFF` square in the middle.
3. **Frame loop** — presents at ~60 fps, reads evdev input,
   logs key presses (`key KEY_A Pressed`).
4. **Session-switch re-request** — see below.
5. **Wayland server, first slice** — serves client windows
   over a Unix socket; see "Wayland" below.

## Backend choice: wgpu-direct, not smithay

The spec's stack is smithay + wgpu (§3c), and smithay is the
right long-term home for the compositor (it owns DRM/GBM
scanout, Wayland, and input). But smithay does **not** build on
this host: its DRM backend links `libgbm` (only `libgbm.so.1`
exists here — the `libgbm.so` linker name is missing) and
libinput is not installed at all, and no apt installs are
allowed on this VM. Fighting that would have burned the round,
so the fallback the task prescribes is used instead: **wgpu
direct on the DRM fd**.

The bridge, honestly stated: wgpu cannot own DRM scanout
directly (its `VK_KHR_display` path assumes a display surface
the render node cannot drive — the spec's own §3c warning).
So the real backend renders the frame with wgpu into an
offscreen texture (a fullscreen-triangle WGSL shader paints the
background plus up to 8 rectangles from a uniform), copies it
into a mapped readback buffer, and memcpy's it into a DRM dumb
buffer that the CRTC scans out. wgpu renders, DRM scans out.
The shader path is real (shader + pipeline + bind group), so
later pieces (shell, text, widgets) build on it instead of
replacing it; a smithay migration stays possible and is a later
piece, not a rewrite of this one.

## The backend seam

`Backend` (`src/backend.rs`): `init(gpu_fd)`,
`present(frame)`, `shutdown()`. Three implementations:

- `RealBackend` — DRM modeset + dumb buffer + wgpu render +
  readback (above). `init` on a non-DRM fd fails cleanly.
- `SoftwareBackend` — the same DRM modeset + dumb buffer, but
  the frame is painted on the CPU (`Frame::rasterize_into` into
  a reused RGBA buffer, copied RGBA -> XRGB into the dumb
  buffer). No wgpu, no Vulkan, no GL libraries: it runs anywhere
  a DRM card exists — the QEMU guest, risky's 2D GPU, real
  hardware with no GPU stack. It draws every rect (the shader
  caps at 8) and reuses one RGBA buffer instead of allocating
  per frame.
- `MockBackend` — validates the GPU fd and records every frame
  it is asked to present. This is what the tests and the
  dev-host smoke test run: this VM has no GPU, no wgpu adapter,
  and no DRM.

The binary tries the real backend first; when `init` fails
with `no wgpu adapter` (a guest with no Vulkan/GL stack — the
2026-12-09 QEMU boot), it drops the real backend and starts
the software backend on a duplicate of the GPU fd instead.
No services.toml change, no flag: the log line is
`[compositor] backend drm+cpu up: 1024x768`. Any other `init`
failure (no GPU fd, no connector, modeset failure) stays
fatal — the software backend would fail the same way.

The mock replaces **only the display**. Fd intake, input
parsing, and the seat-switch re-request are identical in both
modes — the mock-mode smoke test proves the same code paths
the real backend takes.

## Wayland

The compositor is a Wayland server, first slice — a client
can now open a window on it. The socket is created with
`--wayland` (default path) or `--wayland-socket <path>`; the
default path is `$XDG_RUNTIME_DIR/wayland-0`, falling back to
`/run/wayland-0` when `XDG_RUNTIME_DIR` is unset. A socket
that cannot be bound fails startup with a clear error.

Served, via the pure-Rust `wayland-server` crate (0.31) plus
`wayland-protocols` (0.32) for xdg-shell — **not** smithay,
which still does not build here:

- `wl_compositor` v4 + `wl_surface` — surfaces.
- `wl_shm` v1 — shm buffers (Argb8888 / Xrgb8888 only; any
  other format is a protocol error that kills the client).
- `wl_seat` v5 — keyboard + pointer, named `seat0`, with a
  minimal XKB keymap (keymap codes are evdev + 8, as XKB
  requires) and repeat info 25/500.
- `xdg_wm_base` v3 + `xdg_surface` + `xdg_toplevel` —
  toplevel windows. (Popups are accepted and ignored.)

**Initial configure:** sent only after the client's first
commit following `get_toplevel`, as xdg-shell requires and
KWin enforces. A client that skips that initial commit (no
buffer) is never configured and its window never appears —
deliberately strict, so our own clients cannot pass here and
hang invisible on a real compositor.

**Window placement:** a mapped toplevel is centered on the
output at its buffer size, clipped to the origin. No tiling,
no overlap policy yet — windows stack in map order, newest
mapped on top (surface creation order is a race between
clients, so it does not decide stacking), and the frame blits
each mapped window's pixels (CPU copy from its shm pool) over
the background and rects.

**Keyboard focus:** focus follows the topmost mapped window.
Evdev key events the compositor already reads are forwarded
to the focused client's `wl_keyboard` as key events carrying
the raw evdev code, as the protocol specifies (states
Pressed/Released/Repeated; clients add 8 themselves for XKB
keymap lookup); entering a newly focused client re-sends the
currently pressed keys, also as evdev codes. Frame callbacks
fire after a successful present.

**Damage:** honored, as KWin honors it. On a commit to an
already-mapped window, only the damaged regions of the new
buffer replace the stored pixels; a commit with no damage
repaints nothing. A first map or a size change takes the
whole buffer. Deliberately strict, so our own clients cannot
skip damage here and look frozen on a real compositor.

**Pointer:** the input reader parses `EV_REL` (relative
motion, wheel) and `EV_ABS` (absolute position) plus the
mouse button codes (`BTN_LEFT`..`BTN_TASK`, which are
`EV_KEY` codes — they never reach the keyboard path). The
pointer starts at the output center; relative motion
accumulates, absolute position sets it, both clamped to the
output. Pointer focus follows the topmost mapped window under
the pointer (independent of keyboard focus): `enter` /
`leave` / `motion` with surface-local coordinates, `button`
(the evdev code is the Wayland button code), and `axis` —
one discrete wheel step is 10 scroll units plus
`axis_discrete` on version 5+ pointers, the libinput/weston
convention. A client that never binds `wl_pointer` is
unaffected. Absolute axes are taken as output coordinates
directly — there is no absinfo scaling in this slice, so a
device whose axes do not already span the output would need
one (a later piece). Touch is not in this slice: `wl_touch`
resources are accepted but never send events.

**Titles:** the xdg_toplevel title is recorded and logged on
first map (`mapped window "red" 200x100 at (412, 334)`).

**Disconnects:** surface destroy or client disconnect removes
the window from the frame; the loop never wedges on it.

## Session switches

A session switch revokes the input fds the compositor holds
(EVIOCREVOKE kills the open file description), so the
compositor must re-request its inputs after a switch. Two
signals funnel into the same re-request:

1. **The input read fails** — the revoke itself. The next
   step re-requests `input0` from the seat socket.
2. **The seat's active session changes** — the compositor polls
   the seat's `session` command every 500 ms and compares it
   with the session it last saw. A changed name means the seat
   moved; re-request.

The GPU fd survives a switch but loses DRM master until its
session is active again — the seat daemon re-asserts master on
activation, the compositor does not (it cannot: only the seat
holds master). A present that fails while master is elsewhere
is logged and retried next frame; the loop never dies on it.

Re-requesting on switch is the compositor's job, not the
supervisor's — the supervisor only fulfils capabilities at
spawn time.

## Running

Under the supervisor (real path — see
`rust-init/examples/services.toml`):

```toml
seat_socket = "/run/seat.sock"

[[service]]
name = "seat-manager"
exec = "rust-seat"
args = ["--gpu", "/dev/dri/card0", "--input", "/dev/input/event0"]
restart = "Always"
ready_socket = "/run/seat.sock"

[[service]]
name = "compositor"
exec = "rust-compositor"
after = ["seat-manager"]
restart = "OnFailure"
capabilities = ["SeatAccess(gpu)", "SeatAccess(input0)"]
```

On a dev host, headless (mock backend, 5 frames, no seat):

```bash
cargo run -- --mock --frames 5 --seat-socket /tmp/no-seat.sock \
  --wayland-socket /tmp/wayland-0 \
  3</dev/null 4</tmp/events
```

(`3<` / `4<` hand the binary its fds; `/tmp/events` is a file
of raw evdev events. `--wayland-socket` points the Wayland
server at a socket under `/tmp` instead of the default
`$XDG_RUNTIME_DIR/wayland-0`; omit `--wayland` entirely to
run with no Wayland server. Without `--mock` on a host with no
DRM, `init` fails cleanly with "no connected DRM connector".)

## Build

```bash
cargo test            # full suite, host
cargo clippy -- -D warnings
cargo fmt --check
```

Static musl build (same flag as the supervisor — it is
load-bearing: without `+crt-static` the musl build comes out
dynamically linked and a bare initramfs cannot exec it):

```bash
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-musl
# file target/x86_64-unknown-linux-musl/release/rust-compositor
#   ... static-pie linked
```

The RISC-V musl target needs the cross linker on the development workstation
(`CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER=riscv64-linux-musl-gcc`,
same as `rust-init`); it cannot be linked on this VM.

## Layout

- `src/lib.rs` — crate root.
- `src/frame.rs` — the `Frame` (background + rects), the first
  frame in Pluto's colors, the CPU rasterizer the mock uses.
- `src/backend.rs` — the `Backend` trait.
- `src/backend_mock.rs` — the headless backend.
- `src/drm.rs` — the DRM card wrapper, modeset, dumb-buffer
  scanout attach.
- `src/backend_real.rs` — the real backend: modeset + wgpu
  shader render + readback into the dumb buffer.
- `src/input.rs` — evdev parsing + the non-blocking input
  reader (key events; EOF; revoke detection).
- `src/seat.rs` — the seat link: active-session polling and
  input re-request, over the supervisor's seat client.
- `src/wayland.rs` — the Wayland server: globals, dispatch,
  focus, keyboard forwarding, frame callbacks.
- `src/windows.rs` — window management: shm pools/buffers,
  mapped toplevels, placement, disconnect cleanup.
- `src/compositor.rs` — the core: one frame loop (input drain,
  present on the frame interval, seat poll on the session
  interval), backend-agnostic.
- `src/main.rs` — the `rust-compositor` binary (flag parsing,
  fd intake).
- `tests/fd_intake.rs` — the binary really reads fds 3/4.
- `tests/switch_rerequest.rs` — a session change makes the
  compositor re-request its inputs (fake seat server).
- `tests/wayland.rs` — a real Wayland client (wayland-client
  0.31, in the test only) opens windows, checks the frame
  pixels, keys, pointer motion/button/axis, stacking,
  disconnect, and bad-format kill.

## What is NOT in this slice

- dmabuf (`linux-dmabuf`) — shm buffers only.
- Touch input to clients, drag, or multi-pointer — the
  `wl_touch` resource is accepted but never sends events.
- Multi-window layout — windows are centered and stacked,
  no tiling, no moving, no resizing (a configure with a
  size is never sent; the client picks its buffer size).
- A shell, launcher, or any client UI — no desktop client
  exists yet; the only proof is the test client.
- Smithay — see "Backend choice" above; a migration is a later
  piece, and the backend seam is where it lands.
- Multi-output — the modeset picks the first connected
  connector only.
- True sandboxing — the compositor runs with the supervisor's
  privileges; the seat exists so it gets hardware through fds
  instead of opening nodes itself, but that is not a sandbox.
- Text rendering — the first frame is solid rectangles only.
