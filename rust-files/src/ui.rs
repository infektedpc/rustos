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
//!   part that matters — stays visible)
//! - toolbar: Copy / Cut / Paste / Rename / New Folder /
//!   Delete buttons (labels abbreviate on narrow windows).
//!   Header and toolbar buttons have honest disabled states
//!   (dimmed, click does nothing): Back/Forward follow the
//!   history stacks, Up disables at `/`, Copy/Cut need a
//!   checked item or a cursor row, Paste needs a non-empty
//!   clipboard, Rename needs exactly one target, Delete
//!   needs a checked item. Enabled buttons highlight on
//!   hover (purple for Delete).
//! - a blue divider, then one 28 px row per visible entry:
//!   a checkbox (purple fill + check when the entry is
//!   multi-selected, distinct from the blue cursor row),
//!   `[D]`/`[F]`/`[L]`/`[-]` marker, name (purple when
//!   checked and not the cursor row), size right-aligned
//!   for files; the selected row filled blue
//! - a 4 px scrollbar on the right edge when the listing
//!   overflows (the terminal viewer's style: `#1E1E1E` track,
//!   Pluto-blue thumb)
//! - footer: key hint, clipboard label (`2 COPIED` /
//!   `1 CUT`), checked count, then the status line
//! - when a deletion is pending, a centered confirmation
//!   panel over everything: what will be deleted (count +
//!   names, refusals named), the permanent/no-trash warning,
//!   and Cancel / Delete buttons
//! - when a rename / new-folder prompt is open, a centered
//!   panel with a text field (prefill selected — typing
//!   replaces it; cursor bar once editing in place) and
//!   Cancel / confirm buttons

use rust_shell::font::{glyph, text_width, CHAR_WIDTH};

use crate::model::{human_size, Browser, EditKind, EntryKind};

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
/// Toolbar button top y and height (under the divider).
pub const TOOLBAR_Y: i32 = 52;
pub const TOOLBAR_H: i32 = 30;
/// First entry row's top y.
pub const ROW_TOP: i32 = 88;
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

/// The header buttons, left to right: Back, Forward, Up.
/// (Delete moved to the toolbar with the other file
/// operations; the header is navigation + path.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderButton {
    Back,
    Forward,
    Up,
}

/// The toolbar buttons, left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarButton {
    Copy,
    Cut,
    Paste,
    Rename,
    NewFolder,
    Delete,
}

/// The confirmation panel's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmButton {
    Confirm,
    Cancel,
}

/// The rename/new-folder panel's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditButton {
    Confirm,
    Cancel,
}

/// Which button the pointer is hovering, for rendering. The
/// client owns this state; the renderer only paints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hover {
    Header(HeaderButton),
    Toolbar(ToolbarButton),
    Confirm(ConfirmButton),
    Edit(EditButton),
}

/// Header button rectangles. Back/Forward/Up pack from the
/// left margin; the path gets everything after them.
pub fn header_buttons() -> [(HeaderButton, Rect); 3] {
    let nav = |i: i32| Rect {
        x: MARGIN + i * (NAV_BUTTON_W + BUTTON_GAP),
        y: BUTTON_Y,
        w: NAV_BUTTON_W,
        h: BUTTON_H,
    };
    [
        (HeaderButton::Back, nav(0)),
        (HeaderButton::Forward, nav(1)),
        (HeaderButton::Up, nav(2)),
    ]
}

/// The header button under window point (`x`, `y`), if any.
pub fn header_button_at(x: i32, y: i32) -> Option<HeaderButton> {
    header_buttons()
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
    }
}

/// Where the path text may draw: after the Up button, to
/// the right margin.
fn path_area(width: i32) -> (i32, i32) {
    let x = MARGIN + 3 * (NAV_BUTTON_W + BUTTON_GAP) + 8;
    let right = width - MARGIN;
    (x, (right - x).max(0))
}

