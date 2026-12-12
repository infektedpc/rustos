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
//! - header: Back / Forward / Up shape buttons on the left,
//!   the current path at scale 2 (truncated from the left
//!   when it is too long, so the deepest directory — the
//!   part that matters — stays visible), and a Delete button
//!   on the right. Buttons have honest disabled states
//!   (dimmed, click does nothing): Back/Forward follow the
//!   history stacks, Up disables at `/`, Delete disables
//!   when nothing is checked. Enabled buttons highlight on
//!   hover.
//! - a blue divider, then one 28 px row per visible entry:
//!   a checkbox (purple fill + check when the entry is
//!   multi-selected, distinct from the blue cursor row),
//!   `[D]`/`[F]`/`[L]`/`[-]` marker, name (purple when
//!   checked and not the cursor row), size right-aligned
//!   for files; the selected row filled blue
//! - a 4 px scrollbar on the right edge when the listing
//!   overflows (the terminal viewer's style: `#1E1E1E` track,
//!   Pluto-blue thumb)
//! - footer: key hint, checked count, then the status line
//! - when a deletion is pending, a centered confirmation
//!   panel over everything: what will be deleted (count +
//!   names, refusals named), the permanent/no-trash warning,
//!   and Cancel / Delete buttons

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
/// Enabled button face (a step lighter than the base).
pub const BUTTON_BG: Color = [0x3D, 0x3D, 0x3D, 0xFF];
/// Disabled button face (barely above the base).
pub const BUTTON_DISABLED_BG: Color = [0x33, 0x33, 0x33, 0xFF];
/// Disabled button glyph/label (dim, honestly inert).
pub const DISABLED_TEXT: Color = [0x5A, 0x5A, 0x5A, 0xFF];
/// Confirmation panel face (darker than the base so it reads
/// as a layer above the listing).
pub const PANEL_BG: Color = [0x24, 0x24, 0x24, 0xFF];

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
/// Header button top y and height (inside the 48 px header).
pub const BUTTON_Y: i32 = 8;
pub const BUTTON_H: i32 = 32;
/// Back/Forward/Up button width.
pub const NAV_BUTTON_W: i32 = 36;
/// Gap between header buttons.
pub const BUTTON_GAP: i32 = 4;
/// Most names listed in the delete confirmation; the rest
/// collapse into an "AND N MORE" line.
pub const CONFIRM_MAX_NAMES: usize = 6;

/// A window-space rectangle (button, panel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

/// The header buttons, left to right: Back, Forward, Up,
/// then Delete on the right edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderButton {
    Back,
    Forward,
    Up,
    Delete,
}

/// The confirmation panel's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmButton {
    Confirm,
    Cancel,
}

/// Which button the pointer is hovering, for rendering. The
/// client owns this state; the renderer only paints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hover {
    Header(HeaderButton),
    Confirm(ConfirmButton),
}

/// The Delete button's label: full word when the window is
/// wide enough, abbreviated when it would crowd the path.
pub fn delete_label(width: i32) -> &'static str {
    if width >= 480 {
        "DELETE"
    } else {
        "DEL"
    }
}

fn delete_button_w(width: i32) -> i32 {
    if width >= 480 {
        88
    } else {
        56
    }
}

/// Header button rectangles for a window of this width.
/// Back/Forward/Up pack from the left margin; Delete hugs
/// the right edge; the path gets everything between.
pub fn header_buttons(width: i32) -> [(HeaderButton, Rect); 4] {
    let nav = |i: i32| Rect {
        x: MARGIN + i * (NAV_BUTTON_W + BUTTON_GAP),
        y: BUTTON_Y,
        w: NAV_BUTTON_W,
        h: BUTTON_H,
    };
    let dw = delete_button_w(width);
    [
        (HeaderButton::Back, nav(0)),
        (HeaderButton::Forward, nav(1)),
        (HeaderButton::Up, nav(2)),
        (
            HeaderButton::Delete,
            Rect {
                x: width - MARGIN - dw,
                y: BUTTON_Y,
                w: dw,
                h: BUTTON_H,
            },
        ),
    ]
}

/// The header button under window point (`x`, `y`), if any.
pub fn header_button_at(x: i32, y: i32, width: i32) -> Option<HeaderButton> {
    header_buttons(width)
        .into_iter()
        .find(|(_, r)| r.contains(x, y))
        .map(|(b, _)| b)
}

