# rustos-gui — RustOS userspace GUI plumbing

A `no_std`, `core`-only library (Desktop Phase 3) for userspace
clients of the compositor: bitmap font rendering + basic 2D drawing
into a `&mut [u32]` Bgr surface buffer. No allocation, no syscalls —
host tests drive it against a fake surface and assert exact pixels.

## API

- `glyph_for(ch)` / `FONT` — the 8x8 glyph table, re-derived (copied)
  from the kernel font in `rustos-fb/src/font.rs` (see `src/lib.rs`
  for the provenance note). Userspace must not depend on `rustos-fb`.
- `draw_glyph` — one glyph into an 8x16 cell (rows doubled
  vertically, exactly like the kernel console), `fg`/`bg` painted.
- `draw_text` / `text_width` — left-to-right text, one cell per byte.
- `fill_rect` / `draw_line` — clipped rectangle fill and Bresenham
  line; negative / off-surface coordinates are clipped, never a panic.
- `bgr(r, g, b)` — pack a colour into a Bgr word (blue in the low
  byte); `WHITE`, `BLACK`, `SLATE_BG` (`#1E2A3A`) constants.
- `text_cols(w)` / `text_rows(h)` — grid size for a surface.

## Cell size: 8x16

One text cell is 8 px wide, 16 px tall. At the 256x256 relay cap
that is 32 columns x 16 rows. 8x8 cells (32x32) were rejected: 8 px
tall glyphs are hard to read, and 8x16 matches the kernel console
the user already sees.

## Build

```sh
cargo test --target x86_64-unknown-linux-gnu   # host unit tests
cargo check --target riscv64gc-unknown-none-elf --lib
```
