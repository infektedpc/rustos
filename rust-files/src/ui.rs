//! The file-manager renderer: the browser model into pixels.
//!
//! The window is drawn into one ARGB8888 shm buffer (bytes per
//! pixel `[B, G, R, A]` in memory — the layout the compositor's
//! `read_pixels` expects). Colors are the Pluto palette the
//! launcher and terminal already use: dark grey `#2E2E2E`
//! base, white text, `#3E88FF` selection blue, `#A1C0EB` glow
//! trail, `#CF7DFF` purple accent. Text is the launcher's
//! built-in 5x7 bitmap font, reused from `rust-shell`.
//!
//! Layout (for the default 640x400 window; the renderer adapts
//! to any size):
//! - header: the current path at scale 2 (truncated from the
//!   left when it is too long, so the deepest directory — the
//!   part that matters — stays visible)
//! - a blue divider, then one 28 px row per visible entry:
//!   `[D]`/`[F]`/`[L]`/`[-]` marker, name, size right-aligned
//!   for files; the selected row filled blue
//! - a 4 px scrollbar on the right edge when the listing
//!   overflows (the terminal viewer's style: `#1E1E1E` track,
//!   Pluto-blue thumb)
//! - footer: key hint, then the status line

use rust_shell::font::{glyph, text_width, CHAR_WIDTH};

use crate::model::{human_size, Browser, EntryKind};

/// RGBA color (bytes in that order — the renderer stores them
/// as B,G,R,A per pixel).
pub type Color = [u8; 4];

pub const BG: Color = [0x2E, 0x2E, 0x2E, 0xFF];
pub const SELECT: Color = [0x3E, 0x88, 0xFF, 0xFF];
pub const TEXT: Color = [0xFF, 0xFF, 0xFF, 0xFF];
pub const CLOCK: Color = [0xA1, 0xC0, 0xEB, 0xFF];
pub const ACCENT: Color = [0xCF, 0x7D, 0xFF, 0xFF];
pub const MUTED: Color = [0x8A, 0x8A, 0x8A, 0xFF];
/// Scrollbar track (a touch darker than the background — the
/// terminal viewer's track color).
pub const SCROLLBAR_TRACK: Color = [0x1E, 0x1E, 0x1E, 0xFF];

/// Header height; the divider sits at this y.
pub const HEADER_HEIGHT: i32 = 48;
/// First entry row's top y.
pub const ROW_TOP: i32 = 64;
/// Entry row pitch.
pub const ROW_HEIGHT: i32 = 28;
/// Entry row fill height (rows have a 4 px gap).
pub const ROW_FILL: i32 = 24;
/// Left/right margin for text.
pub const MARGIN: i32 = 16;
/// Footer height (hint + status lines).
pub const FOOTER: i32 = 56;
/// Width of the scrollbar strip at the window's right edge.
pub const SCROLLBAR_W: i32 = 4;
/// Minimum scrollbar thumb height, in px.
pub const SCROLLBAR_MIN_THUMB: i32 = 8;

/// How many entry rows fit in a window of this height.
pub fn visible_rows(height: i32) -> usize {
    let area = height - ROW_TOP - FOOTER;
    if area <= 0 {
        0
    } else {
        (area as usize) / (ROW_HEIGHT as usize)
    }
}

/// The entry row under window point (`x`, `y`), if any, given
/// the browser's scroll offset. A row covers the full window
/// width (minus the scrollbar strip) and its whole 28 px
/// pitch — the 4 px gap below the 24 px fill still belongs to
/// the row, so a pointer between rows does not fall through.
pub fn row_at(browser: &Browser, x: i32, y: i32, width: i32, height: i32) -> Option<usize> {
    if x < 0 || x >= width - SCROLLBAR_W || y < ROW_TOP {
        return None;
    }
    let visible = visible_rows(height);
    let slot = ((y - ROW_TOP) / ROW_HEIGHT) as usize;
    if slot >= visible {
        return None;
    }
    let index = browser.scroll + slot;
    if index < browser.entries.len() {
        Some(index)
    } else {
        None
    }
}

