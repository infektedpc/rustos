//! The Wayland client: one xdg_toplevel window on the
//! compositor's socket, browsing one directory.
//!
//! Flow: connect to the compositor's socket, bind the globals
//! (`wl_compositor`, `wl_shm`, `wl_seat`, `xdg_wm_base`), open a
//! surface + toplevel, and on the first configure create one shm
//! pool + buffer and commit the listing's pixels. Keys arrive
//! from the compositor's keyboard (focus follows the topmost
//! window): Up/Down move the selection (clamping, repeat on
//! hold), Enter/Right opens the selected entry (a directory
//! navigates; a file shows its info in the status line — there
//! is no editor app yet), Backspace/Left goes to the parent,
//! Alt+Left/Right walk the back/forward history, Home/End jump
//! to the first/last entry, PageUp/PageDown move by a
//! screenful, Space checks/unchecks the cursor row for
//! multi-select (Shift+Up/Down extends, Ctrl+A checks all),
//! Ctrl+C/X copy/cut the checked items (or cursor row) to the
//! internal clipboard, Ctrl+V pastes, F2 renames, Ctrl+Shift+N
//! makes a new folder, Delete (key or toolbar button) opens
//! the delete confirmation, `.` toggles hidden files, Esc
//! quits. Pointer: the header Back/Forward/Up buttons and the
//! toolbar Copy/Cut/Paste/Rename/New Folder/Delete buttons
//! are clickable (dimmed and inert when disabled), hover over
//! a row selects it, a left click selects, a double-click (two
//! presses on the same row within 400 ms) opens it, the
//! mouse side buttons go Back/Forward, the wheel scrolls the
//! list 3 rows per step without moving the selection, and
//! leaving the window clears the hover. While the delete
//! confirmation is up it captures input: Enter/Y or the
//! Delete button confirms, Esc/N or Cancel cancels, and
//! nothing is deleted before that confirm. While a rename /
//! new-folder prompt is open it captures input instead: all
//! typing goes to the text field (US layout, Shift for
//! capitals and symbols), Backspace/Delete edit, Left/Right/
//! Home/End move the cursor, Enter confirms, Esc cancels
//! (it does not quit), and Ctrl/Alt combos are ignored so
//! they cannot corrupt the edit.
//!
//! The event loop waits on the Wayland socket with no timeout
//! (no clock to tick). The shm buffer is a single memfd
//! rewritten in place on every redraw (the compositor releases
//! the buffer after reading it, so reuse is safe — the same
//! pattern the launcher uses). A resize drops the pool + buffer
//! and recreates them at the new size, like the terminal.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use polling::{Event, Poller};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{
    xdg_surface, xdg_surface::XdgSurface, xdg_toplevel, xdg_toplevel::XdgToplevel, xdg_wm_base,
    xdg_wm_base::XdgWmBase,
};

use crate::model::{Browser, ClipboardMode, OpenOutcome};
use crate::ui::{
    confirm_button_at, edit_button_at, header_button_at, header_button_enabled, render, row_at,
    toolbar_button_at, toolbar_button_enabled, visible_rows, ConfirmButton, EditButton,
    HeaderButton, Hover, ToolbarButton,
};

/// Internal key codes: XKB keycodes (evdev code + 8). The
/// `wl_keyboard` key field carries the raw evdev code by
/// protocol, so the dispatch handler adds 8 at the boundary
/// and everything past it speaks XKB, like a client feeding
/// xkbcommon. (Expecting evdev+8 on the wire paired with our
/// compositor sending it, and every key was dead on KWin,
/// which sends evdev.)
pub const KEY_UP: u32 = 111; // evdev KEY_UP 103
pub const KEY_DOWN: u32 = 116; // evdev KEY_DOWN 108
pub const KEY_LEFT: u32 = 113; // evdev KEY_LEFT 105
pub const KEY_RIGHT: u32 = 114; // evdev KEY_RIGHT 106
pub const KEY_ENTER: u32 = 36; // evdev KEY_ENTER 28
pub const KEY_ESC: u32 = 9; // evdev KEY_ESC 1
pub const KEY_BACKSPACE: u32 = 22; // evdev KEY_BACKSPACE 14
pub const KEY_HOME: u32 = 110; // evdev KEY_HOME 102
pub const KEY_END: u32 = 115; // evdev KEY_END 107
pub const KEY_PAGE_UP: u32 = 112; // evdev KEY_PAGEUP 104
pub const KEY_PAGE_DOWN: u32 = 117; // evdev KEY_PAGEDOWN 109
pub const KEY_DOT: u32 = 60; // evdev KEY_DOT 52
pub const KEY_SPACE: u32 = 65; // evdev KEY_SPACE 57
pub const KEY_DELETE: u32 = 119; // evdev KEY_DELETE 111
pub const KEY_A: u32 = 38; // evdev KEY_A 30
pub const KEY_C: u32 = 54; // evdev KEY_C 46
pub const KEY_X: u32 = 53; // evdev KEY_X 45
pub const KEY_V: u32 = 55; // evdev KEY_V 47
pub const KEY_Y: u32 = 29; // evdev KEY_Y 21
pub const KEY_N: u32 = 57; // evdev KEY_N 49
pub const KEY_F2: u32 = 68; // evdev KEY_F2 60
pub const KEY_KP_ENTER: u32 = 104; // evdev KEY_KPENTER 96
/// Modifier keys, tracked from press/release (and seeded
/// from the keyboard enter event's held-keys list).
pub const KEY_LEFTSHIFT: u32 = 50; // evdev 42
pub const KEY_RIGHTSHIFT: u32 = 62; // evdev 54
pub const KEY_LEFTCTRL: u32 = 37; // evdev 29
pub const KEY_RIGHTCTRL: u32 = 105; // evdev 97
pub const KEY_LEFTALT: u32 = 64; // evdev 56
pub const KEY_RIGHTALT: u32 = 108; // evdev 100

