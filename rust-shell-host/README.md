# rust-shell-host — rustos host for the tok-ui shell

The machine side of the web-component shell. The tok-ui runtime
owns components, window management, focus, and layout; this host
owns frame intake, cursor compositing, scanout, seat-input
forwarding, timer ticks, and the capability token + granted
roots.

```
 seat events (NDJSON) ──► rust-shell-host ──► input/tick messages
                              │  ▲
                    frame RGBA│  │hello/focused/cursor name
                              ▼  │
                         tok-ui runtime ──► rust-services (capability gate)
                              │
                    cursor sprite composite
                              │
                    mock scanout (PPM) / DRM dumb buffer (XRGB)
```

## Verified runtime seam (updated 2026-12-18)

The tok-ui runtime speaks live mode (`--live-socket`, framed
RGBA frames, input/tick/inspect/shutdown, PTY terminal, agent
door, approval cards) and is proven against this host's mock
scanout in the sandbox, including the full desktop boot shape
below (provision -> services -> host spawns runtime -> seat
NDJSON opens Terminal -> PTY `echo` changes the presented
frame, at 960x640 and at QEMU's 640x480). The legacy adapter
(`legacy-once`, scripted `--event` + PPM) remains for one-shot
proofs; it is not a live session and never replays history.

Sandbox proof is not on-box proof: no DRM card and no QEMU in
the sandbox. The DRM path is compile-proven plus a clean-error
test on a non-DRM fd. The remaining on-box blocker is the
runtime binary itself: tokc has no riscv64-linux target yet
(its riscv64 target is bare-metal), so `tok-ui-runtime`
cannot be built for the guest until that lands (tok-lang
lane). Everything else in the boot shape is wired.

## Live protocol v1

Framed messages both ways: 4-byte big-endian header length +
JSON header + `payload_len` raw bytes. Header cap 64 KiB,
payload cap 16 MiB; oversize is a clean error, never an
unbounded allocation.

Runtime → host:

```json
{"v":1,"type":"hello","width":960,"height":640,"focused":"files"}
{"v":1,"type":"frame","seq":7,"width":960,"height":640,
 "cursor_name":"move","cursor_x":560,"cursor_y":124,
 "focused":"terminal","format":"rgba8","payload_len":2457600}
<RGBA payload>
```

Host → runtime (input in the runtime's own shapes —
`rt_pointer(kind,x,y)` and `__rtDispatch(comp,id,event,payload)`
fields — plus ticks):

```json
{"v":1,"type":"input","event":"pointer","kind":"down","x":186,"y":172}
{"v":1,"type":"input","event":"dispatch","component":"terminal",
 "id":"","dispatch_event":"key","payload":{"key":"Enter"}}
{"v":1,"type":"tick","advance_ms":250}
```

Seat input into the host is NDJSON on the input socket:

```json
{"type":"pointer","kind":"down|move|up|dblclick","x":N,"y":N}
{"type":"click","component":"taskbar","id":"app-files"}
{"type":"type","component":"launcher","text":"term"}
{"type":"key","key":"Enter"}
```

`component` is optional for click/type/key: the host routes to
the focused component from the last hello/frame header. Input
and ticks arriving before a runtime connects are queued
(bounded, 1024, oldest dropped and counted) and flushed on
hello. The ticker sends `tick` every `tick_ms` so the taskbar
clock advances with no input.

## Cursor

The runtime names the cursor (`default`, `pointer`, `text`,
`move`, `ew/ns/nwse/nesw-resize`); the host composites a sprite
for that name at the cursor position before present — the seat
host owns the cursor, per the runtime design. Unknown names
fall back to the default arrow. Sprites are drawn
programmatically (no binary assets), alpha-blended, clipped.

## Scanout

- `mock`: memory XRGB with padded pitch + optional PPM per
  frame. Sandbox proof path.
- `drm`: DRM/KMS modeset + dumb buffer + RGBA→XRGB copy
  honoring pitch — the same present shape as rust-compositor's
  `drm+cpu` software backend. GPU fd from rust-init
  `SeatAccess(gpu)` (`gpu_fd = 3`) or `drm_card` path for
  bring-up. Frame size must match the DRM mode (configure the
  runtime viewport to the mode; scaling is a later seam).
  The small modeset/attach path is duplicated here instead of
  depending on rust-compositor (which drags wgpu/Wayland into
  this binary); extracting a shared `rust-drm` crate is the
  seam to close when a third consumer appears.

Seat wiring: the host reads the evdev fds itself
(`input_fds = [4, 5]` from `SeatAccess(input0/input1)`, or
`input_paths` for bring-up) and translates in `src/evdev.rs`:
printable keys (US layout, shift) -> `type`, named keys
(Enter/Backspace/arrows/...) and Ctrl+letter -> `key`,
relative/absolute motion -> clamped pointer, BTN_LEFT ->
down/up. Keyboard/mouse enumeration order does not matter.
The NDJSON input socket remains for synthetic/agent input.
Present ends with a dirty-fb flush — without it virtio-gpu
shows the initial black scanout forever (proven on the
development workstation 2026-12-18 in rust-compositor).

## Token and roots

Host-side TOML config names where the token lives
(`token_env` = env var name, or `token_file`); the token is
never in config, never on argv, never exposed to components.
Spawned live mode passes it on fd 3 (`--token-fd 3`) and the
same human token on fd 4 (`--human-token-fd 4`, approver
connection); legacy mode uses fd 3 only. All granted `roots`
are passed (repeated `--root`).

Per-boot provisioning (`rust-shell-host provision`, one-shot
rust-init service, `restart = "Never"`): generates a 32-byte
random token from /dev/urandom, writes the rust-services
config to /run holding ONLY its SHA-256 (identity `operator`,
kind human, desktop grant set) and the token to a 0600 file
in /run. No token is baked into the image, none is printed,
tokens rotate every power-on, and no agent identity is
provisioned by default. rust-init treats a Never service
that exits 0 as completed, releasing dependents; a failed
one-shot keeps them visibly blocked.

## Running it

```sh
cp examples/host.toml /tmp/host.toml   # edit paths/roots
cargo run -- --config /tmp/host.toml serve
# legacy proof against today's runtime:
cargo run -- --config /tmp/host.toml legacy-once \
  --event '{"type":"pointer","kind":"down","x":186,"y":172}' \
  --event '{"type":"pointer","kind":"up","x":186,"y":172}'
```

Sandbox proof already done (2026-12-16, mock scanout): real
runtime + real rust-services; launcher pointer click opened
Terminal, title drag moved it 276,64 → 336,104, tick
`advance:61000` repainted the taskbar clock, host presented
frame 7 with the `move` cursor composited; 134,883 of 614,400
pixels differ from the no-event baseline.

## Desktop boot shape (wired 2026-12-18)

`rust-initramfs/rootfs/etc/rust-init/services.toml` is now the
desktop manifest (Wayland launcher stack kept beside it as
`services-launcher.toml`):

```
seat-manager (gpu + input0 + input1)
provision (one-shot, Never) -> /run/rust-services.toml + token
rust-services (after provision, config from /run)
shell-host serve (after seat+services; SeatAccess gpu/input0/input1
                  = fds 3/4/5; scanout=drm; spawn_runtime=true)
  -> spawns/respawns tok-ui-runtime at the DRM mode size,
     token fds 3/4, shell /usr/share/tok-ui/shell,
     prelude /usr/share/tok-ui/prelude.js, agent socket in /run
```

Rootfs layout: `bin/{rust-init,initctl,rust-seat,rust-services,
rust-shell-host,tok-ui-runtime,busybox}`, `etc/rust-shell-host/
host.toml`, `usr/share/tok-ui/{shell,demo,prelude.js}`.
`rust-initramfs/scripts/new-rootfs.sh <rootfs> [tok-ui-runtime-dir]`
assembles the skeleton + components; `rust-initramfs check`
warns by name for each missing desktop binary.

### On-box checklist (QEMU) — after the runtime
### riscv64-linux build exists

1. Pull rustos; static musl riscv64 builds on the development workstation:
   rust-init, rust-seat, initctl, rust-services,
   rust-shell-host (+ BusyBox as before).
2. Build tok-ui-runtime for riscv64-linux (blocked on tokc
   target, see above); copy binaries + components per
   new-rootfs.sh; `rust-initramfs check` then `build`.
3. Boot the usual QEMU command (virtio-gpu/keyboard/mouse,
   gtk, serial stdio).
4. Success lines: `[init] provision completed (one-shot)`,
   `[shell-host] session provisioned: ...`,
   `[shell-host] DRM mode 640x480`,
   `[shell-host] runtime spawned pid N at 640x480`,
   `[shell-host] runtime hello 640x480`,
   `[shell-host] frame N presented`; desktop painted
   (launcher left, Files open, taskbar bottom, cursor moves
   with mouse); click Terminal, type `echo hi`, see `hi`.

## Notes for the tok-ui chat (runtime-side seams)

- Live mode, multi-root, cursor x/y, PTY terminal: all landed
  runtime-side and consumed here as-is. Thank you.
- The blocker for on-box desktop boot is a riscv64-linux
  build of the runtime: tokc's riscv64 target is bare-metal
  (UART print, own stack, ebreak exit), and tok-js's baseline
  JIT is x86-64. Needs: tokc riscv64-linux (kernel _start,
  Linux syscalls, C-ABI externs) + JIT disabled/interpreter
  on riscv64 + musl static link with host_shim.c. Tok-lang /
  tok-js lane; host side needs no change.
- At 640x480 the shell is cramped (taskbar labels ellipsize,
  settings window taller than the work area) but functional;
  layout tuning for small modes is component-side.

## What is NOT here

- No scaling/letterbox when frame != DRM mode (host spawns
  the runtime at the mode size instead); no page-flip/vsync
  (single dumb buffer, copy present + dirty-fb flush).
- No seat re-request after VT switch (evdev reader EOF is
  logged; session switching is a later seam).
- Right/middle mouse buttons and wheel are ignored (no shell
  surface yet), never faked as left clicks.
