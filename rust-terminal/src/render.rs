//! Render the terminal's current view into an ARGB8888 pixel
//! buffer (bytes per pixel `[B, G, R, A]` in memory — the layout
//! the compositor's `read_pixels` expects). The view is the live
//! screen, or the scrollback lines the user scrolled up to (see
//! [`crate::term::Terminal::scroll_view_up`]); in scrollback
//! mode the cursor is hidden and a scrollbar is drawn at the
//! window's right edge.
//!
//! While a search is open ([`render_search`] with a
//! [`crate::search::Search`]), the matches are highlighted in
//! the view — the current match in Pluto accent blue, the
//! others in ext purple — and the last grid row becomes the
//! search prompt (`/query  N of M`), drawn with the same 5x7
//! font. The live cursor is hidden while searching: the prompt
//! (with its own block cursor after the query) is the focus.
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

use crate::search::Search;
use crate::term::{Cell, Color, Terminal, DEFAULT_BG, DEFAULT_FG};

/// Pixel scale of one glyph (2: a 5x7 glyph becomes 10x14, plus
/// spacing).
pub const SCALE: i32 = 2;

/// Pixel width of one cell (glyph width + spacing, scaled).
pub const CELL_W: i32 = CHAR_WIDTH * SCALE; // 12
/// Pixel height of one cell (glyph height, scaled).
pub const CELL_H: i32 = CHAR_HEIGHT * SCALE; // 14

/// Width of the scrollbar strip at the window's right edge, in
/// px. It sits over the last column's 2 px spacing plus the
/// window's right slack (the grid is `cols * 12` px wide, the
/// window is usually a few px wider) — a glyph's pixels end 2
/// px before its cell does, so for the default 640 px window
/// the bar covers no glyph at all; for a width whose remainder
/// mod 12 is 0 or 1 it can nick the last column's rightmost
/// glyph pixels by at most 2 px, which is the accepted cost of
/// not shrinking the text grid for the bar.
pub const SCROLLBAR_W: i32 = 4;
/// The scrollbar track color (a touch darker than the
/// background).
pub const SCROLLBAR_TRACK: Color = [0x1E, 0x1E, 0x1E, 0xFF];
/// The scrollbar thumb color (Pluto accent blue `#3E88FF`).
pub const SCROLLBAR_THUMB: Color = [0x3E, 0x88, 0xFF, 0xFF];
/// Minimum thumb height, in px, so the thumb stays visible
/// when the scrollback is long.
pub const SCROLLBAR_MIN_THUMB: i32 = 8;

/// The current search match's background (Pluto accent blue
/// `#3E88FF` — the same blue as the scrollbar thumb).
pub const SEARCH_CURRENT: Color = [0x3E, 0x88, 0xFF, 0xFF];
/// Any other search match's background (Pluto ext purple
/// `#CF7DFF` — distinct from the current match at a glance).
pub const SEARCH_OTHER: Color = [0xCF, 0x7D, 0xFF, 0xFF];

/// The scrollbar thumb's (top, height) in px within a
/// `height`-tall window: the view shows `rows` of
/// `scrollback_len + rows` total lines, `view_offset` lines
/// above the live bottom. `None` when there is no scrollback
/// (no scrollbar is drawn — there is nothing to scroll).
/// The thumb is at the top when the view is at the oldest
/// lines, at the bottom when the view is live; its height is
/// proportional to `rows / total`, floored at
/// [`SCROLLBAR_MIN_THUMB`].
pub fn scrollbar_thumb(
    height: i32,
    rows: usize,
    scrollback_len: usize,
    view_offset: usize,
) -> Option<(i32, i32)> {
    if scrollback_len == 0 || height <= 0 {
        return None;
    }
    let total = scrollback_len + rows;
    let thumb_h = ((height * rows as i32) / total as i32)
        .max(SCROLLBAR_MIN_THUMB)
        .min(height);
    let offset = view_offset.min(scrollback_len);
    let top = (height - thumb_h) * (scrollback_len - offset) as i32 / scrollback_len as i32;
    Some((top, thumb_h))
}

/// Columns that fit in a window `width` px wide (at least 1).
pub fn cols_for(width: i32) -> usize {
    ((width / CELL_W).max(1)) as usize
}

/// Rows that fit in a window `height` px tall (at least 1).
pub fn rows_for(height: i32) -> usize {
    ((height / CELL_H).max(1)) as usize
}

/// Render the terminal's current view into a
/// `width * height * 4` byte buffer. Cells past the grid (when
/// the window is not an exact multiple of the cell size) stay
/// the default background. In scrollback mode the cursor is
/// not drawn — the live cursor is not in the view — and a
/// scrollbar is drawn at the right edge whenever the ring
/// holds any lines. No search: no highlights, no prompt row.
pub fn render(term: &Terminal, width: i32, height: i32) -> Vec<u8> {
    render_search(term, None, width, height)
}

