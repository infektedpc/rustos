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

## Verified runtime seam (2026-12-16)

Today's tok-ui runtime is **one-shot and scripted**: `--event`
specs in (`pointer:down:X,Y`, `click:COMP:ID`, `type:COMP:TEXT`,
`key:COMP:KEY`, `advance:MS`), `PREFIX.frameN.ppm` +
`PREFIX.frameN.scene.json` out. Scene JSON carries cursor
*name* and focused component, but no cursor position. There is
no live input/frame socket yet. This host therefore has two
intake paths:

1. **Live protocol** (below): the seam the runtime grows into.
   Proven in the sandbox against a fake runtime speaking it.
2. **Legacy adapter** (`legacy-once`): spawn today's runtime
   with translated `--event` specs, token on fd 3, read its
   final frame PPM + scene JSON, composite cursor, present.
   Proven in the sandbox against the real shell runtime.
   One-shot proof/demo only — it is **not** a live session, and
   the host deliberately never replays event history to fake
   one (replay would repeat process/files side effects).

Sandbox proof is not on-box proof: no DRM card and no QEMU in
the sandbox. The DRM path is compile-proven plus a clean-error
test on a non-DRM fd; on-box proof remains owed (checklist
below).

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

Real seat wiring is the on-box integration step: compositor /
seat owns the evdev input fds from rust-seat; whoever owns
them translates evdev → the NDJSON seat events above (pointer
absolute position, button down/up, dblclick synthesis, key
names, typed text) and writes them to the input socket. This
host deliberately does not read evdev itself yet.

## Token and roots

Host-side TOML config names where the token lives
(`token_env` = env var name, or `token_file`); the token is
never in config, never on argv, never exposed to components.
Legacy mode passes it to the runtime on fd 3
(`--token-fd 3`). Granted `roots` are host-side; today's
runtime takes one `--root`, so the first root is passed and
the rest are held for the live protocol.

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

## Initramfs / services wiring (draft, not bootable yet)

`examples/rustos-services-draft.toml` has the exact
`[[service]]` entries for rust-services + shell host in the
rust-init manifest schema (`after`, `ready_socket`,
`SeatAccess` capabilities all exist). It is a draft, not
wired into `rust-initramfs/rootfs/etc/rust-init/services.toml`,
because the rootfs does not yet contain: `rust-services` /
`rust-shell-host` binaries, the tok-ui runtime + shell
components + prelude, a services config with a real token, or
a host config. A token baked into an initramfs would also be a
secret-distribution problem, not just a missing file — token
provisioning needs a decision (per-boot generation by PID 1
with the same token handed to both daemons is the obvious
shape; neither daemon supports that yet).

### On-box checklist (Erin/Joel, QEMU)

1. Build static (musl, `+crt-static`, riscv64gc) on Joel's box:
   rust-init, rust-seat, rust-compositor, rust-services,
   rust-shell-host, tok-ui runtime + tokui, BusyBox.
2. Repack initramfs with the new binaries, shell components,
   prelude, host config (`scanout="drm"`, `gpu_fd=3`), services
   config; validate with `rust-initramfs check`.
3. Boot: `qemu-system-riscv64 -machine virt -m 512M -kernel
   .../arch/riscv/boot/Image -initrd /tmp/initramfs.cpio
   -append "console=ttyS0" -device virtio-gpu-pci -device
   virtio-keyboard-pci -device virtio-mouse-pci -display gtk
   -serial stdio`
4. Success log lines: `[compositor] backend drm+cpu up:
   1024x768` (Stage 0, still owed), rust-services listening,
   `[shell-host] DRM mode 1024x768`, `[shell-host] runtime
   hello 1024x768`, `[shell-host] frame N presented`, shell
   visible with cursor; pointer click opens Terminal; typing
   `echo hi` in Terminal shows `hi` through the PTY path.

## Notes for the tok-ui chat (runtime-side seams)

- Live mode needs runtime support: connect to host socket,
  hello, framed RGBA frames out, input/tick messages in
  feeding the existing `rt_pointer` / `__rtDispatch` /
  `__rtAdvance` calls, continuous settle/tick loop instead of
  scripted exit. Host side is ready and fake-runtime-proven.
- Scene/frame header should carry cursor x/y (today: name
  only; host falls back to last pointer position).
- Runtime takes one `--root`; multi-root grants need a config
  message or repeated `--root`.
- Terminal component PTY switch (rust-services now supports
  it): start one long-lived `/bin/sh` with
  `process.run {argv:["/bin/sh"], pty:true, cols, rows}`,
  send keystrokes via `process.input` (base64), render merged
  `stream:"pty"` output (strip/handle ANSI + CR), resize via
  `process.resize` on window resize, Ctrl-C as byte 0x03
  through input (line discipline signals the foreground
  group). No per-command argv splitting; history/scrollback
  become shell-owned. Not changed here — component is yours.

## What is NOT here

- No evdev reading (seat owner translates; see above).
- No live runtime yet (runtime-side socket is the note above).
- No scaling/letterbox when frame ≠ DRM mode; no page-flip /
  vsync (single dumb buffer, copy present like `drm+cpu`).
- No token provisioning story for the initramfs yet.
