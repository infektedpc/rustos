//! `rustos-gui` — userspace GUI plumbing for RustOS (Desktop Phase 3).
//!
//! Font rendering + basic 2D drawing into a `&mut [u32]` Bgr surface
//! buffer, for userspace clients of the compositor (the terminal is
//! the first). `no_std`, `core`-only, no allocation: every function
//! takes the buffer and its dimensions, so host tests can drive it
//! against a fake surface and assert exact pixels.
//!
//! ## The font
//!
//! The glyph data is re-derived from the kernel's bitmap font
//! (`rustos-fb/src/font.rs`, same project): one 8-row glyph per
//! printable ASCII character (`0x20`..=`0x7E`), each row one byte,
//! MSB on the left, hand-drawn 8x8 sans. It is COPIED here, not
//! depended on: userspace must not depend on `rustos-fb` (a
//! kernel-side crate), and must not reach into kernel code — so
//! this crate carries its own copy of the table, with this note
//! as the provenance. If the kernel font ever changes, this table
//! must be re-derived the same way (copy the `FONT` array out of
//! `rustos-fb/src/font.rs`); the `glyph_a_matches_kernel_shape`
//! test pins the shape of at least one glyph against the kernel's
//! documented rows.
//!
//! Bytes outside the printable range draw [`BLOCK`] (a solid
//! block), matching the kernel console's treatment of
//! non-printables.
//!
//! ## Cell size: 8x16
//!
//! One text cell is 8 px wide and 16 px tall: each 8-row glyph is
//! drawn doubled vertically (glyph row `y` lands at pixel rows
//! `2y` and `2y+1`), exactly like the kernel framebuffer console
//! (`Framebuffer::draw_glyph`). At the 256x256 relay cap that is
//! 32 columns x 16 rows. The 8x8 alternative (32x32) was rejected:
//! 8 px tall glyphs are hard to read, and matching the kernel
//! console's cell keeps the terminal visually consistent with the
//! serial/kernel console the user already sees.
//!
//! ## Pixel format
//!
//! Bgr words, the framebuffer's format: blue in the low byte, red
//! in the third (`pack_bgr`). `0x00RRGGBB` as a word is NOT the
//! same thing — pass colours through [`bgr`] (or the `*_WORD`
//! constants) so the channels land in the right bytes.

#![cfg_attr(not(test), no_std)]

/// Width of one glyph / text cell, in pixels.
pub const GLYPH_WIDTH: usize = 8;
/// Rows per glyph in the table.
pub const GLYPH_HEIGHT: usize = 8;
/// Width of one text cell, in pixels (== glyph width).
pub const CELL_WIDTH: usize = 8;
/// Height of one text cell, in pixels (glyph rows doubled).
pub const CELL_HEIGHT: usize = 16;

/// Solid block, drawn for non-printable bytes (same role as the
/// kernel console's block).
pub const BLOCK: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

