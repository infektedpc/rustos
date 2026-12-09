//! The terminal model: a character grid, a scrollback ring, a
//! cursor, and the ANSI subset this slice understands. Pure
//! state — no Wayland, no pty, no sockets — so it is
//! unit-testable on its own.
//!
//! The grid is the visible screen (`rows` x `cols` cells). Lines
//! scrolled off the top go into the scrollback ring (capped at
//! [`SCROLLBACK_MAX`]; the oldest lines drop). The *view* is what
//! the renderer draws: normally the screen itself, but the user
//! can scroll the view up into the scrollback (see
//! [`Terminal::scroll_view_up`]) — while the view is up, new
//! output keeps appending to the ring and the screen, and the
//! view stays on the same lines until the user returns to the
//! live bottom.
//!
//! ANSI subset (anything else is consumed and ignored, never a
//! crash — an unknown escape sequence is skipped, never
//! printed):
//! - printable text, `\n` (down, same column), `\r` (column 0),
//!   backspace (`\x08`, left one, clamped), tab (next multiple
//!   of 8), bell (`\x07`, ignored)
//! - `ESC[<n>A/B/C/D` cursor movement, `ESC[<row>;<col>H` /
//!   `ESC[<row>;<col>f` cursor position (1-based, defaults 1)
//! - `ESC[2J` clear screen (visible screen only — scrollback is
//!   kept; `ESC[3J` clears the scrollback), `ESC[K` erase in
//!   line (0/1/2)
//! - SGR `ESC[<n>m`: `0` reset, `30-37` foreground, `40-47`
//!   background, `39`/`49` default colors. Everything else
//!   (bold, reverse, 256-color, ...) is ignored.
//!
//! A byte stream is fed with [`Terminal::feed`]; incomplete
//! UTF-8 at the end of a chunk is held for the next feed, so a
//! multi-byte character split across two reads still renders
//! (as blank — the font has no non-ASCII glyphs — but never as
//! a replacement character mid-glyph).

use std::collections::VecDeque;

/// How many scrolled-off lines the scrollback ring keeps. The
/// oldest lines drop past this; the ring never grows without
/// bound.
pub const SCROLLBACK_MAX: usize = 1000;

/// RGBA color (bytes in that order — the renderer stores them
/// as B,G,R,A per pixel, the shm ARGB8888 memory layout).
pub type Color = [u8; 4];

/// The default foreground (white) and background (Pluto dark
/// grey `#2E2E2E`, the same base the launcher and the
/// compositor's first frame use).
pub const DEFAULT_FG: Color = [0xFF, 0xFF, 0xFF, 0xFF];
pub const DEFAULT_BG: Color = [0x2E, 0x2E, 0x2E, 0xFF];

/// The basic 8 SGR colors, in SGR order (0 black … 7 white).
/// Chosen to be distinct at a glance on the dark background;
/// the exact values are part of the pixel tests.
pub const PALETTE: [Color; 8] = [
    [0x00, 0x00, 0x00, 0xFF], // black
    [0xCC, 0x00, 0x00, 0xFF], // red
    [0x00, 0xCC, 0x00, 0xFF], // green
    [0xCC, 0xCC, 0x00, 0xFF], // yellow
    [0x00, 0x00, 0xCC, 0xFF], // blue
    [0xCC, 0x00, 0xCC, 0xFF], // magenta
    [0x00, 0xCC, 0xCC, 0xFF], // cyan
    [0xFF, 0xFF, 0xFF, 0xFF], // white
];

/// One cell: a character plus the colors it was written with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
}

impl Cell {
    fn blank(fg: Color, bg: Color) -> Cell {
        Cell { ch: ' ', fg, bg }
    }
}

/// The ANSI parser state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Normal,
    /// After ESC, before the sequence type is known.
    Esc,
    /// After ESC + an intermediate byte (0x20..=0x2F, e.g.
    /// `ESC ( B`): one final byte (0x30..=0x7E) is consumed,
    /// then back to Normal.
    EscInter,
    /// Inside `ESC [ ...`, collecting parameter bytes until a
    /// final byte (0x40..=0x7E).
    Csi,
    /// Inside `ESC ] ...` (OSC): consumed until BEL or ST.
    Osc,
}