/// Is this header button live right now? Disabled buttons
/// render dimmed and clicks on them do nothing.
pub fn header_button_enabled(browser: &Browser, button: HeaderButton) -> bool {
    match button {
        HeaderButton::Back => browser.can_back(),
        HeaderButton::Forward => browser.can_forward(),
        HeaderButton::Up => browser.can_up(),
        HeaderButton::Delete => browser.checked_count() > 0,
    }
}

/// Where the path text may draw: between the Up button and
/// the Delete button.
fn path_area(width: i32) -> (i32, i32) {
    let x = MARGIN + 3 * (NAV_BUTTON_W + BUTTON_GAP) + 8;
    let right = width - MARGIN - delete_button_w(width) - 8;
    (x, (right - x).max(0))
}

/// Confirmation panel geometry: the panel and its two
/// buttons, centered in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmLayout {
    pub panel: Rect,
    pub confirm: Rect,
    pub cancel: Rect,
}

/// The confirmation layout, or `None` when no deletion is
/// pending. Panel height follows the name list (capped at
/// `CONFIRM_MAX_NAMES` plus an "AND N MORE" line).
pub fn confirm_layout(browser: &Browser, width: i32, height: i32) -> Option<ConfirmLayout> {
    let plan = browser.pending_delete()?;
    let shown = plan.items.len().min(CONFIRM_MAX_NAMES);
    let more = plan.items.len() > shown;
    let panel_w = (width - 24).clamp(200, 520);
    let panel_h = 56 + shown as i32 * 20 + if more { 18 } else { 0 } + 68;
    let panel = Rect {
        x: (width - panel_w) / 2,
        y: ((height - panel_h) / 2).max(0),
        w: panel_w,
        h: panel_h,
    };
    let btn_w = 110;
    let btn_h = 36;
    let btn_y = panel.y + panel.h - 16 - btn_h;
    let confirm = Rect {
        x: panel.x + panel.w - 16 - btn_w,
        y: btn_y,
        w: btn_w,
        h: btn_h,
    };
    let cancel = Rect {
        x: confirm.x - 12 - btn_w,
        y: btn_y,
        w: btn_w,
        h: btn_h,
    };
    Some(ConfirmLayout {
        panel,
        confirm,
        cancel,
    })
}