/// Glyph bitmaps for ASCII `0x20` (space) through `0x7E` (`~`), in
/// order. Index with `ch - 0x20`. Re-derived from
/// `rustos-fb/src/font.rs` (see the module docs) — do not edit by
/// hand; re-copy from the kernel font instead.
pub const FONT: [[u8; 8]; 95] = [
    // 0x20 ' '
    [0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x21 '!'
    [0b00011000, 0b00011000, 0b00011000, 0b00011000, 0b00011000, 0b00000000, 0b00011000, 0b00000000],
    // 0x22 '"'
    [0b01100110, 0b01100110, 0b01100110, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x23 '#'
    [0b01001010, 0b01001010, 0b01111110, 0b01001010, 0b01001010, 0b01111110, 0b01001010, 0b01001010],
    // 0x24 '$'
    [0b00011000, 0b00111110, 0b01101000, 0b00111100, 0b00010110, 0b01111100, 0b00011000, 0b00000000],
    // 0x25 '%'
    [0b01100010, 0b01100100, 0b00001000, 0b00010000, 0b00100000, 0b01000110, 0b01000110, 0b00000000],
    // 0x26 '&'
    [0b00111100, 0b01000010, 0b01000010, 0b00111100, 0b01010010, 0b01000100, 0b01000010, 0b00111101],
    // 0x27 '\''
    [0b00011000, 0b00011000, 0b00110000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x28 '('
    [0b00001100, 0b00011000, 0b00110000, 0b00110000, 0b00110000, 0b00110000, 0b00011000, 0b00001100],
    // 0x29 ')'
    [0b00110000, 0b00011000, 0b00001100, 0b00001100, 0b00001100, 0b00001100, 0b00011000, 0b00110000],
    // 0x2A '*'
    [0b00000000, 0b01000100, 0b00101000, 0b01111100, 0b00101000, 0b01000100, 0b00000000, 0b00000000],
    // 0x2B '+'
    [0b00000000, 0b00010000, 0b00010000, 0b01111100, 0b00010000, 0b00010000, 0b00000000, 0b00000000],
    // 0x2C ','
    [0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00011000, 0b00011000, 0b00110000],
    // 0x2D '-'
    [0b00000000, 0b00000000, 0b00000000, 0b01111100, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x2E '.'
    [0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00011000, 0b00011000, 0b00000000],
    // 0x2F '/'
    [0b00000010, 0b00000100, 0b00001000, 0b00010000, 0b00100000, 0b01000000, 0b10000000, 0b00000000],
    // 0x30 '0'
    [0b00111100, 0b01000010, 0b01000010, 0b01000110, 0b01001010, 0b01010010, 0b01100010, 0b00111100],
    // 0x31 '1'
    [0b00010000, 0b00110000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00111000, 0b00000000],
    // 0x32 '2'
    [0b00111100, 0b01000010, 0b00000010, 0b00011100, 0b00100000, 0b01000000, 0b01111110, 0b00000000],
    // 0x33 '3'
    [0b00111100, 0b01000010, 0b00000010, 0b00011100, 0b00000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x34 '4'
    [0b00000100, 0b00001100, 0b00010100, 0b00100100, 0b01111110, 0b00000100, 0b00000100, 0b00000000],
    // 0x35 '5'
    [0b01111110, 0b01000000, 0b01111100, 0b00000010, 0b00000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x36 '6'
    [0b00111100, 0b01000000, 0b01000000, 0b01111100, 0b01000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x37 '7'
    [0b01111110, 0b00000010, 0b00000100, 0b00001000, 0b00010000, 0b00010000, 0b00010000, 0b00000000],
    // 0x38 '8'
    [0b00111100, 0b01000010, 0b01000010, 0b00111100, 0b01000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x39 '9'
    [0b00111100, 0b01000010, 0b01000010, 0b00111110, 0b00000010, 0b00000010, 0b00111100, 0b00000000],
    // 0x3A ':'
    [0b00000000, 0b00011000, 0b00011000, 0b00000000, 0b00011000, 0b00011000, 0b00000000, 0b00000000],
    // 0x3B ';'
    [0b00000000, 0b00011000, 0b00011000, 0b00000000, 0b00011000, 0b00011000, 0b00110000, 0b00000000],
    // 0x3C '<'
    [0b00001000, 0b00010000, 0b00100000, 0b01000000, 0b00100000, 0b00010000, 0b00001000, 0b00000000],
    // 0x3D '='
    [0b00000000, 0b00000000, 0b01111110, 0b00000000, 0b01111110, 0b00000000, 0b00000000, 0b00000000],
    // 0x3E '>'
    [0b00010000, 0b00001000, 0b00000100, 0b00000010, 0b00000100, 0b00001000, 0b00010000, 0b00000000],
    // 0x3F '?'
    [0b00111100, 0b01000010, 0b00000010, 0b00011100, 0b00010000, 0b00000000, 0b00010000, 0b00000000],
    // 0x40 '@'
    [0b00111100, 0b01000010, 0b01011110, 0b01010110, 0b01011100, 0b01000000, 0b00111110, 0b00000000],
    // 0x41 'A'
    [0b00111100, 0b01000010, 0b01000010, 0b01111110, 0b01000010, 0b01000010, 0b01000010, 0b00000000],
    // 0x42 'B'
    [0b01111100, 0b01000010, 0b01000010, 0b01111100, 0b01000010, 0b01000010, 0b01111100, 0b00000000],
    // 0x43 'C'
    [0b00111100, 0b01000010, 0b01000000, 0b01000000, 0b01000000, 0b01000010, 0b00111100, 0b00000000],
    // 0x44 'D'
    [0b01111000, 0b01000100, 0b01000010, 0b01000010, 0b01000010, 0b01000100, 0b01111000, 0b00000000],
    // 0x45 'E'
    [0b01111110, 0b01000000, 0b01000000, 0b01111100, 0b01000000, 0b01000000, 0b01111110, 0b00000000],
    // 0x46 'F'
    [0b01111110, 0b01000000, 0b01000000, 0b01111100, 0b01000000, 0b01000000, 0b01000000, 0b00000000],
    // 0x47 'G'
    [0b00111100, 0b01000010, 0b01000000, 0b01001110, 0b01000010, 0b01000010, 0b00111110, 0b00000000],
    // 0x48 'H'
    [0b01000010, 0b01000010, 0b01000010, 0b01111110, 0b01000010, 0b01000010, 0b01000010, 0b00000000],
    // 0x49 'I'
    [0b00111000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00111000, 0b00000000],
    // 0x4A 'J'
    [0b00011110, 0b00000010, 0b00000010, 0b00000010, 0b00000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x4B 'K'
    [0b01000010, 0b01000100, 0b01001000, 0b01110000, 0b01001000, 0b01000100, 0b01000010, 0b00000000],
    // 0x4C 'L'
    [0b01000000, 0b01000000, 0b01000000, 0b01000000, 0b01000000, 0b01000000, 0b01111110, 0b00000000],
    // 0x4D 'M'
    [0b01000010, 0b01100110, 0b01011010, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00000000],
    // 0x4E 'N'
    [0b01000010, 0b01100010, 0b01010010, 0b01001010, 0b01000110, 0b01000010, 0b01000010, 0b00000000],
    // 0x4F 'O'
    [0b00111100, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x50 'P'
    [0b01111100, 0b01000010, 0b01000010, 0b01111100, 0b01000000, 0b01000000, 0b01000000, 0b00000000],
    // 0x51 'Q'
    [0b00111100, 0b01000010, 0b01000010, 0b01000010, 0b01001010, 0b01000100, 0b00111010, 0b00000000],
    // 0x52 'R'
    [0b01111100, 0b01000010, 0b01000010, 0b01111100, 0b01001000, 0b01000100, 0b01000010, 0b00000000],
    // 0x53 'S'
    [0b00111110, 0b01000000, 0b01000000, 0b00111100, 0b00000010, 0b00000010, 0b01111100, 0b00000000],
    // 0x54 'T'
    [0b01111110, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00000000],
    // 0x55 'U'
    [0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x56 'V'
    [0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00100100, 0b00011000, 0b00000000],
    // 0x57 'W'
    [0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b01011010, 0b01100110, 0b01000010, 0b00000000],
    // 0x58 'X'
    [0b01000010, 0b01000010, 0b00100100, 0b00011000, 0b00100100, 0b01000010, 0b01000010, 0b00000000],
    // 0x59 'Y'
    [0b01000010, 0b01000010, 0b00100100, 0b00011000, 0b00010000, 0b00010000, 0b00010000, 0b00000000],
    // 0x5A 'Z'
    [0b01111110, 0b00000010, 0b00000100, 0b00001000, 0b00010000, 0b00100000, 0b01111110, 0b00000000],
    // 0x5B '['
    [0b00111100, 0b00110000, 0b00110000, 0b00110000, 0b00110000, 0b00110000, 0b00111100, 0b00000000],
    // 0x5C '\'
    [0b10000000, 0b01000000, 0b00100000, 0b00010000, 0b00001000, 0b00000100, 0b00000010, 0b00000000],
    // 0x5D ']'
    [0b00111100, 0b00001100, 0b00001100, 0b00001100, 0b00001100, 0b00001100, 0b00111100, 0b00000000],
    // 0x5E '^'
    [0b00010000, 0b00101000, 0b01000100, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x5F '_'
    [0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b01111111, 0b00000000],
    // 0x60 '`'
    [0b00011000, 0b00011000, 0b00001100, 0b00000000, 0b00000000, 0b00000000, 0b00000000, 0b00000000],
    // 0x61 'a'
    [0b00000000, 0b00000000, 0b00111100, 0b00000010, 0b00111110, 0b01000010, 0b00111110, 0b00000000],
    // 0x62 'b'
    [0b01000000, 0b01000000, 0b01111100, 0b01000010, 0b01000010, 0b01000010, 0b01111100, 0b00000000],
    // 0x63 'c'
    [0b00000000, 0b00000000, 0b00111100, 0b01000000, 0b01000000, 0b01000000, 0b00111100, 0b00000000],
    // 0x64 'd'
    [0b00000010, 0b00000010, 0b00111110, 0b01000010, 0b01000010, 0b01000010, 0b00111110, 0b00000000],
    // 0x65 'e'
    [0b00000000, 0b00000000, 0b00111100, 0b01000010, 0b01111110, 0b01000000, 0b00111100, 0b00000000],
    // 0x66 'f'
    [0b00001100, 0b00010000, 0b00010000, 0b00111100, 0b00010000, 0b00010000, 0b00010000, 0b00000000],
    // 0x67 'g'
    [0b00000000, 0b00000000, 0b00111110, 0b01000010, 0b01000010, 0b00111110, 0b00000010, 0b00111100],
    // 0x68 'h'
    [0b01000000, 0b01000000, 0b01111100, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00000000],
    // 0x69 'i'
    [0b00010000, 0b00000000, 0b00110000, 0b00010000, 0b00010000, 0b00010000, 0b00111000, 0b00000000],
    // 0x6A 'j'
    [0b00000100, 0b00000000, 0b00001100, 0b00000100, 0b00000100, 0b00000100, 0b01000100, 0b00110000],
    // 0x6B 'k'
    [0b01000000, 0b01000000, 0b01000100, 0b01001000, 0b01110000, 0b01001000, 0b01000100, 0b00000000],
    // 0x6C 'l'
    [0b00110000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00111000, 0b00000000],
    // 0x6D 'm'
    [0b00000000, 0b00000000, 0b01101100, 0b01010010, 0b01010010, 0b01010010, 0b01010010, 0b00000000],
    // 0x6E 'n'
    [0b00000000, 0b00000000, 0b01111100, 0b01000010, 0b01000010, 0b01000010, 0b01000010, 0b00000000],
    // 0x6F 'o'
    [0b00000000, 0b00000000, 0b00111100, 0b01000010, 0b01000010, 0b01000010, 0b00111100, 0b00000000],
    // 0x70 'p'
    [0b00000000, 0b00000000, 0b01111100, 0b01000010, 0b01000010, 0b01111100, 0b01000000, 0b01000000],
    // 0x71 'q'
    [0b00000000, 0b00000000, 0b00111110, 0b01000010, 0b01000010, 0b00111110, 0b00000010, 0b00000010],
    // 0x72 'r'
    [0b00000000, 0b00000000, 0b01011100, 0b01100010, 0b01000000, 0b01000000, 0b01000000, 0b00000000],
    // 0x73 's'
    [0b00000000, 0b00000000, 0b00111110, 0b01000000, 0b00111100, 0b00000010, 0b01111100, 0b00000000],
    // 0x74 't'
    [0b00010000, 0b00010000, 0b00111100, 0b00010000, 0b00010000, 0b00010000, 0b00001100, 0b00000000],
    // 0x75 'u'
    [0b00000000, 0b00000000, 0b01000010, 0b01000010, 0b01000010, 0b01000110, 0b00111010, 0b00000000],
    // 0x76 'v'
    [0b00000000, 0b00000000, 0b01000010, 0b01000010, 0b01000010, 0b00100100, 0b00011000, 0b00000000],
    // 0x77 'w'
    [0b00000000, 0b00000000, 0b01000010, 0b01000010, 0b01011010, 0b01011010, 0b00100100, 0b00000000],
    // 0x78 'x'
    [0b00000000, 0b00000000, 0b01000010, 0b00100100, 0b00011000, 0b00100100, 0b01000010, 0b00000000],
    // 0x79 'y'
    [0b00000000, 0b00000000, 0b01000010, 0b01000010, 0b00111110, 0b00000010, 0b00000010, 0b00111100],
    // 0x7A 'z'
    [0b00000000, 0b00000000, 0b01111110, 0b00000100, 0b00001000, 0b00010000, 0b01111110, 0b00000000],
    // 0x7B '{'
    [0b00001100, 0b00010000, 0b00010000, 0b01110000, 0b00010000, 0b00010000, 0b00001100, 0b00000000],
    // 0x7C '|'
    [0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00010000, 0b00000000],
    // 0x7D '}'
    [0b00110000, 0b00001000, 0b00001000, 0b00001110, 0b00001000, 0b00001000, 0b00110000, 0b00000000],
    // 0x7E '~'
    [0b00000000, 0b00000000, 0b00110110, 0b01001100, 0b00000000, 0b00000000, 0b00000000, 0b00000000],];

// ---------------------------------------------------------------------------
// Drawing primitives
// ---------------------------------------------------------------------------
/// The glyph for one byte: the table row for printable ASCII,
/// [`BLOCK`] for anything else.
pub fn glyph_for(ch: u8) -> [u8; 8] {
    if (0x20..=0x7E).contains(&ch) {
        FONT[(ch - 0x20) as usize]
    } else {
        BLOCK
    }
}

/// Pack an (r, g, b) triple into one Bgr pixel word (blue in the
/// low byte, red in the third) — the framebuffer's format.
pub const fn bgr(r: u8, g: u8, b: u8) -> u32 {
    (b as u32) | ((g as u32) << 8) | ((r as u32) << 16)
}

/// White foreground, as a Bgr word.
pub const WHITE: u32 = bgr(255, 255, 255);
/// Black, as a Bgr word.
pub const BLACK: u32 = bgr(0, 0, 0);
/// The compositor's dark-slate background (`#1E2A3A`), as a Bgr word.
pub const SLATE_BG: u32 = bgr(0x1E, 0x2A, 0x3A);

/// Text columns that fit in a surface `width` px wide (8 px cells).
pub const fn text_cols(width: usize) -> usize {
    width / CELL_WIDTH
}

/// Text rows that fit in a surface `height` px tall (16 px cells).
pub const fn text_rows(height: usize) -> usize {
    height / CELL_HEIGHT
}

/// Pixel width of `text` rendered in this font: one 8 px cell per
/// byte (non-ASCII bytes count as one block cell each, like the
/// renderer draws them).
pub fn text_width(text: &str) -> usize {
    text.bytes().count() * CELL_WIDTH
}

/// Set one pixel, silently ignoring out-of-bounds coordinates
/// (clipping is the caller's friend: lines and rects may start
/// off-surface).
fn set_pixel(buf: &mut [u32], width: usize, height: usize, x: i32, y: i32, color: u32) {
    if x < 0 || y < 0 || x as usize >= width || y as usize >= height {
        return;
    }
    let idx = (y as usize) * width + (x as usize);
    if idx < buf.len() {
        buf[idx] = color;
    }
}

/// Fill a rectangle with `color`, clipped to the surface. `x`/`y`
/// may be negative (the rect may start off-surface); a zero or
/// negative width/height, or a rect entirely off-surface, draws
/// nothing.
pub fn fill_rect(
    buf: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: u32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(width as i32);
    let y1 = (y + h).min(height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for yy in y0..y1 {
        let row = (yy as usize) * width;
        for xx in x0..x1 {
            buf[row + (xx as usize)] = color;
        }
    }
}

/// Draw a line from (`x0`, `y0`) to (`x1`, `y1`) with Bresenham's
/// algorithm, clipped pixel-by-pixel (endpoints may be
/// off-surface). Both endpoints are drawn, so a zero-length line
/// is one pixel.
pub fn draw_line(
    buf: &mut [u32],
    width: usize,
    height: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: u32,
) {
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx: i32 = if x0 < x1 { 1 } else { -1 };
    let sy: i32 = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    let (mut x, mut y) = (x0, y0);
    loop {
        set_pixel(buf, width, height, x, y, color);
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Draw one glyph into the 8x16 cell with its top-left corner at
/// pixel (`x`, `y`): glyph row `gy` lands at pixel rows `2*gy`
/// and `2*gy+1` (doubled vertically, like the kernel console).
/// Set bits draw `fg`, clear bits draw `bg` (the cell is fully
/// painted, background included). Pixels outside the surface are
/// clipped; a cell entirely off-surface draws nothing.
pub fn draw_glyph(
    buf: &mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    ch: u8,
    fg: u32,
    bg: u32,
) {
    let glyph = glyph_for(ch);
    for (gy, bits) in glyph.iter().enumerate() {
        for gx in 0..GLYPH_WIDTH {
            let on = bits & (0x80 >> gx) != 0;
            let color = if on { fg } else { bg };
            let px = x + gx;
            let py0 = y + gy * 2;
            set_pixel(buf, width, height, px as i32, py0 as i32, color);
            set_pixel(buf, width, height, px as i32, (py0 + 1) as i32, color);
        }
    }
}

/// Draw `text` left to right starting at pixel (`x`, `y`), one
/// 8x16 cell per byte (no newline handling — the caller lays out
/// lines). Stops at the surface's right edge (a glyph that does
/// not fully fit is clipped, not wrapped). Returns the pixel
/// width actually drawn (cells drawn * 8, so a caller can chain
/// runs).
pub fn draw_text(
    buf: &mut [u32],
    width: usize,
    height: usize,
    mut x: usize,
    y: usize,
    text: &str,
    fg: u32,
    bg: u32,
) -> usize {
    let mut drawn = 0usize;
    for &b in text.as_bytes() {
        if x >= width {
            break;
        }
        draw_glyph(buf, width, height, x, y, b, fg, bg);
        x += CELL_WIDTH;
        drawn += CELL_WIDTH;
    }
    drawn
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small fake surface: 32x32 px (4 cols x 2 rows of cells).
    fn surface(w: usize, h: usize) -> Vec<u32> {
        vec![BLACK; w * h]
    }

    fn px(s: &[u32], w: usize, x: usize, y: usize) -> u32 {
        s[y * w + x]
    }

    #[test]
    fn glyph_a_matches_kernel_shape_exact_pixels() {
        // 'A' row 0 is 0b00111100 (kernel font.rs): pixels x=2..=5
        // set, x=0,1,6,7 clear — each glyph row drawn twice.
        let mut s = surface(32, 32);
        draw_glyph(&mut s, 32, 32, 0, 0, b'A', WHITE, BLACK);
        assert_eq!(px(&s, 32, 2, 0), WHITE);
        assert_eq!(px(&s, 32, 5, 0), WHITE);
        assert_eq!(px(&s, 32, 2, 1), WHITE, "row doubled");
        assert_eq!(px(&s, 32, 5, 1), WHITE, "row doubled");
        assert_eq!(px(&s, 32, 0, 0), BLACK);
        assert_eq!(px(&s, 32, 1, 0), BLACK);
        assert_eq!(px(&s, 32, 6, 0), BLACK);
        assert_eq!(px(&s, 32, 7, 0), BLACK);
        // Row 1 of 'A' is 0b01000010: x=1 and x=6 set, at y=2,3.
        assert_eq!(px(&s, 32, 1, 2), WHITE);
        assert_eq!(px(&s, 32, 6, 3), WHITE);
        assert_eq!(px(&s, 32, 3, 2), BLACK);
        // The cell is 16 tall: the last glyph row (row 7, blank
        // for 'A') lands at y=14,15 — still background.
        assert_eq!(px(&s, 32, 2, 14), BLACK);
        assert_eq!(px(&s, 32, 2, 15), BLACK);
    }

    #[test]
    fn non_printable_draws_a_solid_block_and_space_is_blank() {
        let mut s = surface(32, 32);
        draw_glyph(&mut s, 32, 32, 0, 0, 0x01, WHITE, BLACK);
        // BLOCK is all set bits: every pixel of the cell is fg.
        for y in 0..16 {
            for x in 0..8 {
                assert_eq!(px(&s, 32, x, y), WHITE, "block pixel {x},{y}");
            }
        }
        let mut s = surface(32, 32);
        draw_glyph(&mut s, 32, 32, 0, 0, b' ', WHITE, BLACK);
        for y in 0..16 {
            for x in 0..8 {
                assert_eq!(px(&s, 32, x, y), BLACK, "space pixel {x},{y}");
            }
        }
        // 0x7F (DEL) is outside the printable range too.
        assert_eq!(glyph_for(0x7f), BLOCK);
        assert_eq!(glyph_for(b'~'), FONT[94]);
        assert_eq!(glyph_for(b' '), FONT[0]);
    }

    #[test]
    fn draw_text_renders_known_string_exact_pixels() {
        // "Hi": 'H' row 0 is 0b01000010 (x=1,6 set), 'i' row 0 is
        // 0b00010000 (x=3 set) — at cell x=8 for the second char.
        let mut s = surface(32, 32);
        let w = draw_text(&mut s, 32, 32, 0, 0, "Hi", WHITE, BLACK);
        assert_eq!(w, 16);
        assert_eq!(px(&s, 32, 1, 0), WHITE, "H row 0");
        assert_eq!(px(&s, 32, 6, 0), WHITE, "H row 0");
        assert_eq!(px(&s, 32, 0, 0), BLACK, "H row 0");
        assert_eq!(px(&s, 32, 8 + 3, 0), WHITE, "i row 0");
        assert_eq!(px(&s, 32, 8 + 3, 1), WHITE, "i row doubled");
        assert_eq!(px(&s, 32, 8 + 0, 0), BLACK, "i row 0");
        // 'H' row 3 is 0b01111110: x=1..=6 set at y=6,7.
        assert_eq!(px(&s, 32, 1, 6), WHITE);
        assert_eq!(px(&s, 32, 6, 7), WHITE);
        assert_eq!(px(&s, 32, 0, 6), BLACK);
        // Nothing leaked into the second text row (y >= 16).
        assert!(s[16 * 32..].iter().all(|&p| p == BLACK));
    }

    #[test]
    fn text_width_and_grid_sizes() {
        assert_eq!(text_width(""), 0);
        assert_eq!(text_width("rustos> "), 64);
        assert_eq!(text_width("Hi"), 16);
        assert_eq!(text_cols(256), 32);
        assert_eq!(text_rows(256), 16);
        assert_eq!(text_cols(255), 31);
        assert_eq!(text_rows(255), 15);
    }

    #[test]
    fn bgr_packs_blue_low_red_high() {
        // (255,0,0) red -> 0x00FF0000; (0,0,255) blue -> 0x000000FF.
        assert_eq!(bgr(255, 0, 0), 0x00FF_0000);
        assert_eq!(bgr(0, 255, 0), 0x0000_FF00);
        assert_eq!(bgr(0, 0, 255), 0x0000_00FF);
        assert_eq!(bgr(0x1E, 0x2A, 0x3A), SLATE_BG);
    }

    #[test]
    fn fill_rect_fills_and_clips() {
        let mut s = surface(16, 16);
        fill_rect(&mut s, 16, 16, 2, 3, 4, 5, WHITE);
        assert_eq!(px(&s, 16, 2, 3), WHITE);
        assert_eq!(px(&s, 16, 5, 7), WHITE);
        assert_eq!(px(&s, 16, 1, 3), BLACK);
        assert_eq!(px(&s, 16, 6, 3), BLACK);
        assert_eq!(px(&s, 16, 2, 8), BLACK);
        // Negative origin: only the on-surface part is painted.
        let mut s = surface(16, 16);
        fill_rect(&mut s, 16, 16, -2, -2, 4, 4, WHITE);
        assert_eq!(px(&s, 16, 0, 0), WHITE);
        assert_eq!(px(&s, 16, 1, 1), WHITE);
        assert_eq!(px(&s, 16, 2, 2), BLACK);
        // Past the far edge: clipped, no panic, nothing painted.
        let mut s = surface(16, 16);
        fill_rect(&mut s, 16, 16, 20, 20, 4, 4, WHITE);
        assert!(s.iter().all(|&p| p == BLACK));
        // Zero / negative size: nothing.
        let mut s = surface(16, 16);
        fill_rect(&mut s, 16, 16, 0, 0, 0, 5, WHITE);
        fill_rect(&mut s, 16, 16, 0, 0, 5, -1, WHITE);
        assert!(s.iter().all(|&p| p == BLACK));
    }

    #[test]
    fn draw_line_covers_horizontal_vertical_diagonal_and_steep() {
        // Horizontal.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, 2, 5, 6, 5, WHITE);
        for x in 2..=6 {
            assert_eq!(px(&s, 16, x, 5), WHITE);
        }
        assert_eq!(px(&s, 16, 1, 5), BLACK);
        assert_eq!(px(&s, 16, 7, 5), BLACK);
        // Vertical.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, 3, 1, 3, 4, WHITE);
        for y in 1..=4 {
            assert_eq!(px(&s, 16, 3, y), WHITE);
        }
        assert_eq!(px(&s, 16, 3, 0), BLACK);
        // Diagonal: both endpoints and the middle are set.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, 0, 0, 5, 5, WHITE);
        for i in 0..=5 {
            assert_eq!(px(&s, 16, i, i), WHITE, "diag {i}");
        }
        // Steep: every row between the endpoints gets a pixel.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, 2, 0, 3, 6, WHITE);
        for y in 0..=6 {
            assert!(
                (2..=3).any(|x| px(&s, 16, x, y) == WHITE),
                "steep line missing row {y}"
            );
        }
        assert_eq!(px(&s, 16, 2, 0), WHITE);
        assert_eq!(px(&s, 16, 3, 6), WHITE);
        // Zero-length: exactly one pixel.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, 4, 4, 4, 4, WHITE);
        assert_eq!(px(&s, 16, 4, 4), WHITE);
        assert_eq!(s.iter().filter(|&&p| p == WHITE).count(), 1);
        // Off-surface endpoints clip instead of panicking.
        let mut s = surface(16, 16);
        draw_line(&mut s, 16, 16, -5, 8, 20, 8, WHITE);
        for x in 0..16 {
            assert_eq!(px(&s, 16, x, 8), WHITE);
        }
    }

    #[test]
    fn draw_text_stops_at_the_right_edge() {
        // 32 px wide: four cells fit; the fifth byte is dropped.
        let mut s = surface(32, 32);
        let w = draw_text(&mut s, 32, 32, 0, 0, "ABCDE", WHITE, BLACK);
        assert_eq!(w, 32);
        // 'D' (4th cell, x=24) rendered; 'E' (x=32) not started.
        assert_eq!(px(&s, 32, 24 + 1, 0), WHITE, "D row 0 has x=1");
        // Starting mid-surface: only the cells that fit are drawn.
        let mut s = surface(32, 32);
        let w = draw_text(&mut s, 32, 32, 24, 0, "AB", WHITE, BLACK);
        assert_eq!(w, 8);
    }

    #[test]
    fn draw_glyph_off_surface_is_a_noop() {
        let mut s = surface(16, 16);
        draw_glyph(&mut s, 16, 16, 100, 100, b'A', WHITE, BLACK);
        assert!(s.iter().all(|&p| p == BLACK));
    }
}