/// The terminal: screen grid, scrollback, cursor, SGR state.
pub struct Terminal {
    /// Visible columns / rows.
    pub cols: usize,
    pub rows: usize,
    /// The visible screen: `rows` lines of `cols` cells.
    screen: Vec<Vec<Cell>>,
    /// Scrolled-off lines, oldest first, capped at
    /// [`SCROLLBACK_MAX`].
    scrollback: VecDeque<Vec<Cell>>,
    /// Lines the current view is scrolled up from the live
    /// bottom: 0 is the live screen, `scrollback.len()` is the
    /// oldest lines. The view is `rows` lines ending that far
    /// above the bottom of the combined scrollback + screen.
    view_offset: usize,
    /// Cursor column / row (0-based, always inside the screen).
    pub cursor_x: usize,
    pub cursor_y: usize,
    /// Current SGR colors (applied to newly written cells).
    fg: Color,
    bg: Color,
    /// Deferred wrap: true when the last written character
    /// filled the last column — the cursor stays there, and the
    /// wrap (new line, scrolling when past the bottom) happens
    /// when the *next* printable character arrives. This is
    /// what real terminals do: output that exactly fills the
    /// last line does not scroll until more output comes.
    wrap_pending: bool,
    /// ANSI parser state, kept across `feed` calls.
    parse: ParseState,
    /// CSI parameter bytes collected so far.
    csi_params: Vec<u8>,
    /// Bytes held back: an incomplete UTF-8 sequence at the end
    /// of the last chunk.
    pending_utf8: Vec<u8>,
}

impl Terminal {
    /// A blank terminal of `cols` x `rows` (at least 1x1 — a
    /// zero-sized window still has one cell, never a panic).
    pub fn new(cols: usize, rows: usize) -> Terminal {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let blank = vec![Cell::blank(DEFAULT_FG, DEFAULT_BG); cols];
        Terminal {
            cols,
            rows,
            screen: vec![blank; rows],
            scrollback: VecDeque::new(),
            view_offset: 0,
            cursor_x: 0,
            cursor_y: 0,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            wrap_pending: false,
            parse: ParseState::Normal,
            csi_params: Vec::new(),
            pending_utf8: Vec::new(),
        }
    }

    /// The cell at (`x`, `y`) on the visible screen, if inside.
    pub fn cell(&self, x: usize, y: usize) -> Option<Cell> {
        self.screen.get(y).and_then(|row| row.get(x).copied())
    }