/// Render the terminal's current view, with an open search
/// highlighted and its prompt on the last grid row. `search`
/// is `None` outside a search (same as [`render`]).
///
/// The highlights come from the search's matches in the
/// current document — they track the ring contents exactly,
/// because the client refreshes them on every pty drain. The
/// prompt row replaces the last view row while searching: a
/// match on the very last document line sits under it (see
/// [`crate::term::Terminal::show_line`]).
pub fn render_search(term: &Terminal, search: Option<&Search>, width: i32, height: i32) -> Vec<u8> {
    let mut px = vec![0u8; (width * height * 4).max(0) as usize];
    let mut canvas = Canvas {
        px: &mut px,
        width,
        height,
    };
    canvas.fill_rect(0, 0, width, height, DEFAULT_BG);
    let prompt_row = search.map(|_| term.rows - 1);
    for y in 0..term.rows {
        if Some(y) == prompt_row {
            continue;
        }
        for x in 0..term.cols {
            let Some(cell) = term.view_cell(x, y) else {
                continue;
            };
            let highlight = search.and_then(|s| highlight_for_cell(s, term.view_top_line() + y, x));
            // While searching the live cursor is hidden — the
            // prompt is the focus.
            let is_cursor = search.is_none()
                && !term.in_scrollback()
                && x == term.cursor_x
                && y == term.cursor_y;
            canvas.draw_cell(x, y, cell, is_cursor, highlight);
        }
    }
    if let Some(search) = search {
        draw_prompt(&mut canvas, term, search);
    }
    if let Some((top, thumb_h)) =
        scrollbar_thumb(height, term.rows, term.scrollback_len(), term.view_offset())
    {
        canvas.fill_rect(width - SCROLLBAR_W, 0, SCROLLBAR_W, height, SCROLLBAR_TRACK);
        canvas.fill_rect(
            width - SCROLLBAR_W,
            top,
            SCROLLBAR_W,
            thumb_h,
            SCROLLBAR_THUMB,
        );
    }
    px
}

/// The highlight color for the cell at column `x` of document
/// line `line`, if it is inside a search match: the current
/// match's blue, any other match's purple. `None` outside a
/// match. Matches are in document order, so the spans on one
/// line are found with two binary searches.
fn highlight_for_cell(search: &Search, line: usize, x: usize) -> Option<Color> {
    let matches = search.matches();
    let lo = matches.partition_point(|m| m.line < line);
    let hi = matches.partition_point(|m| m.line <= line);
    for (i, m) in matches[lo..hi].iter().enumerate() {
        if x >= m.start && x < m.end {
            let is_current = search.current_index() == Some(lo + i);
            return Some(if is_current {
                SEARCH_CURRENT
            } else {
                SEARCH_OTHER
            });
        }
    }
    None
}