/// The evdev button code for the left mouse button — the
/// `wl_pointer` button field is the evdev code by protocol,
/// no offset, on every compositor.
pub const BTN_LEFT: u32 = 0x110;
/// Mouse side buttons: Back / Forward, the browser mapping.
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

// Modifier bits in `FilesState::modifiers`, one per key so
// releasing left Shift while right Shift is held stays held.
const MOD_LSHIFT: u8 = 1 << 0;
const MOD_RSHIFT: u8 = 1 << 1;
const MOD_LCTRL: u8 = 1 << 2;
const MOD_RCTRL: u8 = 1 << 3;
const MOD_LALT: u8 = 1 << 4;
const MOD_RALT: u8 = 1 << 5;

/// The character a key types in the rename/new-folder
/// prompt: fixed US layout, Shift for capitals and symbols
/// (no keymap parsing, no Caps Lock — the same fixed-layout
/// choice the terminal makes). `key` is the internal XKB
/// code. `None` for keys that type nothing (function keys,
/// arrows, modifiers — those are handled before this is
/// consulted). Characters outside the 5x7 font (`[ ] { } ;`
/// backtick `~ \ | ^ $`) still insert — they are legal in
/// filenames — but render blank in the field and the
/// listing, as documented in the README.
pub fn key_char(key: u32, shift: bool) -> Option<char> {
    let (plain, shifted) = match key {
        // Number row.
        10 => ('1', '!'),
        11 => ('2', '@'),
        12 => ('3', '#'),
        13 => ('4', '$'),
        14 => ('5', '%'),
        15 => ('6', '^'),
        16 => ('7', '&'),
        17 => ('8', '*'),
        18 => ('9', '('),
        19 => ('0', ')'),
        20 => ('-', '_'),
        21 => ('=', '+'),
        // Letter rows.
        24 => ('q', 'Q'),
        25 => ('w', 'W'),
        26 => ('e', 'E'),
        27 => ('r', 'R'),
        28 => ('t', 'T'),
        29 => ('y', 'Y'),
        30 => ('u', 'U'),
        31 => ('i', 'I'),
        32 => ('o', 'O'),
        33 => ('p', 'P'),
        34 => ('[', '{'),
        35 => (']', '}'),
        38 => ('a', 'A'),
        39 => ('s', 'S'),
        40 => ('d', 'D'),
        41 => ('f', 'F'),
        42 => ('g', 'G'),
        43 => ('h', 'H'),
        44 => ('j', 'J'),
        45 => ('k', 'K'),
        46 => ('l', 'L'),
        47 => (';', ':'),
        48 => ('\'', '"'),
        49 => ('`', '~'),
        51 => ('\\', '|'),
        52 => ('z', 'Z'),
        53 => ('x', 'X'),
        54 => ('c', 'C'),
        55 => ('v', 'V'),
        56 => ('b', 'B'),
        57 => ('n', 'N'),
        58 => ('m', 'M'),
        59 => (',', '<'),
        60 => ('.', '>'),
        61 => ('/', '?'),
        65 => (' ', ' '),
        _ => return None,
    };
    Some(if shift { shifted } else { plain })
}

/// Two left presses on the same row within this window count
/// as a double-click (and open the entry).
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// The Wayland socket path when no flag overrides it — the
/// same default the compositor serves on.
pub fn default_socket_path() -> String {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => format!("{dir}/wayland-0"),
        _ => "/run/wayland-0".to_string(),
    }
}

/// The default start directory: `$HOME`, else `/`.
pub fn default_start_dir() -> PathBuf {
    match std::env::var("HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("/"),
    }
}

/// Events the file manager reports (the binary ignores them;
/// the tests assert on them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesEvent {
    /// The window committed its first frame.
    Opened,
    /// The keyboard entered our surface.
    Entered,
    /// The keyboard left our surface.
    Left,
    /// The selection moved (new index).
    SelectionChanged(usize),
    /// The current directory changed (new path).
    Navigated(String),
    /// The status line changed (file info, an error, ...).
    StatusChanged(String),
    /// The checked (multi-selected) count changed.
    CheckedChanged(usize),
    /// The delete confirmation opened (items in the plan).
    DeleteConfirmation(usize),
    /// The clipboard contents changed (items now held).
    ClipboardChanged(usize),
    /// A rename / new-folder prompt opened.
    EditOpened,
    /// The pointer left our surface; the hover is cleared.
    PointerLeft,
    /// The window was resized (new size in px).
    Resized { width: i32, height: i32 },
    /// Esc was pressed; the file manager is quitting.
    Quit,
}

/// Options for one file-manager run.
pub struct FilesOptions {
    pub wayland_socket: String,
    pub start_dir: PathBuf,
    pub width: i32,
    pub height: i32,
}