    /// The visible screen as text, one line per row (trailing
    /// blanks trimmed). Test helper — the renderer, not this, is
    /// what the user sees.
    pub fn screen_text(&self) -> Vec<String> {
        self.screen
            .iter()
            .map(|row| {
                let s: String = row.iter().map(|c| c.ch).collect();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// How many lines the scrollback ring currently holds.
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// The scrollback lines as text, oldest first. Test helper.
    pub fn scrollback_text(&self) -> Vec<String> {
        self.scrollback
            .iter()
            .map(|row| {
                let s: String = row.iter().map(|c| c.ch).collect();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// Lines the current view is scrolled up from the live
    /// bottom: 0 is the live screen.
    pub fn view_offset(&self) -> usize {
        self.view_offset
    }

    /// True when the view is up in the scrollback (the live
    /// screen is not what is shown).
    pub fn in_scrollback(&self) -> bool {
        self.view_offset > 0
    }

    /// Scroll the view up `lines` lines (toward older
    /// output), clamped to the oldest line. The pty keeps
    /// running and new output keeps appending — the view just
    /// doesn't follow it.
    pub fn scroll_view_up(&mut self, lines: usize) {
        self.view_offset = self
            .view_offset
            .saturating_add(lines)
            .min(self.scrollback.len());
    }

    /// Scroll the view down `lines` lines (toward the live
    /// bottom), clamped there.
    pub fn scroll_view_down(&mut self, lines: usize) {
        self.view_offset = self.view_offset.saturating_sub(lines);
    }

    /// Back to the live bottom.
    pub fn scroll_to_bottom(&mut self) {
        self.view_offset = 0;
    }

    /// The cells of view row `y` (0 = top of the view), if
    /// inside. In live mode this is the screen row; in
    /// scrollback mode the view is `view_offset` lines above
    /// the bottom of the combined scrollback + screen.
    pub fn view_row(&self, y: usize) -> Option<&[Cell]> {
        if y >= self.rows {
            return None;
        }
        let total = self.scrollback.len() + self.rows;
        let start = total - self.rows - self.view_offset;
        let line = start + y;
        if line < self.scrollback.len() {
            Some(&self.scrollback[line])
        } else {
            self.screen
                .get(line - self.scrollback.len())
                .map(|r| &r[..])
        }
    }

    /// The cell shown at (`x`, `y`) in the current view, if
    /// inside. The renderer draws the view, not the screen.
    pub fn view_cell(&self, x: usize, y: usize) -> Option<Cell> {
        self.view_row(y).and_then(|row| row.get(x).copied())
    }

    /// The current view as text, one line per row (trailing
    /// blanks trimmed). Test helper.
    pub fn view_text(&self) -> Vec<String> {
        (0..self.rows)
            .map(|y| {
                let s: String = self
                    .view_row(y)
                    .map(|row| row.iter().map(|c| c.ch).collect())
                    .unwrap_or_default();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// The whole document: the scrollback ring (oldest
    /// first) followed by the live screen rows, as text.
    /// Full-width lines (trailing blanks kept), so a search
    /// match's column is the cell column it appears in.
    pub fn document_text(&self) -> Vec<String> {
        let mut doc = Vec::with_capacity(self.scrollback.len() + self.rows);
        for row in &self.scrollback {
            doc.push(row.iter().map(|c| c.ch).collect());
        }
        for row in &self.screen {
            doc.push(row.iter().map(|c| c.ch).collect());
        }
        doc
    }

    /// How many lines the document holds (scrollback + screen).
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.rows
    }

    /// The document line shown at the top of the current view
    /// (0 = the oldest scrollback line). The search anchor:
    /// a search opened from this view starts here.
    pub fn view_top_line(&self) -> usize {
        self.total_lines() - self.rows - self.view_offset
    }

    /// Jump the view so document line `line` is visible,
    /// centered when there is room (clamped to the oldest
    /// lines and the live bottom). One honest corner: a match
    /// on the very last document line lands on the last view
    /// row, which is the search prompt while searching — the
    /// prompt covers it, and the status line still says which
    /// match it is; Enter steps on to the next match, and Esc
    /// returns to the live bottom where the line is visible.
    pub fn show_line(&mut self, line: usize) {
        let total = self.total_lines();
        let line = line.min(total.saturating_sub(1));
        let start = line
            .saturating_sub(self.rows / 2)
            .min(total.saturating_sub(self.rows));
        self.view_offset = total - self.rows - start;
    }

    /// Resize the grid to `cols` x `rows` (at least 1x1).
    /// Content is kept where it fits: rows and columns past the
    /// new size are dropped, new cells are blank. The cursor is
    /// clamped inside. Scrollback is untouched.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut screen = Vec::with_capacity(rows);
        for y in 0..rows {
            let mut line = vec![Cell::blank(self.fg, self.bg); cols];
            if let Some(old) = self.screen.get(y) {
                let n = old.len().min(cols);
                line[..n].copy_from_slice(&old[..n]);
            }
            screen.push(line);
        }
        self.screen = screen;
        self.cols = cols;
        self.rows = rows;
        self.cursor_x = self.cursor_x.min(cols - 1);
        self.cursor_y = self.cursor_y.min(rows - 1);
        self.view_offset = self.view_offset.min(self.scrollback.len());
        self.wrap_pending = false;
    }

    /// Feed bytes from the pty into the terminal.
    pub fn feed(&mut self, bytes: &[u8]) {
        // Prepend any held-back incomplete UTF-8, then decode.
        // A chunk that ends mid-character leaves the tail in
        // `pending_utf8` for the next feed.
        let mut buf = std::mem::take(&mut self.pending_utf8);
        buf.extend_from_slice(bytes);
        let mut i = 0;
        while i < buf.len() {
            match std::str::from_utf8(&buf[i..]) {
                Ok(s) => {
                    for c in s.chars() {
                        self.feed_char(c);
                    }
                    i = buf.len();
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    let text = std::str::from_utf8(&buf[i..i + valid_up_to])
                        .expect("valid_up_to is a valid prefix");
                    for c in text.chars() {
                        self.feed_char(c);
                    }
                    match e.error_len() {
                        // An invalid byte: skip it (it never
                        // reaches the grid), keep going.
                        Some(len) => {
                            i += valid_up_to + len;
                        }
                        // Incomplete at the end: hold it.
                        None => {
                            self.pending_utf8 = buf[i + valid_up_to..].to_vec();
                            i = buf.len();
                        }
                    }
                }
            }
        }
    }

    /// One decoded character (or control code) through the ANSI
    /// state machine.
    fn feed_char(&mut self, c: char) {
        match self.parse {
            ParseState::Normal => match c {
                '\x1b' => self.parse = ParseState::Esc,
                '\n' => self.line_feed(),
                '\r' => {
                    self.wrap_pending = false;
                    self.cursor_x = 0;
                }
                '\x08' => {
                    self.wrap_pending = false;
                    self.cursor_x = self.cursor_x.saturating_sub(1);
                }
                '\x07' => {} // bell: ignored, never a beep
                '\t' => {
                    // Next tab stop (every 8 columns); the last
                    // column is the stop when past the end.
                    self.wrap_pending = false;
                    let next = (self.cursor_x / 8 + 1) * 8;
                    self.cursor_x = next.min(self.cols - 1);
                }
                c if (c as u32) < 0x20 => {} // other C0: ignored
                c => self.put_char(c),
            },
            ParseState::Esc => match c {
                '[' => {
                    self.parse = ParseState::Csi;
                    self.csi_params.clear();
                }
                ']' => self.parse = ParseState::Osc,
                // An intermediate byte (0x20..=0x2F): a final
                // byte follows (e.g. `ESC ( B`).
                c if (0x20..=0x2F).contains(&(c as u32)) => {
                    self.parse = ParseState::EscInter;
                }
                // Any other byte after ESC is a two-byte
                // sequence (save/restore cursor, reset, ...):
                // consumed and ignored.
                _ => self.parse = ParseState::Normal,
            },
            ParseState::EscInter => match c {
                // Another intermediate: stay; the final byte
                // (0x30..=0x7E) ends the sequence.
                c if (0x20..=0x2F).contains(&(c as u32)) => {}
                c if (0x30..=0x7E).contains(&(c as u32)) => {
                    self.parse = ParseState::Normal;
                }
                _ => self.parse = ParseState::Normal,
            },
            ParseState::Csi => {
                let b = c as u32;
                if (0x20..=0x3F).contains(&b) {
                    // Parameter / intermediate byte: collect
                    // (capped, so a runaway sequence cannot grow
                    // the buffer without bound).
                    if self.csi_params.len() < 64 {
                        let mut tmp = [0u8; 4];
                        self.csi_params
                            .extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                    }
                } else if (0x40..=0x7E).contains(&b) {
                    // Final byte: dispatch, then back to normal.
                    let params = std::mem::take(&mut self.csi_params);
                    self.dispatch_csi(c, &params);
                    self.parse = ParseState::Normal;
                } else {
                    // Not a CSI byte at all: drop the sequence.
                    self.parse = ParseState::Normal;
                    self.csi_params.clear();
                }
            }
            ParseState::Osc => {
                // OSC ends at BEL. An ESC inside OSC is the
                // start of ST (`ESC \`) or of a new escape
                // sequence: either way the Esc state dispatches
                // the next byte correctly ('\' is consumed as a
                // two-byte sequence, '[' starts a CSI).
                if c == '\x07' {
                    self.parse = ParseState::Normal;
                } else if c == '\x1b' {
                    self.parse = ParseState::Esc;
                }
            }
        }
        // ST is `ESC \`: the Esc state above would swallow the
        // backslash as a two-byte sequence — which is exactly
        // what an ST terminator needs (consumed, ignored).
    }

    /// Write one printable character at the cursor and advance.
    /// When the previous character filled the last column, the
    /// deferred wrap fires first: new line, scrolling when
    /// past the bottom. After writing in the last column the
    /// cursor stays there with the wrap pending.
    fn put_char(&mut self, c: char) {
        if self.wrap_pending {
            self.wrap_pending = false;
            self.cursor_x = 0;
            if self.cursor_y + 1 < self.rows {
                self.cursor_y += 1;
            } else {
                self.scroll_up();
            }
        }
        self.screen[self.cursor_y][self.cursor_x] = Cell {
            ch: c,
            fg: self.fg,
            bg: self.bg,
        };
        if self.cursor_x + 1 < self.cols {
            self.cursor_x += 1;
        } else {
            self.wrap_pending = true;
        }
    }

    /// Move down one line, scrolling when past the bottom. The
    /// column is unchanged (a bare `\n` does not return the
    /// carriage — the shell's `\r\n` does that itself). A
    /// pending wrap is discarded: the newline is the move.
    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y + 1 < self.rows {
            self.cursor_y += 1;
        } else {
            self.scroll_up();
        }
    }

    /// Scroll the screen up one line: the top line goes to the
    /// scrollback ring (capped), the bottom line is cleared.
    /// When the view is up in the scrollback, it stays on the
    /// same lines: a line moved into the ring above the view,
    /// so the offset grows by one (clamped when the ring drops
    /// its oldest line — that content is gone, so the view
    /// moves down one line with it).
    fn scroll_up(&mut self) {
        let top = self.screen.remove(0);
        self.scrollback.push_back(top);
        while self.scrollback.len() > SCROLLBACK_MAX {
            self.scrollback.pop_front();
        }
        if self.view_offset > 0 {
            self.view_offset += 1;
        }
        self.view_offset = self.view_offset.min(self.scrollback.len());
        self.screen
            .push(vec![Cell::blank(self.fg, self.bg); self.cols]);
    }

    /// Erase the whole visible screen (and move the cursor home).
    /// Scrollback is kept — `ESC[3J` is the one that clears it.
    fn clear_screen(&mut self) {
        self.wrap_pending = false;
        for row in &mut self.screen {
            for cell in row.iter_mut() {
                *cell = Cell::blank(self.fg, self.bg);
            }
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
    }

    /// Parse CSI parameters: `;`-separated numbers, empty
    /// fields defaulting to 0 (callers apply the per-command
    /// default of 1 where the standard says so).
    fn csi_numbers(params: &[u8]) -> Vec<i32> {
        if params.is_empty() {
            return vec![];
        }
        let text = String::from_utf8_lossy(params);
        text.split(';')
            .map(|s| s.parse::<i32>().unwrap_or(0))
            .collect()
    }

    /// Dispatch one CSI sequence (final byte `fin`, parameter
    /// bytes `params`). Unknown finals are ignored. Any CSI
    /// discards a pending wrap: the sequence moves or erases,
    /// it does not print.
    fn dispatch_csi(&mut self, fin: char, params: &[u8]) {
        self.wrap_pending = false;
        let nums = Self::csi_numbers(params);
        // `param(n, default)`: the nth number, or `default`
        // when missing or 0 (CSI counts of 0 mean "1").
        let param = |n: usize, default: i32| -> i32 {
            let v = nums.get(n).copied().unwrap_or(0);
            if v == 0 {
                default
            } else {
                v
            }
        };
        match fin {
            // Cursor movement, clamped to the screen.
            'A' => {
                let n = param(0, 1) as usize;
                self.cursor_y = self.cursor_y.saturating_sub(n);
            }
            'B' => {
                let n = param(0, 1) as usize;
                self.cursor_y = (self.cursor_y + n).min(self.rows - 1);
            }
            'C' => {
                let n = param(0, 1) as usize;
                self.cursor_x = (self.cursor_x + n).min(self.cols - 1);
            }
            'D' => {
                let n = param(0, 1) as usize;
                self.cursor_x = self.cursor_x.saturating_sub(n);
            }
            // Cursor position (1-based; defaults 1).
            'H' | 'f' => {
                let row = param(0, 1).max(1) as usize;
                let col = param(1, 1).max(1) as usize;
                self.cursor_y = (row - 1).min(self.rows - 1);
                self.cursor_x = (col - 1).min(self.cols - 1);
            }
            // Erase in display.
            'J' => match nums.first().copied().unwrap_or(0) {
                2 => self.clear_screen(),
                3 => {
                    // Scrollback cleared: there is nothing to
                    // view above the live screen any more.
                    self.scrollback.clear();
                    self.view_offset = 0;
                }
                0 => {
                    // Cursor to end of screen.
                    let (cx, cy) = (self.cursor_x, self.cursor_y);
                    for x in cx..self.cols {
                        self.screen[cy][x] = Cell::blank(self.fg, self.bg);
                    }
                    for y in cy + 1..self.rows {
                        for x in 0..self.cols {
                            self.screen[y][x] = Cell::blank(self.fg, self.bg);
                        }
                    }
                }
                1 => {
                    // Start of screen to cursor.
                    let (cx, cy) = (self.cursor_x, self.cursor_y);
                    for y in 0..cy {
                        for x in 0..self.cols {
                            self.screen[y][x] = Cell::blank(self.fg, self.bg);
                        }
                    }
                    for x in 0..=cx.min(self.cols - 1) {
                        self.screen[cy][x] = Cell::blank(self.fg, self.bg);
                    }
                }
                _ => {}
            },
            // Erase in line.
            'K' => match nums.first().copied().unwrap_or(0) {
                0 => {
                    for x in self.cursor_x..self.cols {
                        self.screen[self.cursor_y][x] = Cell::blank(self.fg, self.bg);
                    }
                }
                1 => {
                    for x in 0..=self.cursor_x.min(self.cols - 1) {
                        self.screen[self.cursor_y][x] = Cell::blank(self.fg, self.bg);
                    }
                }
                2 => {
                    for x in 0..self.cols {
                        self.screen[self.cursor_y][x] = Cell::blank(self.fg, self.bg);
                    }
                }
                _ => {}
            },
            // SGR: colors and reset. Bold, reverse, 256-color,
            // and everything else is ignored (the cell keeps
            // its current colors).
            'm' => {
                if nums.is_empty() {
                    self.fg = DEFAULT_FG;
                    self.bg = DEFAULT_BG;
                    return;
                }
                for n in nums {
                    match n {
                        0 => {
                            self.fg = DEFAULT_FG;
                            self.bg = DEFAULT_BG;
                        }
                        30..=37 => self.fg = PALETTE[(n - 30) as usize],
                        40..=47 => self.bg = PALETTE[(n - 40) as usize],
                        39 => self.fg = DEFAULT_FG,
                        49 => self.bg = DEFAULT_BG,
                        _ => {}
                    }
                }
            }
            // Everything else (modes, save/restore, scroll
            // region, ...) is not in this slice: ignored.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &Terminal) -> Vec<String> {
        t.screen_text()
    }

    #[test]
    fn printable_text_and_newlines() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"hello\r\nworld");
        assert_eq!(text(&t)[0], "hello");
        assert_eq!(text(&t)[1], "world");
        assert_eq!(t.cursor_x, 5);
        assert_eq!(t.cursor_y, 1);
    }

    #[test]
    fn backspace_and_tab() {
        let mut t = Terminal::new(20, 2);
        t.feed(b"abc\x08\x08d");
        assert_eq!(text(&t)[0], "adc");
        t.feed(b"\r\tX");
        // Tab from column 0 goes to column 8.
        assert_eq!(t.cursor_x, 9);
        assert_eq!(t.cell(8, 0).unwrap().ch, 'X');
    }

    #[test]
    fn wrapping_scrolls_and_keeps_scrollback() {
        let mut t = Terminal::new(5, 2);
        t.feed(b"1234567890ABCDE");
        // 15 chars on a 5-wide screen: rows hold "12345",
        // "67890", and the last 5 scrolled one line up.
        assert_eq!(text(&t)[0], "67890");
        assert_eq!(text(&t)[1], "ABCDE");
        assert_eq!(t.scrollback_len(), 1);
        assert_eq!(t.scrollback_text()[0], "12345");
    }

    #[test]
    fn scrollback_ring_is_capped() {
        let mut t = Terminal::new(3, 1);
        for _ in 0..(SCROLLBACK_MAX + 5) {
            t.feed(b"ab\n");
        }
        assert_eq!(t.scrollback_len(), SCROLLBACK_MAX);
    }

    #[test]
    fn csi_cursor_movement_and_position() {
        let mut t = Terminal::new(10, 5);
        t.feed(b"ab\x1b[2;3HXY");
        assert_eq!(text(&t)[1], "  XY");
        t.feed(b"\x1b[A\x1b[DZ");
        // Up one, left one from after "XY": row 0, col 3 — the
        // 'Z' lands on row 0 next to the "ab" already there.
        assert_eq!(text(&t)[0], "ab Z");
        t.feed(b"\x1b[99B\x1b[99C");
        assert_eq!(t.cursor_y, 4);
        assert_eq!(t.cursor_x, 9);
    }

    #[test]
    fn clear_screen_and_erase_in_line() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"hello\r\nworld");
        t.feed(b"\x1b[2J");
        assert_eq!(text(&t), vec!["", "", ""]);
        assert_eq!((t.cursor_x, t.cursor_y), (0, 0));
        t.feed(b"abcdef");
        t.feed(b"\x1b[1;3H\x1b[K");
        assert_eq!(text(&t)[0], "ab");
        t.feed(b"\x1b[3J");
        assert_eq!(t.scrollback_len(), 0);
    }

    #[test]
    fn sgr_colors_and_reset() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"\x1b[31mR\x1b[42mG\x1b[0mN");
        assert_eq!(t.cell(0, 0).unwrap().fg, PALETTE[1]);
        assert_eq!(t.cell(0, 0).unwrap().bg, DEFAULT_BG);
        assert_eq!(t.cell(1, 0).unwrap().fg, PALETTE[1]);
        assert_eq!(t.cell(1, 0).unwrap().bg, PALETTE[2]);
        assert_eq!(t.cell(2, 0).unwrap().fg, DEFAULT_FG);
        assert_eq!(t.cell(2, 0).unwrap().bg, DEFAULT_BG);
        // Bold and 256-color are ignored, not a crash.
        t.feed(b"\x1b[1;38;5;200mX");
        assert_eq!(t.cell(3, 0).unwrap().fg, DEFAULT_FG);
    }

    #[test]
    fn unknown_escapes_are_swallowed() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"a\x1b(Bb\x1b]0;title\x07c\x1b[?25ld");
        // ESC ( B: charset switch, ignored. OSC ... BEL:
        // ignored. CSI ?25l: ignored. Only a, b, c, d print.
        assert_eq!(text(&t)[0], "abcd");
    }