/// Draw the search prompt on the last grid row: `/` + the
/// query + the status (`  N of M`, `  no match`, ...), with a
/// block cursor after the query. A query longer than the row
/// is truncated from the left (its tail is shown) so the
/// status stays visible; with a one-column window the prompt
/// is just `/`.
fn draw_prompt(canvas: &mut Canvas<'_>, term: &Terminal, search: &Search) {
    let cols = term.cols;
    let y = term.rows - 1;
    let status = search.status();
    let suffix = if status.is_empty() {
        String::new()
    } else {
        format!("  {status}")
    };
    let avail = cols.saturating_sub(1 + suffix.chars().count());
    let query = search.query();
    let shown: String = query
        .chars()
        .skip(query.chars().count().saturating_sub(avail))
        .collect();
    let mut text = String::with_capacity(1 + shown.chars().count() + suffix.chars().count());
    text.push('/');
    text.push_str(&shown);
    text.push_str(&suffix);
    for (x, c) in text.chars().enumerate() {
        canvas.draw_cell(
            x,
            y,
            Cell {
                ch: c,
                fg: DEFAULT_FG,
                bg: DEFAULT_BG,
            },
            false,
            None,
        );
    }
    // Block cursor after the query text (the cell right after
    // the shown query — the status, if any, starts two cells
    // further right, and the cursor takes the first of those
    // two spaces, so one blank cell stays between the cursor
    // and the status).
    let cursor_x = 1 + shown.chars().count();
    if cursor_x < cols {
        canvas.draw_cell(
            cursor_x,
            y,
            Cell {
                ch: ' ',
                fg: DEFAULT_FG,
                bg: DEFAULT_BG,
            },
            true,
            None,
        );
    }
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
    /// cursor. A search highlight overrides the cell's
    /// background (never its glyph color), so the match reads
    /// on the blue / purple ground.
    fn draw_cell(
        &mut self,
        gx: usize,
        gy: usize,
        cell: Cell,
        is_cursor: bool,
        highlight: Option<Color>,
    ) {
        let x = (gx as i32) * CELL_W;
        let y = (gy as i32) * CELL_H;
        let (bg, fg) = if is_cursor {
            (cell.fg, cell.bg)
        } else if let Some(hl) = highlight {
            (hl, cell.fg)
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

    #[test]
    fn scrollbar_thumb_geometry() {
        // No scrollback: no scrollbar at all.
        assert_eq!(scrollbar_thumb(400, 28, 0, 0), None);
        assert_eq!(scrollbar_thumb(0, 28, 10, 0), None);
        // 33 lines of scrollback, 28 rows, 400 px tall: the
        // thumb is 400*28/61 = 183 px.
        assert_eq!(scrollbar_thumb(400, 28, 33, 0), Some((217, 183)));
        // At the oldest lines the thumb is at the top.
        assert_eq!(scrollbar_thumb(400, 28, 33, 33), Some((0, 183)));
        // Halfway up it is (nearly) halfway down the track.
        assert_eq!(scrollbar_thumb(400, 28, 33, 16), Some((111, 183)));
        // A very long scrollback floors the thumb at the
        // minimum height instead of vanishing.
        assert_eq!(scrollbar_thumb(400, 28, 10000, 0), Some((392, 8)));
        assert_eq!(scrollbar_thumb(400, 28, 10000, 10000), Some((0, 8)));
    }

    #[test]
    fn scrollback_view_renders_older_lines_and_hides_the_cursor() {
        // Six lines in a 3-row terminal: scrollback holds
        // A, B, C, D; the screen holds E, F, blank; the live
        // cursor is at (0,2).
        let mut term = Terminal::new(10, 3);
        term.feed(b"A\r\nB\r\nC\r\nD\r\nE\r\nF\r\n");
        assert_eq!(term.scrollback_len(), 4);
        // Two lines up: the view is C, D, E.
        term.scroll_view_up(2);
        assert_eq!(term.view_text(), vec!["C", "D", "E"]);
        let px = render(&term, 120, 42);
        // Row 0 is 'C': glyph row 0 is 01110, so the
        // top-left pixel is the dark background. The live
        // screen's row 0 is 'E' (row 0 11111), whose
        // top-left pixel would be white.
        assert_eq!(pixel_at(&px, 120, 0, 0), DEFAULT_BG);
        // The cursor cell (0,2) shows 'E' in the view, and
        // the cursor is NOT drawn inverted there: 'E' row 0
        // col 0 is set, so a drawn cursor would make this
        // pixel dark (glyph in the cell's background); as
        // rendered it is white (glyph in the foreground).
        assert_eq!(pixel_at(&px, 120, 0, 28), DEFAULT_FG);
    }

    #[test]
    fn search_highlights_current_and_other_matches() {
        // Five rows, four lines fed: nothing scrolls, so the
        // view is the screen itself.
        let mut term = Terminal::new(20, 5);
        term.feed(b"apple pie\r\nbanana\r\napple tart\r\ncherry\r\n");
        let mut search = Search::new(0);
        let doc = term.document_text();
        search.set_query("apple".to_string(), &doc);
        assert_eq!(search.match_count(), 2);
        assert_eq!(search.current_match().unwrap().line, 0);
        let px = render_search(&term, Some(&search), 240, 70);
        // Row 0 is the current match: cell (0,0) is 'a' —
        // glyph row 0 is 01110, so the col-0 pixel is the cell
        // background, here the current-match blue.
        assert_eq!(pixel_at(&px, 240, 0, 0), SEARCH_CURRENT);
        // Row 2 is the other match: the same pixel is purple.
        assert_eq!(pixel_at(&px, 240, 0, 28), SEARCH_OTHER);
        // Row 1 ("banana") has no match: 'b' glyph row 0 is
        // 10000, so col 4 is a gap pixel — dark grey.
        assert_eq!(pixel_at(&px, 240, 8, 14), DEFAULT_BG);
        // Inside the match the glyph still draws in the cell's
        // foreground: lowercase 'a' glyph col 1 row 2 is set,
        // white (x-height, so row 2, not row 0).
        assert_eq!(pixel_at(&px, 240, 2, 4), DEFAULT_FG);
        // A cell past the match span keeps its own colors:
        // cell (5,0) is the space after "apple", dark grey.
        assert_eq!(pixel_at(&px, 240, 60, 0), DEFAULT_BG);
    }

    #[test]
    fn search_prompt_row_shows_query_and_status() {
        // Five rows, four lines fed: nothing scrolls.
        let mut term = Terminal::new(20, 5);
        term.feed(b"apple pie\r\nbanana\r\napple tart\r\ncherry\r\n");
        let mut search = Search::new(0);
        let doc = term.document_text();
        search.set_query("apple".to_string(), &doc);
        // The last row (row 4) is the prompt, not the screen's
        // blank last row: '/' at cell (0,4) — glyph row 0 col
        // 4 is set — and the status "1 of 2" starts at cell
        // 8 ('1' glyph row 0 col 2 set).
        let px = render_search(&term, Some(&search), 240, 70);
        assert_eq!(pixel_at(&px, 240, 8, 56), DEFAULT_FG);
        assert_eq!(pixel_at(&px, 240, 100, 56), DEFAULT_FG);
        // The query text renders too: lowercase 'a' at
        // cell (1,4), glyph row 2 col 1 set (x-height).
        assert_eq!(pixel_at(&px, 240, 14, 60), DEFAULT_FG);
        // The block cursor sits right after the query, at cell
        // (6,4): the whole cell is the inverted foreground.
        assert_eq!(pixel_at(&px, 240, 72, 56), DEFAULT_FG);
        // Without a search the last row is blank (the cursor
        // sits at (0,4), so the check pixel is in cell (1,4),
        // not the cursor cell): 'cherry' is on row 3, 'c'
        // glyph row 2 col 1 set at cell (0,3).
        let px = render(&term, 240, 70);
        assert_eq!(pixel_at(&px, 240, 2, 46), DEFAULT_FG);
        assert_eq!(pixel_at(&px, 240, 14, 56), DEFAULT_BG);
    }

    #[test]
    fn search_prompt_shows_no_match() {
        let mut term = Terminal::new(20, 4);
        term.feed(b"apple\r\n");
        let mut search = Search::new(0);
        let doc = term.document_text();
        search.set_query("zzz".to_string(), &doc);
        assert_eq!(search.status(), "no match");
        // "/zzz  no match": the status starts at cell 6, 'n'
        // glyph row 2 col 0 set (lowercase 'n' is x-height).
        let px = render_search(&term, Some(&search), 240, 56);
        assert_eq!(pixel_at(&px, 240, 72, 46), DEFAULT_FG);
    }

    #[test]
    fn search_prompt_truncates_a_long_query() {
        // A 10-column window, a 6-character query: the prompt
        // keeps the status visible by showing only the query's
        // tail.
        let mut term = Terminal::new(10, 2);
        term.feed(b"abcdefghij\r\n");
        let mut search = Search::new(0);
        let doc = term.document_text();
        search.set_query("abcdef".to_string(), &doc);
        assert_eq!(search.status(), "1 of 1");
        // "/" + "f" + "  1 of 1": the status '1' is at cell
        // 4, glyph row 0 col 2 set; the query tail 'f' is at
        // cell 1, glyph row 0 col 2 set (lowercase 'f',
        // ascender: row 0 is 00110).
        let px = render_search(&term, Some(&search), 120, 28);
        assert_eq!(pixel_at(&px, 120, 52, 14), DEFAULT_FG);
        assert_eq!(pixel_at(&px, 120, 16, 14), DEFAULT_FG);
    }

    #[test]
    fn search_hides_the_live_cursor() {
        let mut term = Terminal::new(20, 4);
        term.feed(b"A");
        // Without a search the cursor cell (1,0) is inverted:
        // its top-left pixel is the foreground.
        let px = render(&term, 240, 56);
        assert_eq!(pixel_at(&px, 240, 12, 0), DEFAULT_FG);
        // With a search open the cursor is hidden: the cell
        // is a blank cell on the dark background.
        let search = Search::new(0);
        let px = render_search(&term, Some(&search), 240, 56);
        assert_eq!(pixel_at(&px, 240, 12, 0), DEFAULT_BG);
    }

    #[test]
    fn scrollbar_renders_in_the_frame() {
        let mut term = Terminal::new(cols_for(640), rows_for(400));
        for _ in 0..60 {
            term.feed(b"X\r\n");
        }
        assert!(term.scrollback_len() > 0);
        // Live bottom: the track is at the top of the bar,
        // the thumb at the bottom.
        let px = render(&term, 640, 400);
        assert_eq!(pixel_at(&px, 640, 639, 0), SCROLLBAR_TRACK);
        assert_eq!(pixel_at(&px, 640, 639, 399), SCROLLBAR_THUMB);
        // Scrolled to the oldest lines: the thumb is at the
        // top, the track at the bottom.
        term.scroll_view_up(usize::MAX);
        let px = render(&term, 640, 400);
        assert_eq!(pixel_at(&px, 640, 639, 0), SCROLLBAR_THUMB);
        assert_eq!(pixel_at(&px, 640, 639, 399), SCROLLBAR_TRACK);
    }
}