/// The confirmation button under window point (`x`, `y`), if
/// a deletion is pending and the point is on a button.
pub fn confirm_button_at(
    browser: &Browser,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Option<ConfirmButton> {
    let layout = confirm_layout(browser, width, height)?;
    if layout.confirm.contains(x, y) {
        Some(ConfirmButton::Confirm)
    } else if layout.cancel.contains(x, y) {
        Some(ConfirmButton::Cancel)
    } else {
        None
    }
}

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
/// (`width * height * 4` bytes, B,G,R,A per pixel). `hover`
/// is the button under the pointer, if any.
pub fn render(browser: &Browser, width: i32, height: i32, hover: Option<Hover>) -> Vec<u8> {
    let mut px = vec![0u8; (width * height * 4).max(0) as usize];
    let mut canvas = Canvas {
        px: &mut px,
        width,
        height,
    };
    canvas.fill(BG);
    // Header: Back / Forward / Up buttons, the current path,
    // the Delete button.
    for (button, rect) in header_buttons(width) {
        let enabled = header_button_enabled(browser, button);
        let hovered = hover == Some(Hover::Header(button));
        canvas.draw_header_button(rect, button, width, enabled, hovered);
    }
    let path = browser.cwd.display().to_string();
    let (path_x, path_w) = path_area(width);
    let shown = truncate_left(&path, 2, path_w);
    canvas.draw_text(path_x, 14, &shown, 2, TEXT);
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
        let checked = browser.is_checked(&entry.name);
        if selected {
            canvas.fill_rect(8, y, width - 16 - SCROLLBAR_W, ROW_FILL, SELECT);
        }
        // Checkbox: purple fill + white check when the entry
        // is multi-selected, an outline otherwise — distinct
        // from the blue cursor row at a glance.
        canvas.draw_checkbox(14, y + 4, checked, selected);
        let marker_color = if selected {
            TEXT
        } else {
            match entry.kind {
                EntryKind::Dir => SELECT,
                EntryKind::Symlink => ACCENT,
                EntryKind::File | EntryKind::Other => MUTED,
            }
        };
        canvas.draw_text(38, y + 5, entry.kind.marker(), 2, marker_color);
        // Size right-aligned for files; the name clips before it.
        let size_label = entry.size.map(human_size).unwrap_or_default();
        let size_w = text_width(&size_label, 2);
        let name_x = 86;
        let name_max = width - MARGIN - SCROLLBAR_W - size_w - 12 - name_x;
        let name = truncate_right(&entry.name, 2, name_max);
        let name_color = if checked && !selected { ACCENT } else { TEXT };
        canvas.draw_text(name_x, y + 5, &name, 2, name_color);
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
    // Footer: key hint, checked count, then the status line.
    let hint =
        "ENTER OPEN - BKSP UP - SPACE CHECK - DEL DELETE - ALT+ARROWS HIST - . HIDDEN - ESC QUIT";
    let count_label = if browser.checked_count() > 0 {
        format!("{} SELECTED", browser.checked_count())
    } else {
        String::new()
    };
    let count_w = text_width(&count_label, 1);
    let hint_shown = truncate_right(hint, 1, width - 2 * MARGIN - count_w - 12);
    canvas.draw_text(MARGIN, height - 36, &hint_shown, 1, MUTED);
    if !count_label.is_empty() {
        canvas.draw_text(
            width - MARGIN - count_w,
            height - 36,
            &count_label,
            1,
            ACCENT,
        );
    }
    if !browser.status.is_empty() {
        let status = truncate_right(&browser.status, 1, width - 2 * MARGIN);
        canvas.draw_text(MARGIN, height - 20, &status, 1, CLOCK);
    }
    // Delete confirmation over everything, when pending.
    if let Some(layout) = confirm_layout(browser, width, height) {
        canvas.draw_confirm(browser, layout, hover);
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

    /// A 2 px outline around a rectangle.
    fn stroke_rect(&mut self, r: Rect, color: Color) {
        self.fill_rect(r.x, r.y, r.w, 2, color);
        self.fill_rect(r.x, r.y + r.h - 2, r.w, 2, color);
        self.fill_rect(r.x, r.y, 2, r.h, color);
        self.fill_rect(r.x + r.w - 2, r.y, 2, r.h, color);
    }

    /// A filled triangle centered at (`cx`, `cy`), pointing
    /// left / right / up (the nav button glyphs — drawn, not
    /// font characters, so all three match).
    fn draw_triangle(&mut self, cx: i32, cy: i32, dir: HeaderButton, color: Color) {
        // Half-height 8, half-width 7.
        for dy in -8i32..=8 {
            let inset = dy.abs() * 7 / 8;
            match dir {
                HeaderButton::Back => {
                    self.fill_rect(cx - 7 + inset, cy + dy, 14 - inset, 1, color);
                }
                HeaderButton::Forward => {
                    self.fill_rect(cx - 7, cy + dy, 14 - inset, 1, color);
                }
                HeaderButton::Up => {
                    // Transposed: rows narrow toward the top.
                    let half = (dy + 8) * 7 / 16;
                    self.fill_rect(cx - half, cy + dy, half * 2 + 1, 1, color);
                }
                HeaderButton::Delete => {}
            }
        }
    }

    /// One button face: fill + optional border. Enabled
    /// buttons sit a step above the base, hover fills Pluto
    /// blue (purple for the destructive Delete/confirm),
    /// disabled buttons are dim and flat — honestly inert.
    fn draw_button_face(&mut self, r: Rect, enabled: bool, hovered: bool, destructive: bool) {
        let (face, border) = if !enabled {
            (BUTTON_DISABLED_BG, None)
        } else if hovered && destructive {
            (ACCENT, Some(TEXT))
        } else if hovered {
            (SELECT, Some(TEXT))
        } else if destructive {
            (BUTTON_BG, Some(ACCENT))
        } else {
            (BUTTON_BG, Some(MUTED))
        };
        self.fill_rect(r.x, r.y, r.w, r.h, face);
        if let Some(border) = border {
            self.stroke_rect(r, border);
        }
    }

    fn draw_header_button(
        &mut self,
        rect: Rect,
        button: HeaderButton,
        width: i32,
        enabled: bool,
        hovered: bool,
    ) {
        let destructive = button == HeaderButton::Delete;
        self.draw_button_face(rect, enabled, hovered, destructive);
        let fg = if enabled { TEXT } else { DISABLED_TEXT };
        let (cx, cy) = rect.center();
        match button {
            HeaderButton::Back | HeaderButton::Forward | HeaderButton::Up => {
                self.draw_triangle(cx, cy, button, fg);
            }
            HeaderButton::Delete => {
                let label = delete_label(width);
                let w = text_width(label, 2);
                self.draw_text(cx - w / 2, cy - 7, label, 2, fg);
            }
        }
    }

    /// The row checkbox: 16x16 at (`x`, `y`). Checked fills
    /// purple with a white check; unchecked is an outline
    /// over whatever the row fill is.
    fn draw_checkbox(&mut self, x: i32, y: i32, checked: bool, cursor_row: bool) {
        if checked {
            self.fill_rect(x, y, 16, 16, ACCENT);
            // White check: short down-stroke, long up-stroke.
            for i in 0..4 {
                self.fill_rect(x + 3 + i, y + 8 + i, 2, 2, TEXT);
            }
            for i in 0..7 {
                self.fill_rect(x + 6 + i, y + 11 - i, 2, 2, TEXT);
            }
        } else {
            let outline = if cursor_row { TEXT } else { MUTED };
            self.stroke_rect(Rect { x, y, w: 16, h: 16 }, outline);
        }
    }

    /// The delete confirmation panel: count + names (refusals
    /// named), the permanent/no-trash warning, Cancel and
    /// Delete buttons. Input capture is the client's job;
    /// this only paints.
    fn draw_confirm(&mut self, browser: &Browser, layout: ConfirmLayout, hover: Option<Hover>) {
        let Some(plan) = browser.pending_delete() else {
            return;
        };
        let panel = layout.panel;
        self.fill_rect(panel.x, panel.y, panel.w, panel.h, PANEL_BG);
        self.stroke_rect(panel, SELECT);
        let n = plan.items.len();
        let title = format!("DELETE {n} ITEM{}?", if n == 1 { "" } else { "S" });
        self.draw_text(panel.x + 16, panel.y + 14, &title, 2, TEXT);
        self.draw_text(
            panel.x + 16,
            panel.y + 38,
            "PERMANENT - THERE IS NO TRASH",
            1,
            ACCENT,
        );
        let mut y = panel.y + 56;
        for item in plan.items.iter().take(CONFIRM_MAX_NAMES) {
            let label = match &item.refusal {
                Some(why) => format!("{} ({why})", item.name),
                None => item.name.clone(),
            };
            let color = if item.refusal.is_some() { MUTED } else { TEXT };
            let shown = truncate_right(&label, 2, panel.w - 32);
            self.draw_text(panel.x + 16, y + 3, &shown, 2, color);
            y += 20;
        }
        if n > CONFIRM_MAX_NAMES {
            let more = format!("AND {} MORE", n - CONFIRM_MAX_NAMES);
            self.draw_text(panel.x + 16, y + 4, &more, 1, MUTED);
        }
        // Buttons: Cancel (safe) left, Delete (destructive,
        // purple) right. Both always live in the panel.
        for (button, rect, label, destructive) in [
            (ConfirmButton::Cancel, layout.cancel, "CANCEL", false),
            (ConfirmButton::Confirm, layout.confirm, "DELETE", true),
        ] {
            let hovered = hover == Some(Hover::Confirm(button));
            self.draw_button_face(rect, true, hovered, destructive);
            let w = text_width(label, 2);
            let (cx, cy) = rect.center();
            self.draw_text(cx - w / 2, cy - 7, label, 2, TEXT);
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
        let px = render(&b, 640, 400, None);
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
        let px = render(&short, 640, 400, None);
        assert_eq!(pixel_at(&px, 640, 638, ROW_TOP + 2), BG);
    }

    #[test]
    fn selection_move_repaints_the_rows() {
        let mut b = browser_with(5);
        b.move_down();
        let px = render(&b, 640, 400, None);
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
        let px = render(&b, 320, 200, None);
        assert_eq!(px.len(), 320 * 200 * 4);
        let px = render(&b, 640, 400, None);
        assert_eq!(px.len(), 640 * 400 * 4);
    }

    #[test]
    fn header_button_layout_and_hit_test() {
        let buttons = header_buttons(640);
        assert_eq!(buttons[0].0, HeaderButton::Back);
        assert_eq!(buttons[3].0, HeaderButton::Delete);
        // Delete hugs the right edge; nav packs from the left.
        assert_eq!(buttons[3].1.x + buttons[3].1.w, 640 - MARGIN);
        assert!(buttons[2].1.x + buttons[2].1.w < buttons[3].1.x);
        // Hit tests: centers hit, the path area and rows miss.
        for (button, rect) in buttons {
            let (cx, cy) = rect.center();
            assert_eq!(header_button_at(cx, cy, 640), Some(button));
        }
        assert_eq!(header_button_at(320, 24, 640), None);
        assert_eq!(header_button_at(320, 100, 640), None);
        // Narrow window: Delete abbreviates, layout still fits.
        assert_eq!(delete_label(640), "DELETE");
        assert_eq!(delete_label(400), "DEL");
        let narrow = header_buttons(400);
        assert!(narrow[2].1.x + narrow[2].1.w < narrow[3].1.x);
    }

    #[test]
    fn button_disabled_and_hover_states_paint() {
        // Fresh browser at /home/test with no history and
        // nothing checked: Back/Forward/Delete disabled, Up
        // enabled.
        let b = browser_with(5);
        assert!(!header_button_enabled(&b, HeaderButton::Back));
        assert!(!header_button_enabled(&b, HeaderButton::Forward));
        assert!(header_button_enabled(&b, HeaderButton::Up));
        assert!(!header_button_enabled(&b, HeaderButton::Delete));
        let px = render(&b, 640, 400, None);
        let buttons = header_buttons(640);
        // Disabled Back face is the dim color; enabled Up
        // face is the lighter button color. Sample a corner
        // inside each face, away from the glyph.
        let back = buttons[0].1;
        assert_eq!(
            pixel_at(&px, 640, back.x + 3, back.y + 3),
            BUTTON_DISABLED_BG
        );
        let up = buttons[2].1;
        assert_eq!(pixel_at(&px, 640, up.x + 3, up.y + 3), BUTTON_BG);
        // Hover on the enabled Up button fills it blue.
        let px = render(&b, 640, 400, Some(Hover::Header(HeaderButton::Up)));
        assert_eq!(pixel_at(&px, 640, up.x + 3, up.y + 3), SELECT);
        // Checking an entry enables Delete (purple border).
        let mut b = browser_with(5);
        b.toggle_checked();
        assert!(header_button_enabled(&b, HeaderButton::Delete));
        let px = render(&b, 640, 400, None);
        let del = header_buttons(640)[3].1;
        assert_eq!(pixel_at(&px, 640, del.x + 1, del.y + 1), ACCENT);
    }

    #[test]
    fn checked_checkbox_paints_purple() {
        let mut b = browser_with(5);
        // Unchecked: checkbox interior is the row background
        // (row 1, not the cursor row).
        let px = render(&b, 640, 400, None);
        assert_eq!(
            pixel_at(&px, 640, 22, ROW_TOP + ROW_HEIGHT + 12),
            BG,
            "unchecked checkbox interior"
        );
        // Check row 1: purple fill, and the name goes purple.
        b.move_down();
        b.toggle_checked();
        b.move_up();
        let px = render(&b, 640, 400, None);
        assert_eq!(
            pixel_at(&px, 640, 16, ROW_TOP + ROW_HEIGHT + 6),
            ACCENT,
            "checked checkbox fill"
        );
    }

    #[test]
    fn confirm_panel_layout_and_paint() {
        let mut b = browser_with(5);
        assert!(confirm_layout(&b, 640, 400).is_none());
        b.check_all();
        assert!(b.begin_delete());
        let layout = confirm_layout(&b, 640, 400).unwrap();
        // Panel is centered and inside the window; buttons
        // are inside the panel and hit-test correctly.
        assert!(layout.panel.x > 0 && layout.panel.x + layout.panel.w < 640);
        assert!(layout.panel.y > 0 && layout.panel.y + layout.panel.h < 400);
        let (cx, cy) = layout.confirm.center();
        assert_eq!(
            confirm_button_at(&b, cx, cy, 640, 400),
            Some(ConfirmButton::Confirm)
        );
        let (cx, cy) = layout.cancel.center();
        assert_eq!(
            confirm_button_at(&b, cx, cy, 640, 400),
            Some(ConfirmButton::Cancel)
        );
        assert_eq!(confirm_button_at(&b, 4, 4, 640, 400), None);
        // Panel paints over the listing; confirm button has
        // the purple destructive border.
        let px = render(&b, 640, 400, None);
        assert_eq!(
            pixel_at(&px, 640, layout.panel.x + 4, layout.panel.y + 4),
            PANEL_BG
        );
        assert_eq!(
            pixel_at(&px, 640, layout.confirm.x + 1, layout.confirm.y + 1),
            ACCENT
        );
        // Hover fills the confirm button purple.
        let px = render(&b, 640, 400, Some(Hover::Confirm(ConfirmButton::Confirm)));
        assert_eq!(
            pixel_at(&px, 640, layout.confirm.x + 4, layout.confirm.y + 4),
            ACCENT
        );
    }
}