    #[test]
    fn resize_keeps_what_fits() {
        let mut t = Terminal::new(10, 3);
        t.feed(b"hello\r\nworld");
        t.resize(3, 2);
        assert_eq!(text(&t), vec!["hel", "wor"]);
        t.resize(12, 4);
        assert_eq!(text(&t)[0], "hel");
        assert_eq!(t.cols, 12);
        assert_eq!(t.rows, 4);
    }

    #[test]
    fn split_utf8_is_held_not_replaced() {
        let mut t = Terminal::new(10, 2);
        // 'é' is 0xC3 0xA9; split across two feeds.
        t.feed(b"a\xc3");
        assert_eq!(text(&t)[0], "a");
        t.feed(b"\xa9b");
        // 'é' has no glyph in the font — it still occupies a
        // cell (blank on render), and 'b' follows it.
        assert_eq!(t.cell(1, 0).unwrap().ch, 'é');
        assert_eq!(t.cell(2, 0).unwrap().ch, 'b');
    }

    #[test]
    fn invalid_bytes_are_skipped() {
        let mut t = Terminal::new(10, 2);
        t.feed(b"a\xffb");
        assert_eq!(text(&t)[0], "ab");
    }

    /// Ten lines in a 3-row terminal: each line's trailing
    /// newline scrolls once the screen is full, so the
    /// scrollback holds lines 1..8 and the screen lines 9, 10
    /// plus a blank row. The view starts live.
    fn ten_lines() -> Terminal {
        let mut t = Terminal::new(10, 3);
        for i in 1..=10 {
            t.feed(format!("L{i:02}\r\n").as_bytes());
        }
        t
    }

