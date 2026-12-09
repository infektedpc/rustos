//! The launcher model and its pixel renderer.
//!
//! The window is drawn into one ARGB8888 shm buffer (bytes per
//! pixel `[B, G, R, A]` in memory — the layout the compositor's
//! `read_pixels` expects). Colors are the Pluto palette the
//! compositor's first frame already uses: dark grey `#2E2E2E`
//! base, white text, `#3E88FF` selection blue, `#A1C0EB` glow
//! trail, `#CF7DFF` purple accent.
//!
//! Layout (for the default 640x400 window; the renderer adapts
//! to any size, clipping rows that do not fit):
//! - title bar: `RUSTOS` at scale 3, clock right-aligned
//! - a blue divider, then one 40 px row per app (name left,
//!   state right), the selected row filled blue
//! - footer: key hint, then the status line (last launch result
//!   or error)

use crate::font::{glyph, text_width, CHAR_WIDTH};

/// RGBA color (bytes in that order — the renderer stores them as
/// B,G,R,A per pixel).
pub type Color = [u8; 4];

pub const BG: Color = [0x2E, 0x2E, 0x2E, 0xFF];
pub const SELECT: Color = [0x3E, 0x88, 0xFF, 0xFF];
pub const TEXT: Color = [0xFF, 0xFF, 0xFF, 0xFF];
pub const CLOCK: Color = [0xA1, 0xC0, 0xEB, 0xFF];
pub const ACCENT: Color = [0xCF, 0x7D, 0xFF, 0xFF];
pub const MUTED: Color = [0x8A, 0x8A, 0x8A, 0xFF];

/// Title bar height; the divider sits at this y.
pub const TITLE_HEIGHT: i32 = 48;
/// First app row's top y.
pub const ROW_TOP: i32 = 64;
/// App row pitch.
pub const ROW_HEIGHT: i32 = 40;
/// App row fill height (rows have a 4 px gap).
pub const ROW_FILL: i32 = 36;
/// Left/right margin for text.
pub const MARGIN: i32 = 16;

/// What the supervisor reports for a service (mirrors
/// `rust_init::protocol::ServiceState`, plus `Unknown` for
/// names that came from a manifest file instead of a live
/// status query).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Running,
    Stopped,
    Waiting,
    Unknown,
}

impl AppState {
    pub fn label(self) -> &'static str {
        match self {
            AppState::Running => "RUNNING",
            AppState::Stopped => "STOPPED",
            AppState::Waiting => "WAITING",
            AppState::Unknown => "UNKNOWN",
        }
    }

    /// The state's text color on an unselected row.
    fn color(self) -> Color {
        match self {
            AppState::Running => CLOCK,
            AppState::Stopped => MUTED,
            AppState::Waiting => ACCENT,
            AppState::Unknown => MUTED,
        }
    }
}

/// One launchable app: a service the supervisor manages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    pub name: String,
    pub state: AppState,
}

impl AppEntry {
    pub fn new(name: impl Into<String>, state: AppState) -> Self {
        AppEntry {
            name: name.into(),
            state,
        }
    }
}

/// The launcher: the app list, the selection, the clock, and the
/// status line. Pure state — no Wayland, no sockets — so the
/// navigation and rendering are unit-testable.
pub struct Launcher {
    pub apps: Vec<AppEntry>,
    pub selected: usize,
    pub status: String,
    pub clock: String,
}

impl Launcher {
    pub fn new(apps: Vec<AppEntry>) -> Self {
        Launcher {
            apps,
            selected: 0,
            status: String::new(),
            clock: "--:--:--".to_string(),
        }
    }