/// The scrollbar thumb's (top, height) in px within the list
/// area (`area_h` tall), or `None` when the whole listing
/// fits (no scrollbar is drawn — there is nothing to scroll).
/// Thumb height is proportional to visible / total (floored
/// at 8 px); its position shows the scroll offset — top for
/// the first entries, bottom for the last.
pub fn scrollbar_thumb(
    area_h: i32,
    visible: usize,
    total: usize,
    scroll: usize,
) -> Option<(i32, i32)> {
    if area_h <= 0 || visible == 0 || total <= visible {
        return None;
    }
    let thumb_h = ((area_h * visible as i32) / total as i32)
        .max(SCROLLBAR_MIN_THUMB)
        .min(area_h);
    let max_scroll = total - visible;
    let top = (area_h - thumb_h) * scroll.min(max_scroll) as i32 / max_scroll as i32;
    Some((top, thumb_h))
}

/// Truncate `text` from the left so it fits `max_px` at
/// `scale`, prefixing `...` when anything was cut. Used for
/// the header path: the deepest directory stays visible.
fn truncate_left(text: &str, scale: i32, max_px: i32) -> String {
    if text_width(text, scale) <= max_px {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    // Characters that fit, minus the "..." prefix.
    let fit = ((max_px / (CHAR_WIDTH * scale)) as usize).saturating_sub(3);
    if fit == 0 {
        return "...".to_string();
    }
    let tail: String = chars[chars.len().saturating_sub(fit)..].iter().collect();
    format!("...{tail}")
}

/// Truncate `text` from the right so it fits `max_px` at
/// `scale` (no ellipsis — row names simply clip before the
/// size column).
fn truncate_right(text: &str, scale: i32, max_px: i32) -> String {
    if text_width(text, scale) <= max_px {
        return text.to_string();
    }
    let fit = (max_px / (CHAR_WIDTH * scale)).max(0) as usize;
    text.chars().take(fit).collect()
}

/// Render the whole window into an ARGB8888 pixel buffer
/// (`width * height * 4` bytes, B,G,R,A per pixel).
pub fn render(browser: &Browser, width: i32, height: i32) -> Vec<u8> {
    let mut px = vec![0u8; (width * height * 4).max(0) as usize];
    let mut canvas = Canvas {
        px: &mut px,
        width,
        height,
    };
    canvas.fill(BG);
    // Header: the current path.
    let path = browser.cwd.display().to_string();
    let shown = truncate_left(&path, 2, width - 2 * MARGIN);
    canvas.draw_text(MARGIN, 14, &shown, 2, TEXT);
    // Divider under the header.
    canvas.fill_rect(0, HEADER_HEIGHT, width, 2, SELECT);
    // Entry rows.
    let visible = visible_rows(height);
    for slot in 0..visible {
        let Some(entry) = browser.entries.get(browser.scroll + slot) else {
            break;
        };
        let index = browser.scroll + slot;
        let y = ROW_TOP + (slot as i32) * ROW_HEIGHT;
        let selected = index == browser.selected;
        if selected {
            canvas.fill_rect(8, y, width - 16 - SCROLLBAR_W, ROW_FILL, SELECT);
        }
        let marker_color = if selected {
            TEXT
        } else {
            match entry.kind {
                EntryKind::Dir => SELECT,
                EntryKind::Symlink => ACCENT,
                EntryKind::File | EntryKind::Other => MUTED,
            }
        };
        canvas.draw_text(MARGIN, y + 5, entry.kind.marker(), 2, marker_color);
        // Size right-aligned for files; the name clips before it.
        let size_label = entry.size.map(human_size).unwrap_or_default();
        let size_w = text_width(&size_label, 2);
        let name_x = MARGIN + 48;
        let name_max = width - MARGIN - SCROLLBAR_W - size_w - 12 - name_x;
        let name = truncate_right(&entry.name, 2, name_max);
        canvas.draw_text(name_x, y + 5, &name, 2, TEXT);
        if !size_label.is_empty() {
            let size_color = if selected { TEXT } else { MUTED };
            canvas.draw_text(
                width - MARGIN - SCROLLBAR_W - size_w,
                y + 5,
                &size_label,
                2,
                size_color,
            );
        }
    }
    if browser.entries.is_empty() {
        let msg = "NO ENTRIES";
        let w = text_width(msg, 2);
        canvas.draw_text((width - w) / 2, ROW_TOP + 40, msg, 2, MUTED);
    }
    // Scrollbar over the list area, when the listing overflows.
    let area_h = height - FOOTER - ROW_TOP;
    if let Some((top, thumb_h)) =
        scrollbar_thumb(area_h, visible, browser.entries.len(), browser.scroll)
    {
        canvas.fill_rect(
            width - SCROLLBAR_W,
            ROW_TOP,
            SCROLLBAR_W,
            area_h,
            SCROLLBAR_TRACK,
        );
        canvas.fill_rect(
            width - SCROLLBAR_W,
            ROW_TOP + top,
            SCROLLBAR_W,
            thumb_h,
            SELECT,
        );
    }
    // Footer: key hint, then the status line.
    canvas.draw_text(
        MARGIN,
        height - 36,
        "UP/DOWN SELECT - ENTER OPEN - BKSP PARENT - . HIDDEN - ESC QUIT",
        1,
        MUTED,
    );
    if !browser.status.is_empty() {
        let status = truncate_right(&browser.status, 1, width - 2 * MARGIN);
        canvas.draw_text(MARGIN, height - 20, &status, 1, CLOCK);
    }
    px
}

/// A pixel buffer plus its dimensions, so the drawing helpers
/// take a rectangle or a string instead of eight arguments
/// (the launcher's Canvas, same shape).
struct Canvas<'a> {
    px: &'a mut [u8],
    width: i32,
    height: i32,
}