    #[test]
    fn scrollback_view_shows_older_lines() {
        let mut t = ten_lines();
        assert_eq!(t.scrollback_len(), 8);
        assert!(!t.in_scrollback());
        // Live view is the screen.
        assert_eq!(t.view_text(), vec!["L09", "L10", ""]);
        // Up two lines: the view is lines 7, 8, 9.
        t.scroll_view_up(2);
        assert_eq!(t.view_offset(), 2);
        assert!(t.in_scrollback());
        assert_eq!(t.view_text(), vec!["L07", "L08", "L09"]);
        // Down one: lines 8, 9, 10.
        t.scroll_view_down(1);
        assert_eq!(t.view_text(), vec!["L08", "L09", "L10"]);
        // Back to the live bottom.
        t.scroll_to_bottom();
        assert_eq!(t.view_offset(), 0);
        assert_eq!(t.view_text(), vec!["L09", "L10", ""]);
    }

    #[test]
    fn scroll_view_clamps_to_oldest_and_bottom() {
        let mut t = ten_lines();
        t.scroll_view_up(999);
        assert_eq!(t.view_offset(), t.scrollback_len());
        assert_eq!(t.view_text(), vec!["L01", "L02", "L03"]);
        t.scroll_view_down(999);
        assert_eq!(t.view_offset(), 0);
        assert_eq!(t.view_text(), vec!["L09", "L10", ""]);
    }