impl Default for FilesOptions {
    fn default() -> Self {
        FilesOptions {
            wayland_socket: default_socket_path(),
            start_dir: default_start_dir(),
            width: 640,
            height: 400,
        }
    }
}

struct FilesState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    xdg_wm_base: Option<XdgWmBase>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    /// Last known pointer position, surface-local. `None` when
    /// the pointer is outside the window (the hover is clear).
    pointer_pos: Option<(f64, f64)>,
    /// The button under the pointer, for hover rendering.
    hover: Option<Hover>,
    /// Held modifiers, one bit per key (see `MOD_*`): tracked
    /// from press/release, seeded on keyboard enter, cleared
    /// on leave.
    modifiers: u8,
    /// The last left press: (entry index, when). A second press
    /// on the same entry within `DOUBLE_CLICK` opens it.
    last_click: Option<(usize, Instant)>,
    /// Wheel input accumulated since the last `frame` event
    /// (the terminal's scheme): raw axis value and discrete
    /// step count; discrete wins when both arrive.
    wheel_value: f64,
    wheel_steps: i32,
    /// The shm pool fd (kept alive while the pool exists).
    pool_fd: Option<OwnedFd>,
    buffer: Option<wl_buffer::WlBuffer>,
    /// The size the current buffer was created at. A resize
    /// clears this, so the next redraw recreates the pool.
    buffer_size: Option<(i32, i32)>,
    configured: bool,
    focused: bool,
    dirty: bool,
    quit: bool,
    browser: Browser,
    report: Option<Sender<FilesEvent>>,
    window_size: (i32, i32),
}

impl FilesState {
    fn new(browser: Browser, report: Option<Sender<FilesEvent>>, window_size: (i32, i32)) -> Self {
        FilesState {
            compositor: None,
            shm: None,
            seat: None,
            xdg_wm_base: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            keyboard: None,
            pointer: None,
            pointer_pos: None,
            hover: None,
            modifiers: 0,
            last_click: None,
            wheel_value: 0.0,
            wheel_steps: 0,
            pool_fd: None,
            buffer: None,
            buffer_size: None,
            configured: false,
            focused: false,
            dirty: true,
            quit: false,
            browser,
            report,
            window_size,
        }
    }

    fn emit(&self, event: FilesEvent) {
        if let Some(tx) = &self.report {
            let _ = tx.send(event);
        }
    }

    /// Apply a new window size: update the browser's viewport,
    /// drop the shm pool + buffer so the next redraw recreates
    /// them at the new size. A zero size is ignored (the
    /// compositor's initial configure is 0x0 — "client picks
    /// its size").
    fn resize_window(&mut self, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        if (width, height) == self.window_size {
            return;
        }
        self.window_size = (width, height);
        self.browser.set_viewport(visible_rows(height));
        self.buffer = None;
        self.pool_fd = None;
        self.buffer_size = None;
        self.dirty = true;
        self.emit(FilesEvent::Resized { width, height });
    }