/// A toolbar button's label and text scale for a window of
/// this width: full words when they fit, abbreviated
/// (`NEW` / `DEL`) when they would crowd, scale-1 text on
/// narrow windows — the same degradation the header Delete
/// button used to do.
pub fn toolbar_label(button: ToolbarButton, width: i32) -> (&'static str, i32) {
    if width >= 560 {
        (
            match button {
                ToolbarButton::Copy => "COPY",
                ToolbarButton::Cut => "CUT",
                ToolbarButton::Paste => "PASTE",
                ToolbarButton::Rename => "RENAME",
                ToolbarButton::NewFolder => "NEW FOLDER",
                ToolbarButton::Delete => "DELETE",
            },
            2,
        )
    } else if width >= 454 {
        (
            match button {
                ToolbarButton::Copy => "COPY",
                ToolbarButton::Cut => "CUT",
                ToolbarButton::Paste => "PASTE",
                ToolbarButton::Rename => "RENAME",
                ToolbarButton::NewFolder => "NEW",
                ToolbarButton::Delete => "DEL",
            },
            2,
        )
    } else {
        (
            match button {
                ToolbarButton::Copy => "COPY",
                ToolbarButton::Cut => "CUT",
                ToolbarButton::Paste => "PASTE",
                ToolbarButton::Rename => "RENAME",
                ToolbarButton::NewFolder => "NEW",
                ToolbarButton::Delete => "DELETE",
            },
            1,
        )
    }
}

/// Toolbar button rectangles for a window of this width,
/// packed from the left margin. Each button is its label
/// width plus padding.
pub fn toolbar_buttons(width: i32) -> [(ToolbarButton, Rect); 6] {
    let order = [
        ToolbarButton::Copy,
        ToolbarButton::Cut,
        ToolbarButton::Paste,
        ToolbarButton::Rename,
        ToolbarButton::NewFolder,
        ToolbarButton::Delete,
    ];
    let mut x = MARGIN;
    order.map(|button| {
        let (label, scale) = toolbar_label(button, width);
        let w = text_width(label, scale) + 20;
        let rect = Rect {
            x,
            y: TOOLBAR_Y,
            w,
            h: TOOLBAR_H,
        };
        x += w + BUTTON_GAP;
        (button, rect)
    })
}

/// The toolbar button under window point (`x`, `y`), if any.
pub fn toolbar_button_at(x: i32, y: i32, width: i32) -> Option<ToolbarButton> {
    toolbar_buttons(width)
        .into_iter()
        .find(|(_, r)| r.contains(x, y))
        .map(|(b, _)| b)
}

/// Is this toolbar button live right now? Disabled buttons
/// render dimmed and clicks on them do nothing. New Folder
/// is always live: creating in the current directory either
/// works or reports why not.
pub fn toolbar_button_enabled(browser: &Browser, button: ToolbarButton) -> bool {
    match button {
        ToolbarButton::Copy | ToolbarButton::Cut => browser.can_copy(),
        ToolbarButton::Paste => browser.can_paste(),
        ToolbarButton::Rename => browser.can_rename(),
        ToolbarButton::NewFolder => true,
        ToolbarButton::Delete => browser.checked_count() > 0,
    }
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

/// Rename/new-folder panel geometry: the panel, its text
/// field, and its two buttons, centered in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditLayout {
    pub panel: Rect,
    pub field: Rect,
    pub confirm: Rect,
    pub cancel: Rect,
}

