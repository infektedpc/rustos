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
`present(frame)`, `shutdown()`. Two implementations:

- `RealBackend` — DRM modeset + dumb buffer + wgpu render +
  readback (above). `init` on a non-DRM fd fails cleanly.
- `MockBackend` — validates the GPU fd and records every frame
  it is asked to present. This is what the tests and the
  dev-host smoke test run: this VM has no GPU, no wgpu adapter,
  and no DRM.

The mock replaces **only the display**. Fd intake, input
parsing, and the seat-switch re-request are identical in both
modes — the mock-mode smoke test proves the same code paths
the real backend takes.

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
  3</dev/null 4</tmp/events
```

(`3<` / `4<` hand the binary its fds; `/tmp/events` is a file
of raw evdev events. Without `--mock` on a host with no DRM,
`init` fails cleanly with "no connected DRM connector".)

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

The RISC-V musl target needs the cross linker on Joel's box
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
- `src/compositor.rs` — the core: one frame loop (input drain,
  present on the frame interval, seat poll on the session
  interval), backend-agnostic.
- `src/main.rs` — the `rust-compositor` binary (flag parsing,
  fd intake).
- `tests/fd_intake.rs` — the binary really reads fds 3/4.
- `tests/switch_rerequest.rs` — a session change makes the
  compositor re-request its inputs (fake seat server).

## What is NOT in this slice

- A Wayland client protocol implementation (no xdg-shell,
  no client windows) — later piece.
- Window management, a shell, a launcher — later pieces.
- Multi-output — the modeset picks the first connected
  connector only.
- Smithay — see "Backend choice" above; a migration is a later
  piece, and the backend seam is where it lands.
- True sandboxing — the compositor runs with the supervisor's
  privileges; the seat exists so it gets hardware through fds
  instead of opening nodes itself, but that is not a sandbox.
- Text rendering — the first frame is solid rectangles only.