    /// Redraw the listing into the shm buffer and commit it.
    /// No-op until the first configure (the buffer does not
    /// exist yet).
    fn redraw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let Some(surface) = &self.surface else {
            return;
        };
        let Some(shm) = &self.shm else {
            return;
        };
        let (width, height) = self.window_size;
        self.browser.set_viewport(visible_rows(height));
        let pixels = render(&self.browser, width, height, self.hover);
        if self.buffer.is_none() || self.buffer_size != Some((width, height)) {
            // (Re)create the pool + buffer: the first frame, or
            // a resize. Dropping the old proxies destroys them
            // server-side; the compositor reads pixels at
            // commit time, in request order, so a buffer that
            // was already committed is already read.
            self.buffer = None;
            self.pool_fd = None;
            let size = (width * height * 4) as usize;
            let fd = match rustix::fs::memfd_create(
                "rust-files-pool",
                rustix::fs::MemfdFlags::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    eprintln!("[files] cannot create shm pool: {e}");
                    return;
                }
            };
            if rustix::fs::ftruncate(&fd, size as u64).is_err() {
                eprintln!("[files] cannot size shm pool");
                return;
            }
            let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
            let buffer = pool.create_buffer(
                0,
                width,
                height,
                width * 4,
                wl_shm::Format::Argb8888,
                qh,
                (),
            );
            self.pool_fd = Some(fd);
            self.buffer = Some(buffer);
            self.buffer_size = Some((width, height));
        }
        let Some(fd) = &self.pool_fd else {
            return;
        };
        let Some(buffer) = &self.buffer else {
            return;
        };
        // Rewrite the whole pool in place, then re-attach the
        // same buffer: the compositor releases it after
        // reading, so reuse is safe.
        let mut off = 0usize;
        while off < pixels.len() {
            match rustix::io::pwrite(fd, &pixels[off..], off as u64) {
                Ok(0) => {
                    eprintln!("[files] short write to shm pool");
                    return;
                }
                Ok(n) => off += n,
                Err(e) => {
                    eprintln!("[files] cannot write shm pool: {e}");
                    return;
                }
            }
        }
        surface.attach(Some(buffer), 0, 0);
        // Damage the whole surface: compositors that honor
        // damage (KWin) repaint only damaged regions, so a
        // commit without damage changes nothing on screen —
        // hover and keyboard changes would look frozen. Our
        // compositor is strict about this too now.
        surface.damage(0, 0, width, height);
        surface.commit();
        self.dirty = false;
    }

    /// Pointer at surface-local point (`x`, `y`): update the
    /// button hover, and (when no panel is capturing input)
    /// move the row selection there without opening. While
    /// the delete confirmation or a rename/new-folder prompt
    /// is up, only its buttons hover — the listing underneath
    /// is inert.
    fn pointer_moved(&mut self, x: f64, y: f64) {
        self.pointer_pos = Some((x, y));
        let (w, h) = self.window_size;
        let hover = if self.browser.edit_state().is_some() {
            edit_button_at(&self.browser, x as i32, y as i32, w, h).map(Hover::Edit)
        } else if self.browser.pending_delete().is_some() {
            confirm_button_at(&self.browser, x as i32, y as i32, w, h).map(Hover::Confirm)
        } else if let Some(button) = header_button_at(x as i32, y as i32) {
            Some(Hover::Header(button))
        } else {
            toolbar_button_at(x as i32, y as i32, w).map(Hover::Toolbar)
        };
        if hover != self.hover {
            self.hover = hover;
            self.dirty = true;
        }
        if self.browser.pending_delete().is_some() || self.browser.edit_state().is_some() {
            return;
        }
        let Some(row) = row_at(&self.browser, x as i32, y as i32, w, h) else {
            return;
        };
        if self.browser.select(row) {
            self.dirty = true;
            self.emit(FilesEvent::SelectionChanged(row));
        }
    }

    /// Open the selected entry — the shared body of Enter,
    /// Right, and double-click. Reports navigation / status.
    fn open_selected(&mut self) {
        match self.browser.open_selected() {
            OpenOutcome::Navigated(path) => {
                self.last_click = None;
                self.emit(FilesEvent::Navigated(path.display().to_string()));
                self.emit(FilesEvent::SelectionChanged(self.browser.selected));
                self.emit(FilesEvent::CheckedChanged(0));
            }
            OpenOutcome::Info(_) | OpenOutcome::Error(_) | OpenOutcome::Empty => {
                self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
            }
        }
        self.dirty = true;
    }

    /// Go to the parent directory — Backspace / Left.
    fn go_parent(&mut self) {
        self.last_click = None;
        match self.browser.go_parent() {
            Some(path) => {
                self.emit(FilesEvent::Navigated(path.display().to_string()));
                self.emit(FilesEvent::SelectionChanged(self.browser.selected));
                self.emit(FilesEvent::CheckedChanged(0));
            }
            None => {
                self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
            }
        }
        self.dirty = true;
    }

    /// Go Back in history — Alt+Left, Back button, mouse
    /// side button. A dead entry errors in the status line
    /// and stays put (the model discards it).
    fn go_back(&mut self) {
        self.last_click = None;
        match self.browser.go_back() {
            Some(path) => {
                self.emit(FilesEvent::Navigated(path.display().to_string()));
                self.emit(FilesEvent::SelectionChanged(self.browser.selected));
                self.emit(FilesEvent::CheckedChanged(0));
            }
            None => {
                if !self.browser.status.is_empty() {
                    self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
                }
            }
        }
        self.dirty = true;
    }

    /// Go Forward in history — Alt+Right, Forward button,
    /// mouse extra button.
    fn go_forward(&mut self) {
        self.last_click = None;
        match self.browser.go_forward() {
            Some(path) => {
                self.emit(FilesEvent::Navigated(path.display().to_string()));
                self.emit(FilesEvent::SelectionChanged(self.browser.selected));
                self.emit(FilesEvent::CheckedChanged(0));
            }
            None => {
                if !self.browser.status.is_empty() {
                    self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
                }
            }
        }
        self.dirty = true;
    }

    /// Open the delete confirmation for the checked items —
    /// Delete key or toolbar button. Nothing is deleted yet.
    fn begin_delete(&mut self) {
        self.last_click = None;
        if self.browser.begin_delete() {
            let n = self
                .browser
                .pending_delete()
                .map(|p| p.items.len())
                .unwrap_or(0);
            self.emit(FilesEvent::DeleteConfirmation(n));
        } else {
            self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        }
        self.dirty = true;
    }

    /// Confirm the pending deletion — Enter/Y or the panel's
    /// Delete button. Reports the item-by-item summary.
    fn confirm_delete(&mut self) {
        self.last_click = None;
        if self.browser.confirm_delete().is_some() {
            self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
            self.emit(FilesEvent::CheckedChanged(self.browser.checked_count()));
            self.emit(FilesEvent::SelectionChanged(self.browser.selected));
        }
        self.dirty = true;
    }

    /// Cancel the pending deletion — Esc/N or the Cancel
    /// button. Nothing deleted, checks kept.
    fn cancel_delete(&mut self) {
        self.browser.cancel_delete();
        self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        self.dirty = true;
    }

    /// Copy or cut the checked items (or cursor row) —
    /// Ctrl+C / Ctrl+X or the toolbar buttons.
    fn copy_selection(&mut self, mode: ClipboardMode) {
        self.last_click = None;
        if self.browser.copy_selection(mode) {
            let n = self.browser.clipboard().map(|c| c.items.len()).unwrap_or(0);
            self.emit(FilesEvent::ClipboardChanged(n));
        }
        self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        self.dirty = true;
    }

    /// Paste the clipboard into the current directory —
    /// Ctrl+V or the Paste button.
    fn paste(&mut self) {
        self.last_click = None;
        if self.browser.paste().is_some() {
            let n = self.browser.clipboard().map(|c| c.items.len()).unwrap_or(0);
            self.emit(FilesEvent::ClipboardChanged(n));
            self.emit(FilesEvent::CheckedChanged(0));
            self.emit(FilesEvent::SelectionChanged(self.browser.selected));
        }
        self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        self.dirty = true;
    }

    /// Open the rename prompt — F2 or the Rename button.
    fn begin_rename(&mut self) {
        self.last_click = None;
        if self.browser.begin_rename() {
            self.emit(FilesEvent::EditOpened);
        } else {
            self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        }
        self.dirty = true;
    }

    /// Open the new-folder prompt — Ctrl+Shift+N or the New
    /// Folder button.
    fn begin_new_folder(&mut self) {
        self.last_click = None;
        self.browser.begin_new_folder();
        self.emit(FilesEvent::EditOpened);
        self.dirty = true;
    }

    /// Confirm the rename/new-folder prompt — Enter or the
    /// panel's confirm button. A refused name keeps the
    /// prompt open with the reason in the status line.
    fn confirm_edit(&mut self) {
        self.last_click = None;
        if self.browser.confirm_edit() {
            self.emit(FilesEvent::SelectionChanged(self.browser.selected));
            self.emit(FilesEvent::CheckedChanged(self.browser.checked_count()));
        }
        self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        self.dirty = true;
    }

    /// Cancel the rename/new-folder prompt — Esc or the
    /// Cancel button. Nothing renamed or created; the app
    /// does not quit.
    fn cancel_edit(&mut self) {
        self.browser.cancel_edit();
        self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
        self.dirty = true;
    }

    fn shift_held(&self) -> bool {
        self.modifiers & (MOD_LSHIFT | MOD_RSHIFT) != 0
    }

    fn ctrl_held(&self) -> bool {
        self.modifiers & (MOD_LCTRL | MOD_RCTRL) != 0
    }

    fn alt_held(&self) -> bool {
        self.modifiers & (MOD_LALT | MOD_RALT) != 0
    }

    /// Track a modifier key press/release. Returns true when
    /// `key` (internal XKB code) is a modifier.
    fn track_modifier(&mut self, key: u32, down: bool) -> bool {
        let bit = match key {
            KEY_LEFTSHIFT => MOD_LSHIFT,
            KEY_RIGHTSHIFT => MOD_RSHIFT,
            KEY_LEFTCTRL => MOD_LCTRL,
            KEY_RIGHTCTRL => MOD_RCTRL,
            KEY_LEFTALT => MOD_LALT,
            KEY_RIGHTALT => MOD_RALT,
            _ => return false,
        };
        if down {
            self.modifiers |= bit;
        } else {
            self.modifiers &= !bit;
        }
        true
    }

    /// Apply the wheel input accumulated since the last
    /// `frame` event. Discrete steps win over the raw axis
    /// value (they describe the same gesture). Positive is
    /// wheel-down: the list scrolls down 3 rows per step. The
    /// selection does not move. This compositor always sends
    /// `frame` (pointer version 5), so a pre-v5 pointer that
    /// sends axis events without frames would never scroll
    /// here — documented, not papered over.
    fn apply_wheel(&mut self) {
        if self.browser.pending_delete().is_some() || self.browser.edit_state().is_some() {
            // A panel captures input; the listing underneath
            // does not scroll.
            self.wheel_steps = 0;
            self.wheel_value = 0.0;
            return;
        }
        let steps = if self.wheel_steps != 0 {
            let steps = std::mem::replace(&mut self.wheel_steps, 0);
            self.wheel_value = 0.0;
            steps
        } else {
            // One discrete step is 10 scroll units (the
            // libinput / weston convention); keep the sub-step
            // remainder for the next frame.
            let steps = (self.wheel_value / 10.0).round() as i32;
            self.wheel_value -= steps as f64 * 10.0;
            steps
        };
        if steps == 0 {
            return;
        }
        self.browser.scroll_by(3 * steps);
        self.dirty = true;
    }
}