    #[test]
    fn new_output_keeps_the_view_on_the_same_lines() {
        let mut t = ten_lines();
        t.scroll_view_up(2);
        assert_eq!(t.view_text(), vec!["L07", "L08", "L09"]);
        // One more line scrolls into the ring; the view stays
        // on lines 7, 8, 9 (the offset grows by one).
        t.feed(b"L11\r\n");
        assert_eq!(t.scrollback_len(), 9);
        assert_eq!(t.view_offset(), 3);
        assert_eq!(t.view_text(), vec!["L07", "L08", "L09"]);
        // The live screen moved on underneath the view.
        assert_eq!(text(&t), vec!["L10", "L11", ""]);
    }

    #[test]
    fn clear_scrollback_resets_the_view() {
        let mut t = ten_lines();
        t.scroll_view_up(2);
        assert!(t.in_scrollback());
        t.feed(b"\x1b[3J");
        assert_eq!(t.scrollback_len(), 0);
        assert_eq!(t.view_offset(), 0);
        assert!(!t.in_scrollback());
        assert_eq!(t.view_text(), text(&t));
    }

    #[test]
    fn view_row_is_none_past_the_grid() {
        let t = ten_lines();
        assert!(t.view_row(3).is_none());
        assert_eq!(t.view_cell(0, 0).unwrap().ch, 'L');
        assert!(t.view_cell(99, 0).is_none());
    }

