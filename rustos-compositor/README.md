# rustos-compositor — RustOS userspace compositor

A ring-3 userspace program (Desktop Phase 2) that owns the display:
it takes over the framebuffer from the kernel, composites its own
test rectangles plus client surfaces (submitted through the kernel
relay pool) onto a staging framebuffer, and blits the damaged rects
to the screen. Software-rendered only (CPU blits).

## What you see on screen

- Background: dark slate `#1E2A3A`.
- Two overlapping test rectangles of its own: brick red `#C0392B`
  at (80, 60, 320x200) and blue `#2E86C1` at (240, 160, 320x200) —
  the blue covers the red where they cross.
- A 12x12 white mouse pointer, starting at the screen centre,
  moving with the mouse (topmost).
- Client surfaces: type `rect 100 100 200 150 red` at the serial
  shell prompt and a red rectangle appears at (100, 100) — the
  cross-task path (shell pid 4 → kernel relay → compositor pid 6 →
  framebuffer). See `rustos-coreutils` for the `rect` builtin.

## Layout

- `src/lib.rs` — the host-testable logic: `Rect`, `DamageTracker`,
  `Surface` (owned, small), `SurfaceView` (borrowed, streamed),
  `KnownSurface` (geometry only), `Compositor` (`composite(dirty)`
  redraws only the damaged region: background + own surfaces in z
  order + pointer; `draw_client_surface` streams a client surface
  in; `copy_rect_bytes` reads a rect back out for `fb_blit`).
  Exact pixels are asserted in host tests against a fake
  framebuffer.
- `src/bin/compositor.rs` — the freestanding entry point: `_start`
  reads the `StartInfo` (heap region) the kernel placed on the
  initial user stack and calls `rustos_libc::start`; panic handler
  exits(1). `_start` is naked, by necessity — see the module docs
  (the Batch 8 lesson: a plain Rust `_start` prologue shifts `rsp`
  below the `StartInfo`).
- `linker.ld` — links the program at `0x1400000` (the compositor
  slot's x86 code base — see `rustos-kernel/src/arch/x86_64/userspace.rs`).
  `linker-riscv.ld` — links at `0x86000000` (the riscv slot — see
  `rustos-kernel/src/arch/riscv64/layout.rs`). `ENTRY(_start)`.

## Build

```sh
cargo test --target x86_64-unknown-linux-gnu   # host unit tests
cargo build        # x86_64-unknown-none (see .cargo/config.toml)
cargo build --target riscv64gc-unknown-none-elf  # riscv64 binary
```

## How it works

- `fb_takeover` (syscall 1006) registers the compositor: the
  kernel stops mirroring console prints to the display (serial
  stays the log channel — the shell still works on serial; the
  display shows only the compositor's output). On x86 there is no
  display, so the takeover is `-ENOSYS` and the compositor exits 0
  cleanly instead of restart-looping under init.
- The staging buffer is a static BSS array (3 MiB for 1024x768) —
  the 64 KiB program heap cannot hold it — and the surface-read /
  blit scratch is a second static (~256 KiB), shared between the
  two jobs at different times.
- Each frame: drain `input_poll` (mouse relative motion moves the
  pointer; keyboard events are dropped — see below), probe the
  relay pool for client surfaces (ids 1..=8, no list syscall),
  composite the damage, draw the client surfaces in z order,
  re-draw the pointer on top, `fb_blit` the damage (through the
  scratch when it fits, else a full-screen blit straight from the
  staging bytes), then `yield`.
- Client pixels are streamed, never cached: a 256x256 surface is
  256 KiB, four times the heap, so the compositor keeps only
  geometry and re-reads the pixels every frame.

## Known limits (Desktop Phase 2)

- The input ring is one shared FIFO and the shell also polls it, so
  a keyboard event the compositor drops is a keystroke the shell
  never sees. The serial shell itself is unaffected (a separate UART
  ring). Phase 3 routes input by focus.
- Client z-order does not interleave with the compositor's own test
  rectangles: a client surface always draws over them, whatever its
  z. The own rectangles are a boot placeholder, not a window layer.
- No console surface in this phase (that is Phase 3's terminal
  app): after takeover the display shows only the compositor's
  output and the shell lives on serial.
- Mapping the framebuffer into userspace and a real shared-memory
  primitive are explicitly deferred to Phase 3 (the copy-based
  relay is the Phase 2 design).