impl Canvas<'_> {
    fn fill(&mut self, color: Color) {
        self.fill_rect(0, 0, self.width, self.height, color);
    }

    /// Fill a rectangle, clipped to the buffer. Coordinates
    /// outside the buffer are ignored, never a panic.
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

    /// Draw one glyph at (`x`, `y`) scaled by `scale`, clipped.
    fn draw_glyph(&mut self, x: i32, y: i32, scale: i32, c: char, color: Color) {
        let g = glyph(c);
        for row in 0..7 {
            for col in 0..5 {
                if g[row as usize] & (1 << (4 - col)) != 0 {
                    self.fill_rect(x + col * scale, y + row * scale, scale, scale, color);
                }
            }
        }
    }

    /// Draw `text` left-to-right at (`x`, `y`) scaled by `scale`.
    fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, color: Color) {
        let mut cx = x;
        for c in text.chars() {
            self.draw_glyph(cx, y, scale, c, color);
            cx += CHAR_WIDTH * scale;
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
    use crate::model::Entry;
    use std::path::PathBuf;

    fn browser_with(n: usize) -> Browser {
        let mut b = Browser::new(std::path::Path::new("/"));
        b.cwd = PathBuf::from("/home/test");
        b.entries = (0..n)
            .map(|i| Entry {
                name: format!("file{i:02}.txt"),
                path: PathBuf::from(format!("/home/test/file{i:02}.txt")),
                kind: EntryKind::File,
                is_dir: false,
                size: Some(100),
                modified: None,
            })
            .collect();
        b.selected = 0;
        b.scroll = 0;
        b.set_viewport(visible_rows(400));
        b
    }

    #[test]
    fn layout_geometry() {
        // 640x400: rows from y 64, footer 56 -> (400-64-56)/28 = 10.
        assert_eq!(visible_rows(400), 10);
        assert_eq!(visible_rows(200), 2);
        assert_eq!(visible_rows(100), 0);
    }

    #[test]
    fn row_at_hit_tests_with_scroll() {
        let mut b = browser_with(20);
        // Slot 0 spans y 64..92, slot 1 y 92..120; the gap
        // below each fill still counts.
        assert_eq!(row_at(&b, 320, 64, 640, 400), Some(0));
        assert_eq!(row_at(&b, 320, 91, 640, 400), Some(0));
        assert_eq!(row_at(&b, 320, 92, 640, 400), Some(1));
        // Header, footer, and the scrollbar strip: no row.
        assert_eq!(row_at(&b, 320, 63, 640, 400), None);
        assert_eq!(row_at(&b, 320, 390, 640, 400), None);
        assert_eq!(row_at(&b, 638, 80, 640, 400), None);
        assert_eq!(row_at(&b, -1, 80, 640, 400), None);
        // Scrolled: slot 0 is entry 5.
        b.scroll = 5;
        assert_eq!(row_at(&b, 320, 64, 640, 400), Some(5));
        // Past the end of a short listing: no row.
        let short = browser_with(2);
        assert_eq!(row_at(&short, 320, 64 + 2 * ROW_HEIGHT, 640, 400), None);
    }

    #[test]
    fn scrollbar_thumb_geometry() {
        // Everything fits: no bar.
        assert_eq!(scrollbar_thumb(280, 10, 10, 0), None);
        assert_eq!(scrollbar_thumb(280, 10, 3, 0), None);
        // 20 entries, 10 visible, 280 px area: thumb half the
        // area; top at scroll 0, bottom at scroll 10.
        assert_eq!(scrollbar_thumb(280, 10, 20, 0), Some((0, 140)));
        assert_eq!(scrollbar_thumb(280, 10, 20, 10), Some((140, 140)));
        assert_eq!(scrollbar_thumb(280, 10, 20, 5), Some((70, 140)));
        // Huge listing: thumb floors at 8 px.
        let (_, h) = scrollbar_thumb(280, 10, 100_000, 0).unwrap();
        assert_eq!(h, SCROLLBAR_MIN_THUMB);
    }

    #[test]
    fn selected_row_is_blue_and_scrollbar_draws() {
        let b = browser_with(20);
        let px = render(&b, 640, 400);
        // Row 0 center: selected blue.
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + 12), SELECT);
        // Row 1 center: dark background.
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + ROW_HEIGHT + 12), BG);
        // Divider is blue.
        assert_eq!(pixel_at(&px, 640, 320, HEADER_HEIGHT + 1), SELECT);
        // Scrollbar thumb at the top of the list area, track below.
        assert_eq!(pixel_at(&px, 640, 638, ROW_TOP + 2), SELECT);
        assert_eq!(pixel_at(&px, 640, 638, ROW_TOP + 200), SCROLLBAR_TRACK);
        // Short listing: no scrollbar at all.
        let short = browser_with(3);
        let px = render(&short, 640, 400);
        assert_eq!(pixel_at(&px, 640, 638, ROW_TOP + 2), BG);
    }

    #[test]
    fn selection_move_repaints_the_rows() {
        let mut b = browser_with(5);
        b.move_down();
        let px = render(&b, 640, 400);
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + 12), BG);
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + ROW_HEIGHT + 12), SELECT);
    }

    #[test]
    fn header_path_truncates_from_the_left() {
        let long = "/home/someone/very/deep/directory/structure/that/keeps/going/on";
        let shown = truncate_left(long, 2, 608);
        assert!(shown.starts_with("..."), "{shown}");
        assert!(shown.ends_with("going/on"), "{shown}");
        assert!(text_width(&shown, 2) <= 608);
        assert_eq!(truncate_left("/home", 2, 608), "/home");
        assert_eq!(truncate_right("abcdefghij", 1, 30), "abcde");
    }

    #[test]
    fn render_is_size_adaptive() {
        let b = browser_with(5);
        let px = render(&b, 320, 200);
        assert_eq!(px.len(), 320 * 200 * 4);
        let px = render(&b, 640, 400);
        assert_eq!(px.len(), 640 * 400 * 4);
    }
}