/// The edit-panel layout, or `None` when no prompt is open.
pub fn edit_layout(browser: &Browser, width: i32, height: i32) -> Option<EditLayout> {
    browser.edit_state()?;
    let panel_w = (width - 24).clamp(200, 520);
    let panel_h = 156;
    let panel = Rect {
        x: (width - panel_w) / 2,
        y: ((height - panel_h) / 2).max(0),
        w: panel_w,
        h: panel_h,
    };
    let field = Rect {
        x: panel.x + 16,
        y: panel.y + 44,
        w: panel.w - 32,
        h: 36,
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
    Some(EditLayout {
        panel,
        field,
        confirm,
        cancel,
    })
}

/// The edit-panel button under window point (`x`, `y`), if a
/// prompt is open and the point is on a button.
pub fn edit_button_at(
    browser: &Browser,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Option<EditButton> {
    let layout = edit_layout(browser, width, height)?;
    if layout.confirm.contains(x, y) {
        Some(EditButton::Confirm)
    } else if layout.cancel.contains(x, y) {
        Some(EditButton::Cancel)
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
    // Header: Back / Forward / Up buttons and the current path.
    for (button, rect) in header_buttons() {
        let enabled = header_button_enabled(browser, button);
        let hovered = hover == Some(Hover::Header(button));
        canvas.draw_header_button(rect, button, enabled, hovered);
    }
    let path = browser.cwd.display().to_string();
    let (path_x, path_w) = path_area(width);
    let shown = truncate_left(&path, 2, path_w);
    canvas.draw_text(path_x, 14, &shown, 2, TEXT);
    // Divider under the header.
    canvas.fill_rect(0, HEADER_HEIGHT, width, 2, SELECT);
    // Toolbar: the file-operation buttons.
    for (button, rect) in toolbar_buttons(width) {
        let enabled = toolbar_button_enabled(browser, button);
        let hovered = hover == Some(Hover::Toolbar(button));
        canvas.draw_toolbar_button(rect, button, width, enabled, hovered);
    }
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
    // Footer: key hint, clipboard label, checked count, then
    // the status line. The clipboard label persists across
    // navigation (the status message does not), so what is
    // held is always visible.
    let hint = "CTRL+C/X/V COPY/CUT/PASTE - F2 RENAME - CTRL+SHIFT+N NEW FOLDER - SPACE CHECK - DEL DELETE - ESC QUIT";
    let clip_label = browser.clipboard().map(|c| c.label()).unwrap_or_default();
    let count_label = if browser.checked_count() > 0 {
        format!("{} SELECTED", browser.checked_count())
    } else {
        String::new()
    };
    let clip_w = text_width(&clip_label, 1);
    let count_w = text_width(&count_label, 1);
    let gap = if !clip_label.is_empty() && !count_label.is_empty() {
        12
    } else {
        0
    };
    let right_w = clip_w + gap + count_w;
    let hint_shown = truncate_right(hint, 1, width - 2 * MARGIN - right_w - 12);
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
    if !clip_label.is_empty() {
        canvas.draw_text(width - MARGIN - right_w, height - 36, &clip_label, 1, CLOCK);
    }
    if !browser.status.is_empty() {
        let status = truncate_right(&browser.status, 1, width - 2 * MARGIN);
        canvas.draw_text(MARGIN, height - 20, &status, 1, CLOCK);
    }
    // Delete confirmation over everything, when pending.
    if let Some(layout) = confirm_layout(browser, width, height) {
        canvas.draw_confirm(browser, layout, hover);
    }
    // Rename/new-folder prompt over everything, when open.
    if let Some(layout) = edit_layout(browser, width, height) {
        canvas.draw_edit(browser, layout, hover);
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
        enabled: bool,
        hovered: bool,
    ) {
        self.draw_button_face(rect, enabled, hovered, false);
        let fg = if enabled { TEXT } else { DISABLED_TEXT };
        let (cx, cy) = rect.center();
        self.draw_triangle(cx, cy, button, fg);
    }

    fn draw_toolbar_button(
        &mut self,
        rect: Rect,
        button: ToolbarButton,
        width: i32,
        enabled: bool,
        hovered: bool,
    ) {
        let destructive = button == ToolbarButton::Delete;
        self.draw_button_face(rect, enabled, hovered, destructive);
        let fg = if enabled { TEXT } else { DISABLED_TEXT };
        let (label, scale) = toolbar_label(button, width);
        let w = text_width(label, scale);
        let (cx, cy) = rect.center();
        // Glyph height is 7*scale; center it in the button.
        self.draw_text(cx - w / 2, cy - 7 * scale / 2, label, scale, fg);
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

    /// The rename/new-folder panel: title, a text field with
    /// the name (selected highlight while the prefill is
    /// untouched, a cursor bar once editing in place — no
    /// blink, the client has no timer), a hint line, and
    /// Cancel / confirm buttons. Input capture is the
    /// client's job; this only paints. The font folds
    /// lowercase to uppercase, so the field shows `NOTES.TXT`
    /// for a file really named `notes.txt`; characters
    /// outside the font render blank but are really in the
    /// name (documented in the README).
    fn draw_edit(&mut self, browser: &Browser, layout: EditLayout, hover: Option<Hover>) {
        let Some(edit) = browser.edit_state() else {
            return;
        };
        let panel = layout.panel;
        self.fill_rect(panel.x, panel.y, panel.w, panel.h, PANEL_BG);
        self.stroke_rect(panel, SELECT);
        let (title, confirm_label) = match edit.kind {
            EditKind::Rename { .. } => ("RENAME", "RENAME"),
            EditKind::NewFolder => ("NEW FOLDER", "CREATE"),
        };
        self.draw_text(panel.x + 16, panel.y + 14, title, 2, TEXT);
        // The text field. Long names scroll horizontally so
        // the cursor stays visible.
        let field = layout.field;
        self.fill_rect(field.x, field.y, field.w, field.h, BG);
        self.stroke_rect(field, SELECT);
        let text_x = field.x + 8;
        let text_y = field.y + 11;
        let fit = ((field.w - 16) / (CHAR_WIDTH * 2)).max(1) as usize;
        let chars: Vec<char> = edit.text.chars().collect();
        let cursor_char = edit.text[..edit.cursor].chars().count();
        let start = if cursor_char >= fit {
            cursor_char - fit + 1
        } else {
            0
        };
        let visible: String = chars.iter().skip(start).take(fit).collect();
        if edit.fresh && !visible.is_empty() {
            // Selected prefill: blue highlight behind the text.
            let w = text_width(&visible, 2);
            self.fill_rect(text_x - 2, text_y - 3, w + 4, 20, SELECT);
        }
        self.draw_text(text_x, text_y, &visible, 2, TEXT);
        if !edit.fresh {
            // Cursor bar at the insertion point. Static —
            // the event loop has no timer to blink it with.
            let cx = text_x + (cursor_char - start) as i32 * CHAR_WIDTH * 2 - 1;
            self.fill_rect(cx, text_y - 3, 2, 20, SELECT);
        }
        let hint = if edit.fresh {
            "TYPE TO REPLACE - ARROWS TO EDIT - ENTER OK - ESC CANCEL"
        } else {
            "ENTER CONFIRMS - ESC CANCELS"
        };
        let hint = truncate_right(hint, 1, panel.w - 32);
        self.draw_text(panel.x + 16, field.y + field.h + 8, &hint, 1, MUTED);
        // Buttons: Cancel left, confirm right. Confirming is
        // not destructive, so no purple.
        for (button, rect, label) in [
            (EditButton::Cancel, layout.cancel, "CANCEL"),
            (EditButton::Confirm, layout.confirm, confirm_label),
        ] {
            let hovered = hover == Some(Hover::Edit(button));
            self.draw_button_face(rect, true, hovered, false);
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
        // 640x400: rows from y 88, footer 56 -> (400-88-56)/28 = 9.
        assert_eq!(visible_rows(400), 9);
        assert_eq!(visible_rows(200), 2);
        assert_eq!(visible_rows(100), 0);
    }

    #[test]
    fn row_at_hit_tests_with_scroll() {
        let mut b = browser_with(20);
        // Slot 0 spans y 88..116, slot 1 y 116..144; the gap
        // below each fill still counts.
        assert_eq!(row_at(&b, 320, 88, 640, 400), Some(0));
        assert_eq!(row_at(&b, 320, 115, 640, 400), Some(0));
        assert_eq!(row_at(&b, 320, 116, 640, 400), Some(1));
        // Header, toolbar, footer, and the scrollbar strip:
        // no row.
        assert_eq!(row_at(&b, 320, 87, 640, 400), None);
        assert_eq!(row_at(&b, 320, 67, 640, 400), None);
        assert_eq!(row_at(&b, 320, 390, 640, 400), None);
        assert_eq!(row_at(&b, 638, 100, 640, 400), None);
        assert_eq!(row_at(&b, -1, 100, 640, 400), None);
        // Scrolled: slot 0 is entry 5.
        b.scroll = 5;
        assert_eq!(row_at(&b, 320, 88, 640, 400), Some(5));
        // Past the end of a short listing: no row.
        let short = browser_with(2);
        assert_eq!(row_at(&short, 320, 88 + 2 * ROW_HEIGHT, 640, 400), None);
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
        let buttons = header_buttons();
        assert_eq!(buttons[0].0, HeaderButton::Back);
        assert_eq!(buttons[2].0, HeaderButton::Up);
        // Nav packs from the left margin; the path gets the
        // rest of the header.
        assert_eq!(buttons[0].1.x, MARGIN);
        let (path_x, path_w) = path_area(640);
        assert!(buttons[2].1.x + buttons[2].1.w < path_x);
        assert_eq!(path_x + path_w, 640 - MARGIN);
        // Hit tests: centers hit, the path area and rows miss.
        for (button, rect) in buttons {
            let (cx, cy) = rect.center();
            assert_eq!(header_button_at(cx, cy), Some(button));
        }
        assert_eq!(header_button_at(320, 24), None);
        assert_eq!(header_button_at(320, 100), None);
    }

    #[test]
    fn toolbar_layout_labels_and_hit_test() {
        // Full labels at the default width; everything fits
        // inside the margins.
        let buttons = toolbar_buttons(640);
        assert_eq!(buttons[0].0, ToolbarButton::Copy);
        assert_eq!(buttons[5].0, ToolbarButton::Delete);
        assert_eq!(
            toolbar_label(ToolbarButton::NewFolder, 640),
            ("NEW FOLDER", 2)
        );
        assert_eq!(toolbar_label(ToolbarButton::Delete, 640), ("DELETE", 2));
        let last = buttons[5].1;
        assert!(last.x + last.w <= 640 - MARGIN, "{last:?}");
        // Buttons do not overlap and sit in the toolbar band.
        for pair in buttons.windows(2) {
            assert!(pair[0].1.x + pair[0].1.w < pair[1].1.x);
        }
        for (_, rect) in buttons {
            assert_eq!(rect.y, TOOLBAR_Y);
            assert_eq!(rect.h, TOOLBAR_H);
            assert!(rect.y + rect.h < ROW_TOP);
        }
        // Hit tests: centers hit, header and rows miss.
        for (button, rect) in buttons {
            let (cx, cy) = rect.center();
            assert_eq!(toolbar_button_at(cx, cy, 640), Some(button));
        }
        assert_eq!(toolbar_button_at(320, 24, 640), None);
        assert_eq!(toolbar_button_at(320, 100, 640), None);
        // Narrower windows abbreviate, then shrink the text;
        // the buttons still fit.
        assert_eq!(toolbar_label(ToolbarButton::NewFolder, 500), ("NEW", 2));
        assert_eq!(toolbar_label(ToolbarButton::Delete, 500), ("DEL", 2));
        let mid = toolbar_buttons(500);
        assert!(mid[5].1.x + mid[5].1.w <= 500 - MARGIN);
        assert_eq!(toolbar_label(ToolbarButton::Rename, 400), ("RENAME", 1));
        let narrow = toolbar_buttons(400);
        assert!(narrow[5].1.x + narrow[5].1.w <= 400 - MARGIN);
    }

    #[test]
    fn button_disabled_and_hover_states_paint() {
        // Fresh browser at /home/test with no history: Back
        // and Forward disabled, Up enabled.
        let b = browser_with(5);
        assert!(!header_button_enabled(&b, HeaderButton::Back));
        assert!(!header_button_enabled(&b, HeaderButton::Forward));
        assert!(header_button_enabled(&b, HeaderButton::Up));
        let px = render(&b, 640, 400, None);
        let buttons = header_buttons();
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
    }

    #[test]
    fn toolbar_disabled_and_hover_states_paint() {
        use crate::model::ClipboardMode;
        // Fresh browser: a cursor row exists (Copy/Cut/Rename
        // live), clipboard empty (Paste dead), nothing
        // checked (Delete dead), New Folder always live.
        let mut b = browser_with(5);
        assert!(toolbar_button_enabled(&b, ToolbarButton::Copy));
        assert!(toolbar_button_enabled(&b, ToolbarButton::Cut));
        assert!(!toolbar_button_enabled(&b, ToolbarButton::Paste));
        assert!(toolbar_button_enabled(&b, ToolbarButton::Rename));
        assert!(toolbar_button_enabled(&b, ToolbarButton::NewFolder));
        assert!(!toolbar_button_enabled(&b, ToolbarButton::Delete));
        let px = render(&b, 640, 400, None);
        let buttons = toolbar_buttons(640);
        let paste = buttons[2].1;
        assert_eq!(
            pixel_at(&px, 640, paste.x + 3, paste.y + 3),
            BUTTON_DISABLED_BG
        );
        let copy = buttons[0].1;
        assert_eq!(pixel_at(&px, 640, copy.x + 3, copy.y + 3), BUTTON_BG);
        // Hover on Copy fills it blue.
        let px = render(&b, 640, 400, Some(Hover::Toolbar(ToolbarButton::Copy)));
        assert_eq!(pixel_at(&px, 640, copy.x + 3, copy.y + 3), SELECT);
        // Copying enables Paste; checking enables Delete
        // (purple border); two checks disable Rename.
        assert!(b.copy_selection(ClipboardMode::Copy));
        assert!(toolbar_button_enabled(&b, ToolbarButton::Paste));
        b.toggle_checked();
        assert!(toolbar_button_enabled(&b, ToolbarButton::Delete));
        assert!(toolbar_button_enabled(&b, ToolbarButton::Rename));
        let px = render(&b, 640, 400, None);
        let del = toolbar_buttons(640)[5].1;
        assert_eq!(pixel_at(&px, 640, del.x + 1, del.y + 1), ACCENT);
        b.move_down();
        b.toggle_checked();
        assert!(!toolbar_button_enabled(&b, ToolbarButton::Rename));
    }

    #[test]
    fn footer_clipboard_label_paints() {
        use crate::model::ClipboardMode;
        // No CLOCK-colored pixels in the hint band without a
        // clipboard (hint is muted, status empty); copying
        // puts the `1 COPIED` label there.
        let band_has_clock =
            |px: &[u8]| (364..371).any(|y| (16..624).any(|x| pixel_at(px, 640, x, y) == CLOCK));
        let mut b = browser_with(5);
        assert!(!band_has_clock(&render(&b, 640, 400, None)));
        assert!(b.copy_selection(ClipboardMode::Copy));
        // Clear the status so only the label can paint CLOCK
        // in the band (the status line is a different band,
        // but keep the test honest anyway).
        b.set_status("");
        assert!(band_has_clock(&render(&b, 640, 400, None)));
    }

    #[test]
    fn edit_panel_layout_and_paint() {
        let mut b = browser_with(5);
        assert!(edit_layout(&b, 640, 400).is_none());
        assert!(b.begin_rename());
        let layout = edit_layout(&b, 640, 400).unwrap();
        // Panel centered and inside the window; field and
        // buttons inside the panel; hit tests correct.
        assert!(layout.panel.x > 0 && layout.panel.x + layout.panel.w < 640);
        assert!(layout.panel.y > 0 && layout.panel.y + layout.panel.h < 400);
        assert!(layout.field.x > layout.panel.x);
        assert!(layout.field.x + layout.field.w < layout.panel.x + layout.panel.w);
        let (cx, cy) = layout.confirm.center();
        assert_eq!(
            edit_button_at(&b, cx, cy, 640, 400),
            Some(EditButton::Confirm)
        );
        let (cx, cy) = layout.cancel.center();
        assert_eq!(
            edit_button_at(&b, cx, cy, 640, 400),
            Some(EditButton::Cancel)
        );
        assert_eq!(edit_button_at(&b, 4, 4, 640, 400), None);
        // Panel paints over the listing; the fresh prefill
        // shows its blue selection highlight.
        let px = render(&b, 640, 400, None);
        assert_eq!(
            pixel_at(&px, 640, layout.panel.x + 4, layout.panel.y + 4),
            PANEL_BG
        );
        assert_eq!(
            pixel_at(&px, 640, layout.field.x + 6, layout.field.y + 9),
            SELECT,
            "fresh selection highlight"
        );
        // Arrow key drops the selection: highlight gone,
        // cursor bar shows at the insertion point (one char
        // left of the end of "file00.txt").
        b.edit_move_cursor(-1);
        let px = render(&b, 640, 400, None);
        assert_eq!(
            pixel_at(&px, 640, layout.field.x + 6, layout.field.y + 9),
            BG,
            "highlight gone once editing"
        );
        assert_eq!(
            pixel_at(&px, 640, layout.field.x + 115, layout.field.y + 9),
            SELECT,
            "cursor bar"
        );
        // Hover fills the confirm button blue (not purple —
        // confirming a rename is not destructive).
        let px = render(&b, 640, 400, Some(Hover::Edit(EditButton::Confirm)));
        assert_eq!(
            pixel_at(&px, 640, layout.confirm.x + 4, layout.confirm.y + 4),
            SELECT
        );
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