    /// Move the selection up, wrapping at the top. Empty list:
    /// a no-op.
    pub fn move_up(&mut self) {
        if self.apps.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.apps.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Move the selection down, wrapping at the bottom.
    pub fn move_down(&mut self) {
        if self.apps.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.apps.len();
    }

    /// The selected app's service name, if there is one.
    pub fn selected_name(&self) -> Option<&str> {
        self.apps.get(self.selected).map(|a| a.name.as_str())
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    pub fn set_clock(&mut self, clock: impl Into<String>) {
        self.clock = clock.into();
    }

    /// Refresh the per-app states from a live status query
    /// (matched by name; apps the query does not mention keep
    /// their old state).
    pub fn set_states(&mut self, states: &[(String, AppState)]) {
        for app in &mut self.apps {
            if let Some((_, state)) = states.iter().find(|(n, _)| n == &app.name) {
                app.state = *state;
            }
        }
    }

    /// The app row under window point (`x`, `y`), if any. A row
    /// covers the full window width and its whole 40 px pitch —
    /// the 4 px gap below the 36 px fill still belongs to the
    /// row, so a pointer between rows does not fall through.
    /// Only rows that fit in the window count.
    pub fn row_at(&self, x: i32, y: i32, width: i32, height: i32) -> Option<usize> {
        if x < 0 || x >= width || y < ROW_TOP {
            return None;
        }
        let i = ((y - ROW_TOP) / ROW_HEIGHT) as usize;
        if i < self.apps.len() && i < Self::visible_rows(height) {
            Some(i)
        } else {
            None
        }
    }

    /// How many app rows fit in a window of this height.
    pub fn visible_rows(height: i32) -> usize {
        let footer = 56; // hint + status lines at the bottom
        let area = height - ROW_TOP - footer;
        if area <= 0 {
            0
        } else {
            (area as usize) / (ROW_HEIGHT as usize)
        }
    }

    /// Render the whole window into an ARGB8888 pixel buffer
    /// (`width * height * 4` bytes, B,G,R,A per pixel).
    pub fn render(&self, width: i32, height: i32) -> Vec<u8> {
        let mut px = vec![0u8; (width * height * 4).max(0) as usize];
        let mut canvas = Canvas {
            px: &mut px,
            width,
            height,
        };
        canvas.fill(BG);
        // Title bar.
        canvas.draw_text(16, 12, "RUSTOS", 3, TEXT);
        let clock_w = text_width(&self.clock, 2);
        canvas.draw_text(width - MARGIN - clock_w, 14, &self.clock, 2, CLOCK);
        // Divider under the title bar.
        canvas.fill_rect(0, TITLE_HEIGHT, width, 2, SELECT);
        // App rows.
        let visible = Self::visible_rows(height);
        for (i, app) in self.apps.iter().take(visible).enumerate() {
            let y = ROW_TOP + (i as i32) * ROW_HEIGHT;
            let selected = i == self.selected;
            if selected {
                canvas.fill_rect(8, y, width - 16, ROW_FILL, SELECT);
            }
            canvas.draw_text(MARGIN, y + 9, &app.name, 2, TEXT);
            let state_label = app.state.label();
            let state_color = if selected { TEXT } else { app.state.color() };
            let state_w = text_width(state_label, 2);
            canvas.draw_text(width - MARGIN - state_w, y + 9, state_label, 2, state_color);
        }
        if self.apps.is_empty() {
            let msg = "NO SERVICES";
            let w = text_width(msg, 2);
            canvas.draw_text((width - w) / 2, ROW_TOP + 40, msg, 2, MUTED);
        }
        // Footer: key hint, then the status line.
        canvas.draw_text(
            MARGIN,
            height - 36,
            "UP/DOWN SELECT - ENTER LAUNCH - ESC QUIT",
            1,
            MUTED,
        );
        if !self.status.is_empty() {
            canvas.draw_text(MARGIN, height - 20, &self.status, 1, CLOCK);
        }
        px
    }
}

/// A pixel buffer plus its dimensions, so the drawing helpers
/// take a rectangle or a string instead of eight arguments.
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

/// The current UTC time as `HH:MM:SS`. UTC, not local time: the
/// initramfs has no timezone database, and a launcher clock that
/// is honest about being UTC beats one that guesses wrong.
pub fn utc_clock_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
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

    fn apps() -> Vec<AppEntry> {
        vec![
            AppEntry::new("seat-manager", AppState::Running),
            AppEntry::new("compositor", AppState::Stopped),
            AppEntry::new("terminal", AppState::Waiting),
        ]
    }

    #[test]
    fn row_at_hit_tests_rows_and_gaps() {
        let l = Launcher::new(apps());
        // Row 0 spans y 64..104, row 1 y 104..144, row 2 y
        // 144..184; the 4 px gap below each fill still counts.
        assert_eq!(l.row_at(320, 64, 640, 400), Some(0));
        assert_eq!(l.row_at(320, 100, 640, 400), Some(0));
        assert_eq!(l.row_at(320, 103, 640, 400), Some(0));
        assert_eq!(l.row_at(320, 104, 640, 400), Some(1));
        assert_eq!(l.row_at(320, 180, 640, 400), Some(2));
        // Outside the rows: title bar, footer, past the end.
        assert_eq!(l.row_at(320, 63, 640, 400), None);
        assert_eq!(l.row_at(320, 184, 640, 400), None);
        assert_eq!(l.row_at(320, 390, 640, 400), None);
        // Outside the window horizontally.
        assert_eq!(l.row_at(-1, 80, 640, 400), None);
        assert_eq!(l.row_at(640, 80, 640, 400), None);
        // Rows that do not fit in a short window do not count.
        assert_eq!(l.row_at(160, 150, 320, 200), None);
        assert_eq!(l.row_at(160, 100, 320, 200), Some(0));
    }

    #[test]
    fn navigation_wraps_both_ways() {
        let mut l = Launcher::new(apps());
        assert_eq!(l.selected_name(), Some("seat-manager"));
        l.move_up();
        assert_eq!(l.selected_name(), Some("terminal"));
        l.move_down();
        assert_eq!(l.selected_name(), Some("seat-manager"));
        l.move_down();
        l.move_down();
        assert_eq!(l.selected_name(), Some("terminal"));
        l.move_down();
        assert_eq!(l.selected_name(), Some("seat-manager"));
    }

    #[test]
    fn navigation_on_empty_list_is_a_noop() {
        let mut l = Launcher::new(vec![]);
        l.move_up();
        l.move_down();
        assert_eq!(l.selected_name(), None);
        let px = l.render(640, 400);
        assert_eq!(px.len(), 640 * 400 * 4);
    }

    #[test]
    fn selected_row_is_blue_and_unselected_is_dark() {
        let l = Launcher::new(apps());
        let px = l.render(640, 400);
        // Row 0 center: selected blue.
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + 18), SELECT);
        // Row 1 center: dark background.
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + ROW_HEIGHT + 18), BG);
        // Title bar: the divider is blue.
        assert_eq!(pixel_at(&px, 640, 320, TITLE_HEIGHT + 1), SELECT);
        // Outside any row: background.
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + 3 * ROW_HEIGHT + 30), BG);
    }

    #[test]
    fn selection_move_repaints_the_rows() {
        let mut l = Launcher::new(apps());
        l.move_down();
        let px = l.render(640, 400);
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + 18), BG);
        assert_eq!(pixel_at(&px, 640, 320, ROW_TOP + ROW_HEIGHT + 18), SELECT);
    }

    #[test]
    fn title_and_clock_text_are_drawn() {
        let mut l = Launcher::new(apps());
        l.set_clock("04:15:26");
        let px = l.render(640, 400);
        // The title 'R' starts at x=16: its top bar (row 0 of the
        // glyph, columns 1..4) is white at scale 3.
        assert_eq!(pixel_at(&px, 640, 16 + 3, 12), TEXT);
        // The clock's first digit '0' is drawn right-aligned:
        // its top row is set at the right edge.
        let clock_w = text_width("04:15:26", 2);
        let cx = 640 - MARGIN - clock_w;
        assert_eq!(pixel_at(&px, 640, cx + 2, 14), CLOCK);
    }

    #[test]
    fn set_states_updates_by_name() {
        let mut l = Launcher::new(apps());
        l.set_states(&[
            ("compositor".to_string(), AppState::Running),
            ("ghost".to_string(), AppState::Running),
        ]);
        assert_eq!(l.apps[1].state, AppState::Running);
        assert_eq!(l.apps[0].state, AppState::Running);
    }

    #[test]
    fn utc_clock_is_hh_mm_ss() {
        let c = utc_clock_now();
        assert_eq!(c.len(), 8);
        assert_eq!(c.as_bytes()[2], b':');
        assert_eq!(c.as_bytes()[5], b':');
    }

    #[test]
    fn render_is_size_adaptive() {
        let l = Launcher::new(apps());
        let px = l.render(320, 200);
        assert_eq!(px.len(), 320 * 200 * 4);
        // Only 2 rows fit in 200 px (64 + 2*40 = 144, third
        // would end at 184 but the footer starts at 144).
        assert_eq!(Launcher::visible_rows(200), 2);
        assert_eq!(Launcher::visible_rows(400), 7);
    }
}