    #[test]
    fn document_text_covers_scrollback_and_screen() {
        let mut t = ten_lines();
        // Scrollback holds L01..L08, the screen L09, L10 and
        // a blank row: 11 document lines, full width.
        let doc = t.document_text();
        assert_eq!(doc.len(), 11);
        assert_eq!(doc[0].trim_end(), "L01");
        assert_eq!(doc[7].trim_end(), "L08");
        assert_eq!(doc[8].trim_end(), "L09");
        assert_eq!(doc[9].trim_end(), "L10");
        assert_eq!(doc[10].trim_end(), "");
        assert_eq!(t.total_lines(), 11);
        // Live: the view starts at document line 8 (L09).
        assert_eq!(t.view_top_line(), 8);
        // Two lines up: the view starts at line 6 (L07).
        t.scroll_view_up(2);
        assert_eq!(t.view_top_line(), 6);
        // A full-width line keeps its trailing blanks, so a
        // match column is a cell column.
        assert_eq!(doc[0].len(), 10);
    }

    #[test]
    fn show_line_centers_and_clamps() {
        let mut t = ten_lines();
        // Line 0 (L01): the view starts at the oldest lines.
        t.show_line(0);
        assert_eq!(t.view_top_line(), 0);
        assert_eq!(t.view_text(), vec!["L01", "L02", "L03"]);
        // Line 5 (L06): centered, one line above and below.
        t.show_line(5);
        assert_eq!(t.view_top_line(), 4);
        assert_eq!(t.view_text(), vec!["L05", "L06", "L07"]);
        // Line 10 (the blank last line): clamped to the live
        // bottom — the view is L09, L10, blank.
        t.show_line(10);
        assert_eq!(t.view_top_line(), 8);
        assert_eq!(t.view_offset(), 0);
        // Past the end clamps to the last line.
        t.show_line(999);
        assert_eq!(t.view_top_line(), 8);
    }
}
