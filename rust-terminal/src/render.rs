//! Render the terminal's visible screen into an ARGB8888 pixel
//! buffer (bytes per pixel `[B, G, R, A]` in memory — the layout
//! the compositor's `read_pixels` expects).
//!
//! One cell is a 5x7 glyph at scale 2: 12 px wide (5*2 glyph +
//! 2 px spacing) by 14 px tall. The window size decides the
//! grid: `cols = width / 12`, `rows = height / 14` (floored, at
//! least 1x1). The cursor is a solid block — the cursor cell
//! drawn with foreground and background swapped — and it does
//! NOT blink: a blinking cursor would need a timer in the event
//! loop and would make the pixels time-dependent, which the
//! tests assert against. A solid cursor is the documented
//! first-slice choice.

use rust_shell::font::{glyph, CHAR_HEIGHT, CHAR_WIDTH};

use crate::term::{Cell, Color, Terminal, DEFAULT_BG};

/// Pixel scale of one glyph (2: a 5x7 glyph becomes 10x14, plus
/// spacing).
pub const SCALE: i32 = 2;

/// Pixel width of one cell (glyph width + spacing, scaled).
pub const CELL_W: i32 = CHAR_WIDTH * SCALE; // 12
/// Pixel height of one cell (glyph height, scaled).
pub const CELL_H: i32 = CHAR_HEIGHT * SCALE; // 14

/// Columns that fit in a window `width` px wide (at least 1).
pub fn cols_for(width: i32) -> usize {
    ((width / CELL_W).max(1)) as usize
}

/// Rows that fit in a window `height` px tall (at least 1).
pub fn rows_for(height: i32) -> usize {
    ((height / CELL_H).max(1)) as usize
}

/// Render the terminal's visible screen into a
/// `width * height * 4` byte buffer. Cells past the grid (when
/// the window is not an exact multiple of the cell size) stay
/// the default background.
pub fn render(term: &Terminal, width: i32, height: i32) -> Vec<u8> {
    let mut px = vec![0u8; (width * height * 4).max(0) as usize];
    let mut canvas = Canvas {
        px: &mut px,
        width,
        height,
    };
    canvas.fill_rect(0, 0, width, height, DEFAULT_BG);
    for y in 0..term.rows {
        for x in 0..term.cols {
            let Some(cell) = term.cell(x, y) else {
                continue;
            };
            let is_cursor = x == term.cursor_x && y == term.cursor_y;
            canvas.draw_cell(x, y, cell, is_cursor);
        }
    }
    px
}

/// A pixel buffer plus its dimensions, so the drawing helpers
/// take a rectangle or a cell instead of eight arguments.
struct Canvas<'a> {
    px: &'a mut [u8],
    width: i32,
    height: i32,
}

impl Canvas<'_> {
    /// Fill a rectangle with `color`, clipped to the buffer.
    /// Coordinates outside the buffer are ignored, never a
    /// panic.
    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for row in y0..y1 {
            for col in x0..x1 {
                let i = ((row * self.width + col) * 4) as usize;
                // Stored B,G,R,A (the shm ARGB8888 memory layout).
                self.px[i] = color[2];
                self.px[i + 1] = color[1];
                self.px[i + 2] = color[0];
                self.px[i + 3] = color[3];
            }
        }
    }

    /// Draw one cell at grid position (`gx`, `gy`): its
    /// background, then its glyph in its foreground color. The
    /// cursor cell is drawn inverted (foreground as background,
    /// glyph in the cell's background color) — a solid block
    /// cursor.
    fn draw_cell(&mut self, gx: usize, gy: usize, cell: Cell, is_cursor: bool) {
        let x = (gx as i32) * CELL_W;
        let y = (gy as i32) * CELL_H;
        let (bg, fg) = if is_cursor {
            (cell.fg, cell.bg)
        } else {
            (cell.bg, cell.fg)
        };
        self.fill_rect(x, y, CELL_W, CELL_H, bg);
        let g = glyph(cell.ch);
        for row in 0..7 {
            for col in 0..5 {
                if g[row as usize] & (1 << (4 - col)) != 0 {
                    self.fill_rect(x + col * SCALE, y + row * SCALE, SCALE, SCALE, fg);
                }
            }
        }
    }
}

/// Pixel (R,G,B,A) at (`x`, `y`) in a rendered buffer. Test
/// helper — the renderer stores B,G,R,A.
#[cfg(test)]
pub fn pixel_at(px: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [px[i + 2], px[i + 1], px[i], px[i + 3]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{DEFAULT_FG, PALETTE};

    #[test]
    fn grid_size_comes_from_window_size() {
        assert_eq!(cols_for(640), 53);
        assert_eq!(rows_for(400), 28);
        assert_eq!(cols_for(100), 8);
        assert_eq!(rows_for(20), 1);
        // Smaller than one cell still yields 1x1.
        assert_eq!(cols_for(5), 1);
        assert_eq!(rows_for(5), 1);
    }

    #[test]
    fn text_renders_white_on_dark_and_cursor_inverts() {
        let mut term = Terminal::new(cols_for(640), rows_for(400));
        term.feed(b"A");
        let px = render(&term, 640, 400);
        assert_eq!(px.len(), 640 * 400 * 4);
        // 'A' at cell (0,0): glyph row 0 is 01110 — column 1
        // is set at scale 2, so pixel (2, 0) is white text.
        assert_eq!(pixel_at(&px, 640, 2, 0), DEFAULT_FG);
        // The cell background (a gap pixel) is dark grey.
        assert_eq!(pixel_at(&px, 640, 0, 0), DEFAULT_BG);
        // The cursor sits on cell (1,0) after the 'A': the
        // whole cell is inverted — background white, so the
        // cell's top-left pixel is the (white) foreground.
        assert_eq!(pixel_at(&px, 640, 12, 0), DEFAULT_FG);
        // A cell further right is untouched dark grey.
        assert_eq!(pixel_at(&px, 640, 24, 0), DEFAULT_BG);
    }

    #[test]
    fn sgr_colors_reach_the_pixels() {
        let mut term = Terminal::new(cols_for(640), rows_for(400));
        term.feed(b"\x1b[31mR");
        let px = render(&term, 640, 400);
        // 'R' glyph row 0 is 11110 — column 0 set.
        assert_eq!(pixel_at(&px, 640, 0, 0), PALETTE[1]);
    }

    #[test]
    fn clear_screen_empties_the_pixels() {
        let mut term = Terminal::new(cols_for(640), rows_for(400));
        term.feed(b"hello");
        term.feed(b"\x1b[2J");
        let px = render(&term, 640, 400);
        // No white pixels left in a non-cursor cell: cell
        // (1,0) starts at x=12 and is untouched dark grey.
        assert_eq!(pixel_at(&px, 640, 14, 0), DEFAULT_BG);
        // The cursor is home (0,0): its cell is inverted, so
        // its top-left pixel is the foreground.
        assert_eq!(pixel_at(&px, 640, 0, 0), DEFAULT_FG);
    }
}