// -- Wayland dispatch ----------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for FilesState {
    fn event(
        state: &mut Self,
        proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(proxy.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version,
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm = Some(proxy.bind::<wl_shm::WlShm, _, _>(name, version, qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(proxy.bind::<wl_seat::WlSeat, _, _>(name, version, qh, ()));
                }
                "xdg_wm_base" => {
                    state.xdg_wm_base = Some(proxy.bind::<XdgWmBase, _, _>(name, version, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for FilesState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for FilesState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for FilesState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for FilesState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for FilesState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for FilesState {
    fn event(
        state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            // Match on the raw bits: a capability bit this
            // client's generated enum does not know parses as
            // WEnum::Unknown, and that must not cost us the
            // keyboard and pointer we do understand. Objects
            // are created once — capabilities can be re-sent,
            // and a second get_keyboard/get_pointer would leave
            // duplicate objects behind.
            let caps = match capabilities {
                wayland_client::WEnum::Value(caps) => caps,
                wayland_client::WEnum::Unknown(raw) => wl_seat::Capability::from_bits_truncate(raw),
            };
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                let keyboard = state.seat.as_ref().unwrap().get_keyboard(qh, ());
                state.keyboard = Some(keyboard);
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                let pointer = state.seat.as_ref().unwrap().get_pointer(qh, ());
                state.pointer = Some(pointer);
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for FilesState {
    fn event(
        state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_moved(surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_moved(surface_x, surface_y);
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_pos = None;
                if state.hover.take().is_some() {
                    state.dirty = true;
                }
                state.emit(FilesEvent::PointerLeft);
            }
            wl_pointer::Event::Button {
                button,
                state: pressed,
                ..
            } => {
                let is_press = matches!(
                    pressed,
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed)
                );
                if !is_press {
                    return;
                }
                // Mouse side buttons: Back / Forward. Inert
                // while a panel captures input.
                if button == BTN_SIDE || button == BTN_EXTRA {
                    if state.browser.pending_delete().is_none()
                        && state.browser.edit_state().is_none()
                    {
                        if button == BTN_SIDE {
                            state.go_back();
                        } else {
                            state.go_forward();
                        }
                    }
                    return;
                }
                if button != BTN_LEFT {
                    return;
                }
                let Some((x, y)) = state.pointer_pos else {
                    return;
                };
                let (w, h) = state.window_size;
                // Rename/new-folder prompt up: only its
                // buttons respond.
                if state.browser.edit_state().is_some() {
                    match edit_button_at(&state.browser, x as i32, y as i32, w, h) {
                        Some(EditButton::Confirm) => state.confirm_edit(),
                        Some(EditButton::Cancel) => state.cancel_edit(),
                        None => {}
                    }
                    return;
                }
                // Confirmation up: only its buttons respond.
                if state.browser.pending_delete().is_some() {
                    match confirm_button_at(&state.browser, x as i32, y as i32, w, h) {
                        Some(ConfirmButton::Confirm) => state.confirm_delete(),
                        Some(ConfirmButton::Cancel) => state.cancel_delete(),
                        None => {}
                    }
                    return;
                }
                // Header buttons: enabled ones act, disabled
                // ones honestly do nothing.
                if let Some(button) = header_button_at(x as i32, y as i32) {
                    if header_button_enabled(&state.browser, button) {
                        match button {
                            HeaderButton::Back => state.go_back(),
                            HeaderButton::Forward => state.go_forward(),
                            HeaderButton::Up => state.go_parent(),
                        }
                    }
                    return;
                }
                // Toolbar buttons, same honest-disabled rule.
                if let Some(button) = toolbar_button_at(x as i32, y as i32, w) {
                    if toolbar_button_enabled(&state.browser, button) {
                        match button {
                            ToolbarButton::Copy => state.copy_selection(ClipboardMode::Copy),
                            ToolbarButton::Cut => state.copy_selection(ClipboardMode::Cut),
                            ToolbarButton::Paste => state.paste(),
                            ToolbarButton::Rename => state.begin_rename(),
                            ToolbarButton::NewFolder => state.begin_new_folder(),
                            ToolbarButton::Delete => state.begin_delete(),
                        }
                    }
                    return;
                }
                // Left-button press on a row: select it. A
                // second press on the same row within
                // DOUBLE_CLICK opens it, the same as Enter.
                let Some(row) = row_at(&state.browser, x as i32, y as i32, w, h) else {
                    return;
                };
                if state.browser.select(row) {
                    state.emit(FilesEvent::SelectionChanged(row));
                }
                let now = Instant::now();
                let double = matches!(
                    state.last_click,
                    Some((last_row, when)) if last_row == row && now.duration_since(when) <= DOUBLE_CLICK
                );
                if double {
                    state.last_click = None;
                    state.open_selected();
                } else {
                    state.last_click = Some((row, now));
                    state.dirty = true;
                }
            }
            // Wheel: accumulate, apply on `frame` (see
            // `apply_wheel`). Horizontal scroll is ignored.
            wl_pointer::Event::Axis { axis, value, .. } => {
                if matches!(
                    axis,
                    wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll)
                ) {
                    state.wheel_value += value;
                }
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                if matches!(
                    axis,
                    wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll)
                ) {
                    state.wheel_steps += discrete;
                }
            }
            wl_pointer::Event::Frame => {
                state.apply_wheel();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for FilesState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { keys, .. } => {
                state.focused = true;
                // Seed modifiers from the keys held when focus
                // arrived (little-endian u32 evdev codes; +8
                // converts to internal XKB codes).
                state.modifiers = 0;
                for chunk in keys.as_chunks::<4>().0 {
                    let key = u32::from_le_bytes(*chunk) + 8;
                    state.track_modifier(key, true);
                }
                state.emit(FilesEvent::Entered);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused = false;
                state.modifiers = 0;
                state.emit(FilesEvent::Left);
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                // Wire code is evdev; internal codes are XKB.
                let key = key + 8;
                let pressed = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)
                );
                let repeated = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated)
                );
                // Modifiers track press and release; they are
                // never actions by themselves.
                if state.track_modifier(key, pressed || repeated) {
                    return;
                }
                if !pressed && !repeated {
                    return;
                }
                // The delete confirmation captures the
                // keyboard: Enter/Y confirms, Esc/N cancels,
                // everything else is ignored until it closes.
                if state.browser.pending_delete().is_some() {
                    if pressed {
                        match key {
                            KEY_ENTER | KEY_KP_ENTER | KEY_Y => state.confirm_delete(),
                            KEY_ESC | KEY_N => state.cancel_delete(),
                            _ => {}
                        }
                    }
                    return;
                }
                // The rename/new-folder prompt captures the
                // keyboard: all typing goes to the text field
                // (including `.` and Space), Backspace/Delete
                // edit, Left/Right/Home/End move the cursor,
                // Enter confirms, Esc cancels the edit (it
                // does not quit). Ctrl/Alt combos are ignored
                // so they cannot corrupt the edit. Typing and
                // cursor keys repeat on hold; Enter/Esc fire
                // once per press.
                if state.browser.edit_state().is_some() {
                    match key {
                        KEY_ENTER | KEY_KP_ENTER if pressed => state.confirm_edit(),
                        KEY_ESC if pressed => state.cancel_edit(),
                        KEY_BACKSPACE => {
                            state.browser.edit_backspace();
                            state.dirty = true;
                        }
                        KEY_DELETE => {
                            state.browser.edit_delete_char();
                            state.dirty = true;
                        }
                        KEY_LEFT => {
                            state.browser.edit_move_cursor(-1);
                            state.dirty = true;
                        }
                        KEY_RIGHT => {
                            state.browser.edit_move_cursor(1);
                            state.dirty = true;
                        }
                        KEY_HOME => {
                            state.browser.edit_cursor_home();
                            state.dirty = true;
                        }
                        KEY_END => {
                            state.browser.edit_cursor_end();
                            state.dirty = true;
                        }
                        _ => {
                            if !state.ctrl_held() && !state.alt_held() {
                                if let Some(c) = key_char(key, state.shift_held()) {
                                    state.browser.edit_insert(c);
                                    state.dirty = true;
                                }
                            }
                        }
                    }
                    return;
                }
                // Alt+Left/Right: history Back/Forward (plain
                // Left/Right keep parent/open below). Other
                // Alt combos do nothing.
                if state.alt_held() {
                    match key {
                        KEY_LEFT => state.go_back(),
                        KEY_RIGHT => state.go_forward(),
                        _ => {}
                    }
                    return;
                }
                // Ctrl combos: A checks everything visible,
                // C/X copy/cut, V pastes, Shift+N makes a new
                // folder. Other Ctrl combos do nothing. All
                // fire once per press.
                if state.ctrl_held() {
                    if pressed {
                        match key {
                            KEY_A => {
                                state.browser.check_all();
                                state.dirty = true;
                                state.emit(FilesEvent::CheckedChanged(
                                    state.browser.checked_count(),
                                ));
                            }
                            KEY_C => state.copy_selection(ClipboardMode::Copy),
                            KEY_X => state.copy_selection(ClipboardMode::Cut),
                            KEY_V => state.paste(),
                            KEY_N if state.shift_held() => state.begin_new_folder(),
                            _ => {}
                        }
                    }
                    return;
                }
                // Shift+Up/Down extends the checked selection.
                if state.shift_held() && (key == KEY_UP || key == KEY_DOWN) {
                    let delta = if key == KEY_UP { -1 } else { 1 };
                    state.browser.extend_checked(delta);
                    state.dirty = true;
                    state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    state.emit(FilesEvent::CheckedChanged(state.browser.checked_count()));
                    return;
                }
                // Movement keys repeat on hold (the compositor
                // sends Repeated); action keys (Enter, Esc, `.`,
                // Space, Delete, F2, Home, End) fire once per
                // press, so holding Enter cannot tunnel through
                // directories and holding Space cannot flicker
                // a check.
                match key {
                    KEY_UP => {
                        state.browser.move_up();
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_DOWN => {
                        state.browser.move_down();
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_PAGE_UP => {
                        let page = state.browser.viewport() as i32;
                        state.browser.move_by(-page);
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_PAGE_DOWN => {
                        let page = state.browser.viewport() as i32;
                        state.browser.move_by(page);
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_BACKSPACE | KEY_LEFT => {
                        state.go_parent();
                    }
                    KEY_ENTER | KEY_KP_ENTER | KEY_RIGHT if pressed => {
                        state.open_selected();
                    }
                    KEY_F2 if pressed => {
                        state.begin_rename();
                    }
                    KEY_SPACE if pressed => {
                        let n = state.browser.toggle_checked();
                        state.dirty = true;
                        state.emit(FilesEvent::CheckedChanged(n));
                    }
                    KEY_DELETE if pressed => {
                        state.begin_delete();
                    }
                    KEY_HOME if pressed => {
                        state.browser.select_first();
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_END if pressed => {
                        state.browser.select_last();
                        state.dirty = true;
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                    }
                    KEY_DOT if pressed => {
                        state.browser.toggle_hidden();
                        state.dirty = true;
                        state.emit(FilesEvent::StatusChanged(state.browser.status.clone()));
                        state.emit(FilesEvent::SelectionChanged(state.browser.selected));
                        state.emit(FilesEvent::CheckedChanged(state.browser.checked_count()));
                    }
                    KEY_ESC if pressed => {
                        state.quit = true;
                        state.emit(FilesEvent::Quit);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for FilesState {
    fn event(
        _state: &mut Self,
        proxy: &XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            proxy.pong(serial);
            let _ = qh;
        }
    }
}

impl Dispatch<XdgSurface, ()> for FilesState {
    fn event(
        state: &mut Self,
        proxy: &XdgSurface,
        event: xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            proxy.ack_configure(serial);
            if !state.configured {
                state.configured = true;
                state.redraw(qh);
                state.emit(FilesEvent::Opened);
            } else if state.dirty {
                state.redraw(qh);
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for FilesState {
    fn event(
        state: &mut Self,
        _proxy: &XdgToplevel,
        event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            // A nonzero configure resizes the window (rows
            // recomputed, pool dropped); 0x0 is the initial
            // "client picks its size".
            let before = state.window_size;
            state.resize_window(width, height);
            if state.window_size != before && state.configured {
                state.redraw(qh);
            }
        }
    }
}

// -- the run loop ----------------------------------------------------

/// Run the file manager until Esc or a disconnect. `report`
/// receives its events (the binary passes `None`).
///
/// The Wayland connect retries for up to 30 s: at boot the
/// file manager starts after the compositor, but the
/// compositor's socket appears a moment after its process
/// does, and the app must not die on that race. A socket that
/// never appears is still a clean error, never a hang.
pub fn run(opts: FilesOptions, report: Option<Sender<FilesEvent>>) -> Result<(), String> {
    let stream = {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match UnixStream::connect(&opts.wayland_socket) {
                Ok(s) => break s,
                Err(e) => {
                    if Instant::now() > deadline {
                        return Err(format!("cannot connect to {}: {e}", opts.wayland_socket));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    };
    let conn = Connection::from_socket(stream)
        .map_err(|e| format!("cannot open Wayland connection: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut browser = Browser::new(&opts.start_dir);
    browser.set_viewport(visible_rows(opts.height));
    let mut state = FilesState::new(browser, report, (opts.width, opts.height));

    // One pump: flush outgoing requests, try a non-blocking
    // read, dispatch what arrived. `dispatch_pending` alone
    // never touches the socket, so a loop that only calls it
    // would never send or receive anything.
    let pump = |queue: &mut wayland_client::EventQueue<FilesState>,
                state: &mut FilesState|
     -> Result<(), String> {
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(e) => {
                    // No data yet is normal: the socket is
                    // non-blocking, so an empty read is
                    // WouldBlock (EAGAIN).
                    let would_block = matches!(
                        &e,
                        wayland_client::backend::WaylandError::Io(io)
                            if io.kind() == std::io::ErrorKind::WouldBlock
                    );
                    if !would_block {
                        return Err(format!("read: {e}"));
                    }
                }
            }
        }
        queue
            .dispatch_pending(state)
            .map_err(|e| format!("dispatch: {e}"))?;
        Ok(())
    };

    // Wait for the globals (bounded: the compositor is already
    // listening, so they arrive).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pump(&mut queue, &mut state)?;
        if state.compositor.is_some()
            && state.shm.is_some()
            && state.seat.is_some()
            && state.xdg_wm_base.is_some()
        {
            break;
        }
        if Instant::now() > deadline {
            return Err("compositor globals never arrived".to_string());
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    // Open the window: surface + xdg_surface + toplevel, then
    // commit the surface once with no buffer. xdg-shell
    // requires that initial commit before the compositor sends
    // the first configure — KWin waits for it, so without it
    // the window never appears. The first frame is committed
    // by redraw() once the configure arrives.
    let surface = state.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg_surface = state
        .xdg_wm_base
        .as_ref()
        .unwrap()
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title("RustOS Files".to_string());
    toplevel.set_app_id("rust-files".to_string());
    surface.commit();
    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);

    // The main loop waits on the Wayland socket. No periodic
    // work (no clock), so the wait has no timeout. The backend
    // handle is held for the loop: it owns the socket fd the
    // poller watches.
    let backend = conn.backend();
    let poller = Poller::new().map_err(|e| format!("cannot create poller: {e}"))?;
    // SAFETY: the connection owns the fd and outlives the loop,
    // so the registration stays valid.
    unsafe { poller.add(backend.poll_fd().as_raw_fd(), Event::readable(0)) }
        .map_err(|e| format!("cannot poll Wayland socket: {e}"))?;
    let mut events = polling::Events::new();
    loop {
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        poller
            .wait(&mut events, None)
            .map_err(|e| format!("poll failed: {e}"))?;
        // The poller is oneshot by default: re-arm the socket
        // after every wait, or the next key/enter would never
        // wake the loop.
        let _ = poller.modify(backend.poll_fd(), Event::readable(0));
        if !events.is_empty() {
            if let Some(guard) = queue.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(e) => {
                        let would_block = matches!(
                            &e,
                            wayland_client::backend::WaylandError::Io(io)
                                if io.kind() == std::io::ErrorKind::WouldBlock
                        );
                        if !would_block {
                            return Err(format!("read: {e}"));
                        }
                    }
                }
            }
            events.clear();
        }
        queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("dispatch: {e}"))?;
        if state.quit {
            return Ok(());
        }
        if state.dirty {
            state.redraw(&qh);
            queue.flush().map_err(|e| format!("flush: {e}"))?;
        }
    }
}
